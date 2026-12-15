//! Whale 无界面服务：后台运行 + 浏览器管理页 + 统一 API 网关。
//! 不依赖 WebView2 / Tauri，可在 Windows / Linux / macOS 上作为服务部署。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// 豆包对话请求体是深度嵌套的 JSON（option → model_config → aggregate_params），
// json! 宏默认递归上限 128 不够用。
#![recursion_limit = "512"]

mod accounts;
mod config;
mod doubao;
mod doubao_api;
mod doubao_auth;
mod doubao_backup;
mod doubao_checkin;
mod doubao_chat;
mod gateway;
mod logging;
mod logo_data;
mod protocols;
mod providers;
mod store;
mod update;
#[cfg(target_os = "windows")]
mod tray_win;
#[cfg(target_os = "macos")]
mod tray;
mod upstream;

use gateway::GatewayState;
use std::sync::Arc;
use std::time::Duration;

fn print_help() {
    println!("Whale Model Hub - 独立 API 中转服务（无 GUI）");
    println!();
    println!("用法：whale-model-hub [选项]");
    println!();
    println!("  --host <地址>       监听地址，默认 127.0.0.1；部署到服务器可用 0.0.0.0");
    println!("  --port <端口>       对外 API 端口，默认 18900（被占用会自动顺延）");
    println!("  --admin-port <端口> 浏览器管理页端口，默认 18901（与 API 端口分离）");
    println!("  --data-dir <目录>   数据目录，可用环境变量 WHALE_DATA_DIR 代替");
    println!("  --allow-lan         等价于 --host 0.0.0.0（请同时设置管理令牌）");
    println!("  --open-browser      启动后打开系统默认浏览器（Linux 默认不开）");
    println!("  --no-browser        不自动打开浏览器");
    println!("  --help              显示帮助");
    println!();
    println!("环境变量：");
    println!("  WHALE_DATA_DIR     数据目录（settings.json / api-keys.json / *.jsonl）");
    println!("  WHALE_DATA_DIR     数据目录（含自持凭据 data/credentials/）");
    println!("  WHALE_ADMIN_TOKEN  管理接口令牌；公网/局域网部署强烈建议设置");
    println!();
    println!("启动后浏览器访问管理页：http://127.0.0.1:<管理端口>/");
    println!("对外统一 API Base URL：http://127.0.0.1:<API 端口>/v1");
}

fn is_loopback(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

fn health_ok(port: u16) -> bool {
    let url = format!("http://127.0.0.1:{}/health", port);
    ureq::get(&url).timeout(Duration::from_millis(800)).call().is_ok()
}

/// 结束上一次启动的实例，实现"双击新 exe 自动替换旧服务"。
/// 只结束经校验确认为 whale-model-hub 的进程，避免误杀其它程序。
fn stop_old_instance() {
    let me = std::process::id();
    let mut pids: Vec<u32> = Vec::new();

    // pid 文件是快路径；但测试/异常退出可能让文件内容过期，所以还要扫描同名进程。
    if let Ok(txt) = std::fs::read_to_string(config::pid_path()) {
        if let Ok(pid) = txt.trim().parse::<u32>() {
            if pid != 0 && pid != me { pids.push(pid); }
        }
    }
    #[cfg(windows)]
    {
        use std::process::Command;
        if let Ok(o) = Command::new("tasklist")
            .args(["/FI", "IMAGENAME eq whale-model-hub.exe", "/FO", "CSV", "/NH"])
            .output()
        {
            for line in String::from_utf8_lossy(&o.stdout).lines() {
                let pid = line.split(',').nth(1).unwrap_or("").trim().trim_matches('"');
                if let Ok(p) = pid.parse::<u32>() {
                    if p != 0 && p != me && !pids.contains(&p) { pids.push(p); }
                }
            }
        }
    }

    for pid in pids {
        // 逐个校验确实是 whale-model-hub 进程，防止 pid 复用误杀其它程序。
        #[cfg(windows)]
        let is_whale = {
            use std::process::Command;
            Command::new("tasklist")
                .args(["/FI", &format!("PID eq {}", pid), "/FO", "CSV", "/NH"])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).to_lowercase().contains("whale-model-hub"))
                .unwrap_or(false)
        };
        #[cfg(target_os = "linux")]
        let is_whale = std::fs::read_to_string(format!("/proc/{}/cmdline", pid))
            .map(|s| s.to_lowercase().contains("whale"))
            .unwrap_or(false);
        #[cfg(target_os = "macos")]
        let is_whale = {
            use std::process::Command;
            Command::new("ps")
                .args(["-p", &pid.to_string(), "-o", "command="])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).to_lowercase().contains("whale-model-hub"))
                .unwrap_or(false)
        };
        if !is_whale { continue; }

        logging::info("main", &format!("stopping old instance pid={}", pid));
        #[cfg(windows)]
        {
            use std::process::Command;
            let _ = Command::new("taskkill").args(["/F", "/PID", &pid.to_string()]).output();
        }
        #[cfg(not(windows))]
        {
            use std::process::Command;
            let _ = Command::new("kill").arg(&pid.to_string()).output();
        }
    }
    // 等旧进程释放端口与锁。
    std::thread::sleep(Duration::from_millis(600));
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print_help();
        return;
    }

    // 自替换启动：双击新 exe 时，先关掉旧实例，再启动当前这个。
    // 这样用户只需一个 exe：重开即等价于"停止旧的 + 启动新的"。
    stop_old_instance();

    // 单实例锁：关掉旧实例后抢占固定端口，进程退出自动释放。
    // WHALE_LOCK_PORT 仅供并行验证/测试使用，默认仍是 18910。
    let lock_port = std::env::var("WHALE_LOCK_PORT").ok()
        .and_then(|s| s.parse::<u16>().ok()).unwrap_or(18910u16);
    let _instance_lock = loop {
        match std::net::TcpListener::bind(("127.0.0.1", lock_port)) {
            Ok(l) => break l,
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    };
    // 记录当前 pid，供下一次启动时关停。
    let _ = std::fs::write(config::pid_path(), std::process::id().to_string());

    let mut host: Option<String> = None;
    let mut port: Option<u16> = None;
    let mut admin_port: Option<u16> = None;
    let mut data_dir: Option<String> = None;
    let mut allow_lan = false;
    let mut no_browser = false;
    let mut open_browser = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--host" => {
                if let Some(v) = args.get(i + 1) { host = Some(v.clone()); i += 2; } else { i += 1; }
            }
            "--port" => {
                if let Some(v) = args.get(i + 1) {
                    match v.parse::<u16>() {
                        Ok(p) => port = Some(p),
                        Err(_) => { eprintln!("无效端口: {}", v); return; }
                    }
                    i += 2;
                } else { i += 1; }
            }
            "--admin-port" => {
                if let Some(v) = args.get(i + 1) {
                    match v.parse::<u16>() {
                        Ok(p) => admin_port = Some(p),
                        Err(_) => { eprintln!("无效管理端口: {}", v); return; }
                    }
                    i += 2;
                } else { i += 1; }
            }
            "--data-dir" => {
                if let Some(v) = args.get(i + 1) { data_dir = Some(v.clone()); i += 2; } else { i += 1; }
            }
            "--allow-lan" => { allow_lan = true; i += 1; }
            "--no-browser" => { no_browser = true; i += 1; }
            "--open-browser" => { open_browser = true; i += 1; }
            other => { eprintln!("未知参数: {}（用 --help 查看用法）", other); i += 1; }
        }
    }

    // 数据目录必须在 config::home() 第一次调用前设置。
    if let Some(d) = data_dir { std::env::set_var("WHALE_DATA_DIR", d); }

    let mut settings = config::load_settings();
    if let Some(h) = host { settings.server.host = h; }
    if let Some(p) = port { settings.server.port = p; }
    if let Some(p) = admin_port { settings.server.admin_port = p; }
    if settings.server.admin_port == settings.server.port {
        settings.server.admin_port = settings.server.port.saturating_add(1);
    }
    if allow_lan && is_loopback(&settings.server.host) {
        settings.server.host = "0.0.0.0".into();
    }
    settings.server.allow_lan = !is_loopback(&settings.server.host);
    if settings.server.allow_lan && std::env::var("WHALE_ADMIN_TOKEN").unwrap_or_default().is_empty() {
        eprintln!("[安全警告] 正在监听非本机地址但未设置 WHALE_ADMIN_TOKEN，管理接口将无鉴权暴露！");
    }
    let _ = config::save_settings(&settings);

    logging::info("main", &format!("=== Whale service starting, bind={}:{} === ", settings.server.host, settings.server.port));

    let mut pool = accounts::AccountPool::load(&settings.accounts.regions);
    pool.pool_enabled = settings.accounts.pool_enabled;
    pool.safety_line = settings.accounts.safety_line;
    pool.pool_members = settings.accounts.pool_members.clone();
    let limiter = Arc::new(store::RateLimiter::new(
        settings.limits.rpm, settings.limits.tpm, settings.limits.concurrency,
    ));
    // 豆包通道独立加载，失败不影响主通道启动。
    let mut doubao_pool = doubao::DoubaoPool::load();
    doubao_pool.pool_enabled = settings.doubao.pool_enabled;
    let state = Arc::new(GatewayState {
        settings: std::sync::Mutex::new(settings),
        pool: std::sync::Mutex::new(pool),
        doubao: std::sync::Mutex::new(doubao_pool),
        running: std::sync::Mutex::new(false),
        limiter,
        refresh_seq: std::sync::Mutex::new(0),
        rr_cursor: std::sync::atomic::AtomicUsize::new(0),
    });

    // 同时启动 API 端口与管理端口（各自独立监听、独立顺延）。
    let (api_port, admin_port) = match gateway::start_gateway(state.clone()) {
        Ok(ports) => ports,
        Err(e) => {
            logging::error("gateway", &format!("gateway start failed: {}", e));
            eprintln!("[whale] 网关启动失败: {}", e);
            return;
        }
    };

    // 后台检查更新：启动 20 秒后查一次，之后每 6 小时一次（只写缓存与日志，不自动安装）。
    update::spawn_auto_check();

    // 每日自动运营任务：启动 20 秒后首次执行，之后每分钟检查。
    let auto_state = state.clone();
    std::thread::Builder::new().name("whale-auto-ops".into()).stack_size(4 * 1024 * 1024).spawn(move || {
        std::thread::sleep(Duration::from_secs(20));
        loop {
            let r = gateway::run_auto_ops(&auto_state, false);
            if !r.get("skipped").and_then(|v| v.as_bool()).unwrap_or(false) {
                logging::info("auto-ops", &format!("daily auto ops: {} ok", r.get("success").unwrap_or(&serde_json::json!(0))));
            }
            std::thread::sleep(Duration::from_secs(60));
        }
    }).ok();

    // 后台状态探测：每 5 分钟对真实上游发一次最小请求，更新限流/停权状态。
    // 不靠本地推算；冷却中的账号跳过，等恢复时间到了再查，避免浪费真实额度。
    let status_state = state.clone();
    std::thread::Builder::new().name("whale-status".into()).stack_size(4 * 1024 * 1024).spawn(move || {
        loop {
            std::thread::sleep(Duration::from_secs(300));
            let n = gateway::probe_all_accounts(&status_state);
            logging::info("status", &format!("periodic probed {} accounts", n));
        }
    }).ok();

    // 后台刷新余额：每 5 分钟拉取真实上游余额，不写死。
    let credit_state = state.clone();
    std::thread::Builder::new().name("whale-credits".into()).stack_size(4 * 1024 * 1024).spawn(move || {
        loop {
            std::thread::sleep(Duration::from_secs(300));
            let settings = credit_state.settings.lock().unwrap().clone();
            let snapshot: Vec<_> = credit_state.pool.lock().unwrap().accounts.clone();
            let mut ok = 0;
            for a in &snapshot {
                if let Some((credits, expiry)) = upstream::fetch_credits(a, &settings) {
                    credit_state.pool.lock().unwrap().update_credits(&a.id, credits, expiry);
                    ok += 1;
                }
            }
            logging::info("credits", &format!("periodic refreshed {}/{} accounts", ok, snapshot.len()));
        }
    }).ok();

    // 两个端口都就绪后再打印地址；自动顺延时使用 start_gateway 写回的真实端口。
    for _ in 0..100 {
        std::thread::sleep(Duration::from_millis(100));
        if health_ok(api_port) && health_ok(admin_port) { break; }
    }

    let console_url = format!("http://127.0.0.1:{}/", admin_port);
    let api_url = format!("http://127.0.0.1:{}/v1", api_port);
    println!("Whale 管理页：{}", console_url);
    println!("对外 API Base URL：{}", api_url);
    logging::info("main", &format!("service ready: admin={} api={}", console_url, api_url));

    // 启动后主动弹一次管理页：Windows 下双击 bat 即为此模式；
    // 显式 --no-browser 时不弹（仅托盘常驻）。Linux 需显式 --open-browser。
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    let should_open = !no_browser || open_browser;
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let should_open = open_browser && !no_browser;
    if should_open {
        if let Err(e) = gateway::open_browser(&console_url) {
            eprintln!("[whale] 自动打开管理页失败（{}），请手动访问 {}", e, console_url);
        }
    }

    #[cfg(target_os = "windows")]
    {
        // 托盘常驻：左键点击 / 菜单打开管理页，右键菜单可退出服务。
        if let Err(e) = tray_win::run(console_url.clone(), api_url.clone()) {
            eprintln!("[whale] 托盘启动失败（{}）；服务仍在后台运行，请手动访问 {}", e, console_url);
            loop { std::thread::sleep(Duration::from_secs(3600)); }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Err(e) = tray::run(console_url.clone(), api_url.clone()) {
            eprintln!("[whale] 托盘启动失败（{}）；服务仍在后台运行，请手动访问 {}", e, console_url);
            loop { std::thread::sleep(Duration::from_secs(3600)); }
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        // Linux 服务器无桌面托盘，纯后台常驻，由 systemd 管理生命周期。
        let _ = (no_browser, open_browser);
        loop { std::thread::sleep(Duration::from_secs(3600)); }
    }
}

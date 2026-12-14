//! 在线更新：检查 GitHub Release → 下载对应平台产物 → 自替换安装并重启。
//!
//! 设计要点：
//! - 复用已有的 ureq / serde_json，不引入新依赖。
//! - 版本号唯一真相源仍是 `Cargo.toml`（`env!("CARGO_PKG_VERSION")`）。
//! - 只有检测到**更高**版本才允许下载，避免误降级。
//! - 安装阶段必须退出当前进程：Windows 由批处理等退出后静默安装，Linux/macOS 直接替换文件后重新拉起。

use std::io::{Read, Write};
use std::path::Path;
#[cfg(not(windows))]
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const REPO: &str = "zsky1/whale-model-hub";

/// GitHub API 基址。默认官方 API；内网/镜像环境可用 `WHALE_UPDATE_API` 指向自建代理，
/// 同时也让 CI 能用本地 mock 服务完整跑通「下载 → 替换 → 重启」。
fn api_base() -> String {
    std::env::var("WHALE_UPDATE_API")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "https://api.github.com".to_string())
}

fn latest_url() -> String {
    format!("{}/repos/{}/releases/latest", api_base(), REPO)
}

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

fn ua() -> String {
    format!("WhaleModelHub/{}", current_version())
}

// ---------------- 更新任务状态（供前端轮询） ----------------

#[derive(Debug, Clone, serde::Serialize)]
pub struct JobStatus {
    /// idle | downloading | installing | error | done
    pub status: String,
    /// 0..100
    pub progress: f64,
    pub received: u64,
    pub total: u64,
    pub message: String,
    pub version: String,
}

impl Default for JobStatus {
    fn default() -> Self {
        Self {
            status: "idle".into(),
            progress: 0.0,
            received: 0,
            total: 0,
            message: String::new(),
            version: String::new(),
        }
    }
}

static JOB: OnceLock<Mutex<JobStatus>> = OnceLock::new();

fn job_mutex() -> &'static Mutex<JobStatus> {
    JOB.get_or_init(|| Mutex::new(JobStatus::default()))
}

pub fn job() -> JobStatus {
    job_mutex().lock().map(|g| g.clone()).unwrap_or_default()
}

fn set_job<F: FnOnce(&mut JobStatus)>(f: F) {
    if let Ok(mut g) = job_mutex().lock() {
        f(&mut g);
    }
}

// ---------------- 检查结果缓存 ----------------

#[derive(Clone)]
struct Cache {
    checked_at: u64,
    json: serde_json::Value,
}

static CACHE: OnceLock<Mutex<Option<Cache>>> = OnceLock::new();

fn cache_mutex() -> &'static Mutex<Option<Cache>> {
    CACHE.get_or_init(|| Mutex::new(None))
}

// ---------------- 基础能力 ----------------

fn http_get(url: &str) -> Result<String, String> {
    let resp = ureq::get(url)
        .set("User-Agent", &ua())
        .set("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(20))
        .call()
        .map_err(|e| format!("请求 GitHub 失败: {}", e))?;
    resp.into_string()
        .map_err(|e| format!("读取 GitHub 响应失败: {}", e))
}

fn parse_ver(s: &str) -> Vec<u64> {
    s.trim()
        .trim_start_matches(['v', 'V'])
        .split('.')
        .map(|p| {
            p.chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse::<u64>()
                .unwrap_or(0)
        })
        .collect()
}

/// 语义化比较：latest 是否严格高于 current。
pub fn is_newer(latest: &str, current: &str) -> bool {
    let a = parse_ver(latest);
    let b = parse_ver(current);
    for i in 0..a.len().max(b.len()) {
        let x = *a.get(i).unwrap_or(&0);
        let y = *b.get(i).unwrap_or(&0);
        if x != y {
            return x > y;
        }
    }
    false
}

struct Latest {
    tag: String,
    version: String,
    name: String,
    notes: String,
    url: String,
    published: String,
    assets: Vec<serde_json::Value>,
}

fn fetch_latest() -> Result<Latest, String> {
    let body = http_get(&latest_url())?;
    let v: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("解析 Release 数据失败: {}", e))?;
    if v.get("tag_name").is_none() {
        let msg = v
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("未找到任何 Release");
        return Err(format!("GitHub: {}", msg));
    }
    let tag = v
        .get("tag_name")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    if tag.is_empty() {
        return Err("未找到任何 Release".into());
    }
    let assets = v
        .get("assets")
        .and_then(|a| a.as_array())
        .cloned()
        .unwrap_or_default();
    Ok(Latest {
        version: tag.trim_start_matches(['v', 'V']).to_string(),
        tag,
        name: v
            .get("name")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        notes: v
            .get("body")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        url: v
            .get("html_url")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        published: v
            .get("published_at")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        assets,
    })
}

/// 按当前平台挑选可自动安装的产物。
pub fn platform_asset(assets: &[serde_json::Value]) -> Option<serde_json::Value> {
    fn pick<F: Fn(&str) -> bool>(assets: &[serde_json::Value], pred: F) -> Option<serde_json::Value> {
        assets.iter().find(|a| {
            a.get("name")
                .and_then(|n| n.as_str())
                .map(|n| pred(&n.to_ascii_lowercase()))
                .unwrap_or(false)
        }).cloned()
    }
    #[cfg(windows)]
    {
        pick(assets, |n| n.ends_with(".exe") && n.contains("setup"))
    }
    #[cfg(target_os = "macos")]
    {
        pick(assets, |n| n.ends_with(".app.zip") && n.contains("macos"))
            .or_else(|| pick(assets, |n| n.ends_with(".dmg") && n.contains("macos")))
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        pick(assets, |n| {
            n.contains("linux") && (n.ends_with(".tar.gz") || n.ends_with(".tgz"))
        })
    }
}

fn asset_field(a: &serde_json::Value, key: &str) -> String {
    a.get(key).and_then(|x| x.as_str()).unwrap_or("").to_string()
}

// ---------------- 对外接口 ----------------

/// 检查更新。`force=false` 且 10 分钟内查过时直接返回缓存。
pub fn check(force: bool) -> serde_json::Value {
    let now = crate::store::now_ms();
    if !force {
        if let Ok(g) = cache_mutex().lock() {
            if let Some(c) = g.as_ref() {
                if now.saturating_sub(c.checked_at) < 10 * 60 * 1000 {
                    return c.json.clone();
                }
            }
        }
    }

    let mut out = serde_json::json!({
        "currentVersion": current_version(),
        "checkedAt": now,
        "platform": std::env::consts::OS,
        "hasUpdate": false,
    });

    match fetch_latest() {
        Ok(rel) => {
            let has = is_newer(&rel.version, current_version());
            let asset = platform_asset(&rel.assets);
            out["latestVersion"] = serde_json::json!(rel.version);
            out["tag"] = serde_json::json!(rel.tag);
            out["name"] = serde_json::json!(rel.name);
            out["notes"] = serde_json::json!(rel.notes);
            out["url"] = serde_json::json!(rel.url);
            out["publishedAt"] = serde_json::json!(rel.published);
            out["hasUpdate"] = serde_json::json!(has);
            out["installedCount"] = serde_json::json!(rel.assets.len());
            match asset {
                Some(a) => {
                    out["asset"] = serde_json::json!({
                        "name": asset_field(&a, "name"),
                        "size": a.get("size").and_then(|s| s.as_u64()).unwrap_or(0),
                        "url": asset_field(&a, "browser_download_url"),
                    });
                    out["autoInstall"] = serde_json::json!(true);
                }
                None => {
                    out["asset"] = serde_json::Value::Null;
                    out["autoInstall"] = serde_json::json!(false);
                    if has {
                        out["hint"] = serde_json::json!(format!(
                            "该版本没有适用于 {} 的安装包，请到 Release 页面手动下载",
                            std::env::consts::OS
                        ));
                    }
                }
            }
        }
        Err(e) => {
            out["error"] = serde_json::json!(e);
        }
    }

    if let Ok(mut g) = cache_mutex().lock() {
        *g = Some(Cache { checked_at: now, json: out.clone() });
    }
    out
}

/// 状态接口：当前版本 + 最近一次检查结果 + 更新任务进度。
pub fn status() -> serde_json::Value {
    let cached = cache_mutex()
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|c| c.json.clone()));
    serde_json::json!({
        "currentVersion": current_version(),
        "platform": std::env::consts::OS,
        "latest": cached,
        "job": job(),
    })
}

fn download(url: &str, dest: &Path) -> Result<u64, String> {
    let resp = ureq::get(url)
        .set("User-Agent", &ua())
        .timeout(Duration::from_secs(60))
        .call()
        .map_err(|e| format!("下载失败: {}", e))?;
    let total = resp
        .header("Content-Length")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    if let Some(parent) = dest.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut reader = resp.into_reader();
    let mut file = std::fs::File::create(dest).map_err(|e| format!("创建文件失败: {}", e))?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut received: u64 = 0;
    let mut last_pct: i64 = -1;
    loop {
        let n = reader.read(&mut buf).map_err(|e| format!("读取数据失败: {}", e))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).map_err(|e| format!("写入失败: {}", e))?;
        received += n as u64;
        let pct = if total > 0 { (received * 100 / total) as i64 } else { -1 };
        if pct != last_pct {
            last_pct = pct;
            set_job(|j| {
                j.received = received;
                j.total = total;
                j.progress = if total > 0 {
                    (received as f64 / total as f64) * 100.0
                } else {
                    0.0
                };
            });
        }
    }
    let _ = file.flush();
    if total > 0 && received != total {
        return Err(format!("下载不完整：{} / {} 字节", received, total));
    }
    Ok(received)
}

/// 开始下载并安装指定版本。返回 Ok 表示任务已在后台启动。
pub fn apply(version: &str) -> Result<(), String> {
    let cur = job();
    if cur.status == "downloading" || cur.status == "installing" {
        return Err("已有更新任务正在进行".into());
    }

    let info = check(true);
    if info.get("error").is_some() {
        return Err(info["error"].as_str().unwrap_or("检查更新失败").to_string());
    }
    let latest = info
        .get("latestVersion")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if version.is_empty() || latest != version {
        return Err(format!(
            "版本不一致：请求 {}，远端最新 {}",
            if version.is_empty() { "(空)" } else { version },
            if latest.is_empty() { "(未知)" } else { latest }
        ));
    }
    if info.get("hasUpdate").and_then(|v| v.as_bool()) != Some(true) {
        return Err("当前已是最新版本".into());
    }
    let asset = info
        .get("asset")
        .cloned()
        .filter(|a| !a.is_null())
        .ok_or_else(|| "该版本没有适用于本平台的安装包，请到 Release 页面手动下载".to_string())?;
    let name = asset_field(&asset, "name");
    let url = asset_field(&asset, "url");
    if name.is_empty() || url.is_empty() {
        return Err("安装包信息不完整".into());
    }

    set_job(|j| {
        *j = JobStatus {
            status: "downloading".into(),
            progress: 0.0,
            received: 0,
            total: asset.get("size").and_then(|s| s.as_u64()).unwrap_or(0),
            message: format!("正在下载 {}…", name),
            version: version.to_string(),
        };
    });

    let ver = version.to_string();
    std::thread::Builder::new()
        .name("whale-update".into())
        .stack_size(1024 * 1024)
        .spawn(move || {
            let dest = crate::config::home().join("updates").join(&name);
            if let Err(e) = download(&url, &dest) {
                set_job(|j| {
                    j.status = "error".into();
                    j.message = e;
                });
                return;
            }
            set_job(|j| {
                j.status = "installing".into();
                j.progress = 100.0;
                j.message = "正在安装并重启…".into();
            });
            match install(&dest, &ver) {
                Ok(()) => {
                    set_job(|j| {
                        j.status = "done".into();
                        j.message = "更新已完成，正在重启".into();
                    });
                    // 留出一次轮询窗口，让页面能看到"正在重启"
                    std::thread::sleep(Duration::from_millis(1200));
                    std::process::exit(0);
                }
                Err(e) => {
                    set_job(|j| {
                        j.status = "error".into();
                        j.message = e;
                    });
                }
            }
        })
        .map_err(|e| format!("启动更新线程失败: {}", e))?;
    Ok(())
}

fn install(file: &Path, version: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        install_windows(file, version)
    }
    #[cfg(target_os = "macos")]
    {
        install_macos(file, version)
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        install_unix(file, version)
    }
}

// ---------------- 平台安装实现 ----------------

/// Windows：退到批处理里等本进程退出，再静默安装到当前 exe 所在目录并重新启动。
#[cfg(windows)]
fn install_windows(file: &Path, _version: &str) -> Result<(), String> {
    use std::os::windows::process::CommandExt;

    let exe = std::env::current_exe().map_err(|e| format!("定位当前程序失败: {}", e))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "无法确定安装目录".to_string())?
        .to_path_buf();
    let target = dir.join("whale-model-hub.exe");
    let log_path = dir.join("whale-update.log");

    // NSIS 的 /D= 不能加引号，路径里一旦有空格就会拆成两个参数。
    // 默认安装目录（%LOCALAPPDATA%\WhaleModelHub）与常见便携目录都没有空格，
    // 真遇到空格就明确拒绝，避免装到别处后重启了旧程序。
    if dir.to_string_lossy().contains(' ') {
        return Err(format!(
            "安装目录包含空格（{}），无法静默覆盖安装；请手动运行安装包，或把程序移到无空格目录",
            dir.display()
        ));
    }

    let mut args_line = String::new();
    for a in std::env::args().skip(1) {
        args_line.push('"');
        args_line.push_str(&a.replace('"', ""));
        args_line.push_str("\" ");
    }

    // 全程写日志到安装目录下的 whale-update.log：自动更新失败时用户可直接把文件发过来。
    let script = format!(
        "@echo off\r\n\
         setlocal\r\n\
         set \"LOG={}\"\r\n\
         echo [1] updater start>>\"%LOG%\" 2>&1\r\n\
         :wait\r\n\
         tasklist /FI \"IMAGENAME eq whale-model-hub.exe\" 2>nul | find /I \"whale-model-hub.exe\" >nul\r\n\
         if not errorlevel 1 (\r\n\
         \x20 ping -n 2 127.0.0.1 >nul\r\n\
         \x20 goto wait\r\n\
         )\r\n\
         echo [2] old process gone>>\"%LOG%\" 2>&1\r\n\
         \"{}\" /S /D={} 1>>\"%LOG%\" 2>&1\r\n\
         echo [3] installer exit=%errorlevel%>>\"%LOG%\" 2>&1\r\n\
         ping -n 2 127.0.0.1 >nul\r\n\
         echo [4] relaunch>>\"%LOG%\" 2>&1\r\n\
         start \"\" \"{}\" {}\r\n\
         echo [5] done>>\"%LOG%\" 2>&1\r\n\
         del /q \"{}\" 2>nul\r\n\
         del \"%~f0\"\r\n",
        log_path.display(),
        file.display(),
        dir.display(),
        target.display(),
        args_line,
        file.display()
    );

    let bat = std::env::temp_dir().join("whale-model-hub-update.bat");
    std::fs::write(&bat, script).map_err(|e| format!("写入更新脚本失败: {}", e))?;

    // cmd /C 运行批处理；本进程退出后它继续执行，不受影响。
    std::process::Command::new("cmd")
        .arg("/C")
        .arg(&bat)
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .spawn()
        .map_err(|e| format!("启动更新脚本失败: {}", e))?;
    Ok(())
}

/// Linux：解压 tar.gz → 同目录原子替换 → 重新拉起。
#[cfg(all(not(windows), not(target_os = "macos")))]
fn install_unix(file: &Path, _version: &str) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    let exe = std::env::current_exe().map_err(|e| format!("定位当前程序失败: {}", e))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "无法确定安装目录".to_string())?
        .to_path_buf();

    let stage = dir.join(".whale-update-stage");
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(&stage).map_err(|e| format!("创建临时目录失败: {}", e))?;

    let status = std::process::Command::new("tar")
        .arg("-xzf")
        .arg(file)
        .arg("-C")
        .arg(&stage)
        .status()
        .map_err(|e| format!("解压失败（需要系统 tar）: {}", e))?;
    if !status.success() {
        let _ = std::fs::remove_dir_all(&stage);
        return Err(format!("解压安装包失败（tar 退出码 {:?}）", status.code()));
    }

    let bin = find_binary(&stage).ok_or_else(|| "安装包里没有找到可执行文件".to_string())?;
    let tmp_new = dir.join(".whale-new");
    let _ = std::fs::remove_file(&tmp_new);
    std::fs::copy(&bin, &tmp_new).map_err(|e| format!("复制新版本失败: {}", e))?;
    let _ = std::fs::set_permissions(&tmp_new, std::fs::Permissions::from_mode(0o755));
    std::fs::rename(&tmp_new, &exe).map_err(|e| {
        format!(
            "替换程序失败（{}）；如安装目录只读，请用原来方式以管理员/root 权限更新",
            e
        )
    })?;
    let _ = std::fs::remove_dir_all(&stage);

    // 延迟拉起：等本进程退出后端口与单实例锁才释放，过早启动会导致新实例顺延端口。
    relaunch_later(&exe)?;
    Ok(())
}

#[cfg(all(not(windows), not(target_os = "macos")))]
fn relaunch_later(exe: &Path) -> Result<(), String> {
    let mut cmd = std::process::Command::new("sh");
    cmd.arg("-c").arg("sleep 2; exec \"$0\" \"$@\"").arg(exe);
    for a in std::env::args().skip(1) {
        cmd.arg(a);
    }
    cmd.spawn()
        .map_err(|e| format!("重启失败，请手动启动程序: {}", e))?;
    Ok(())
}

/// macOS：解压 .app.zip → 替换整个 .app 包 → 重新打开。
#[cfg(target_os = "macos")]
fn install_macos(file: &Path, _version: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("定位当前程序失败: {}", e))?;
    let bundle = exe
        .ancestors()
        .find(|p| p.extension().map(|e| e == "app").unwrap_or(false))
        .map(|p| p.to_path_buf())
        .ok_or_else(|| "当前不是以 .app 方式运行，无法自动替换；请手动下载安装包".to_string())?;

    if file
        .extension()
        .map(|e| e.eq_ignore_ascii_case("dmg"))
        .unwrap_or(false)
    {
        let _ = std::process::Command::new("open").arg(file).spawn();
        return Err("该版本只提供 .dmg，已为你打开，请按提示拖拽覆盖安装".into());
    }

    let stage = std::env::temp_dir().join("whale-update-stage");
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(&stage).map_err(|e| format!("创建临时目录失败: {}", e))?;

    let st = std::process::Command::new("ditto")
        .arg("-x")
        .arg("-k")
        .arg(file)
        .arg(&stage)
        .status()
        .map_err(|e| format!("解压失败: {}", e))?;
    if !st.success() {
        return Err(format!("解压安装包失败（ditto 退出码 {:?}）", st.code()));
    }

    let new_app = find_app(&stage).ok_or_else(|| "压缩包里没有找到 .app".to_string())?;
    let parent = bundle
        .parent()
        .ok_or_else(|| "无法确定应用所在目录".to_string())?
        .to_path_buf();
    let staging = parent.join(".WhaleModelHub.app.new");
    let old = parent.join(".WhaleModelHub.app.old");
    let _ = std::fs::remove_dir_all(&staging);
    let _ = std::fs::remove_dir_all(&old);

    let st = std::process::Command::new("ditto")
        .arg(&new_app)
        .arg(&staging)
        .status()
        .map_err(|e| format!("复制新版本失败: {}", e))?;
    if !st.success() {
        return Err("复制新版本失败（可能没有写入权限，请把应用放在有权限的目录）".into());
    }

    std::fs::rename(&bundle, &old).map_err(|e| format!("备份旧版本失败: {}", e))?;
    if let Err(e) = std::fs::rename(&staging, &bundle) {
        let _ = std::fs::rename(&old, &bundle);
        return Err(format!("替换新版本失败: {}", e));
    }
    let _ = std::fs::remove_dir_all(&old);
    let _ = std::fs::remove_dir_all(&stage);

    std::process::Command::new("sh")
        .arg("-c")
        .arg("sleep 2; open -n \"$0\"")
        .arg(&bundle)
        .spawn()
        .map_err(|e| format!("重新打开应用失败，请手动启动: {}", e))?;
    Ok(())
}

#[cfg(all(not(windows), not(target_os = "macos")))]
fn find_binary(root: &Path) -> Option<PathBuf> {
    fn walk(dir: &Path, depth: usize) -> Option<PathBuf> {
        if depth > 3 {
            return None;
        }
        let mut dirs = Vec::new();
        for e in std::fs::read_dir(dir).ok()?.flatten() {
            let p = e.path();
            if p.is_dir() {
                dirs.push(p);
                continue;
            }
            let name = e.file_name().to_string_lossy().to_lowercase();
            if name == "whale-model-hub" || name == "whale-model-hub.exe" {
                return Some(p);
            }
        }
        for d in dirs {
            if let Some(p) = walk(&d, depth + 1) {
                return Some(p);
            }
        }
        None
    }
    walk(root, 0)
}

#[cfg(target_os = "macos")]
fn find_app(root: &Path) -> Option<PathBuf> {
    fn walk(dir: &Path, depth: usize) -> Option<PathBuf> {
        if depth > 3 {
            return None;
        }
        let mut dirs = Vec::new();
        for e in std::fs::read_dir(dir).ok()?.flatten() {
            let p = e.path();
            if p.extension().map(|x| x == "app").unwrap_or(false) {
                return Some(p);
            }
            if p.is_dir() {
                dirs.push(p);
            }
        }
        for d in dirs {
            if let Some(p) = walk(&d, depth + 1) {
                return Some(p);
            }
        }
        None
    }
    walk(root, 0)
}

/// 后台定时检查：启动 20 秒后查一次，之后每 6 小时一次，仅写日志与缓存。
pub fn spawn_auto_check() {
    std::thread::Builder::new()
        .name("whale-update-check".into())
        .stack_size(512 * 1024)
        .spawn(|| {
            std::thread::sleep(Duration::from_secs(20));
            loop {
                let r = check(true);
                if let Some(err) = r.get("error").and_then(|e| e.as_str()) {
                    crate::logging::info("update", &format!("检查更新失败: {}", err));
                } else if r.get("hasUpdate").and_then(|v| v.as_bool()) == Some(true) {
                    crate::logging::info(
                        "update",
                        &format!(
                            "发现新版本 {}（当前 {}）",
                            r.get("latestVersion").and_then(|v| v.as_str()).unwrap_or("?"),
                            current_version()
                        ),
                    );
                } else {
                    crate::logging::info("update", &format!("已是最新版本 {}", current_version()));
                }
                std::thread::sleep(Duration::from_secs(6 * 3600));
            }
        })
        .ok();
}

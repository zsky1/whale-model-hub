//! 豆包凭据：会话密封（Windows DPAPI / macOS·Linux AES-256-GCM）、浏览器扫码登录（CDP）、手动粘贴 Cookie。
//!
//! 与 WorkBuddy 的 OAuth 凭据完全隔离：豆包凭据写在 `data/doubao/sessions/*.bin`，
//! 删除或损坏都不会影响 WorkBuddy 账号池。

use crate::doubao::DoubaoFingerprint;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

/// 豆包鉴权必需的核心 cookie。缺任意一个都视为未登录。
pub const CORE_COOKIE_NAMES: &[&str] = &["sessionid", "sessionid_ss", "sid_tt", "uid_tt"];

/// 一次可用的豆包会话。
#[derive(Debug, Clone, Default)]
pub struct Session {
    /// 拼好的 `Cookie:` 头
    pub cookie_header: String,
    pub pairs: HashMap<String, String>,
    pub fingerprint: DoubaoFingerprint,
}

impl Session {
    /// 从 `a=1; b=2` 形式的字符串解析（手动粘贴走这里）。
    pub fn from_cookie_string(raw: &str) -> Self {
        let mut pairs = HashMap::new();
        for part in raw.split(';') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            if let Some((k, v)) = part.split_once('=') {
                let k = k.trim();
                if !k.is_empty() {
                    pairs.insert(k.to_string(), v.trim().to_string());
                }
            }
        }
        let header = pairs
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect::<Vec<_>>()
            .join("; ");
        Self { cookie_header: header, pairs, fingerprint: DoubaoFingerprint::default() }
    }

    /// 是否包含全部核心 cookie。
    pub fn is_complete(&self) -> bool {
        CORE_COOKIE_NAMES.iter().all(|n| self.pairs.get(*n).map(|v| !v.is_empty()).unwrap_or(false))
    }

    /// 账号标识：优先用 `uid_tt`，否则退回 cookie 头的哈希，保证同一账号稳定。
    pub fn account_id(&self) -> String {
        if let Some(uid) = self.pairs.get("uid_tt").filter(|v| !v.is_empty()) {
            let clean: String = uid.chars().filter(|c| c.is_ascii_alphanumeric()).take(32).collect();
            if !clean.is_empty() {
                return format!("doubao-{}", clean);
            }
        }
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(self.cookie_header.as_bytes());
        format!("doubao-{}", hex::encode(&digest[..8]))
    }
}

// ---------------- 凭据密封 ----------------
//
// Windows：DPAPI（当前用户作用域），主密钥由系统托管，换账户或换机器都解不开。
// macOS / Linux：没有 DPAPI，改用 AES-256-GCM，密钥放在 `data/doubao/credentials.key`
// 并强制 0600，密文与密钥分离；文件被拷到别的机器同样解不开。

#[cfg(windows)]
mod dpapi {
    use std::ptr;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPT_INTEGER_BLOB,
    };

    fn to_blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 }
    }

    pub fn protect(data: &[u8]) -> Option<Vec<u8>> {
        unsafe {
            let input = to_blob(data);
            let mut output = CRYPT_INTEGER_BLOB { cbData: 0, pbData: ptr::null_mut() };
            let ok = CryptProtectData(
                &input,
                ptr::null(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                0,
                &mut output,
            );
            if ok == 0 || output.pbData.is_null() {
                return None;
            }
            let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
            LocalFree(output.pbData as *mut core::ffi::c_void);
            Some(bytes)
        }
    }

    pub fn unprotect(data: &[u8]) -> Option<Vec<u8>> {
        unsafe {
            let input = to_blob(data);
            let mut output = CRYPT_INTEGER_BLOB { cbData: 0, pbData: ptr::null_mut() };
            let ok = CryptUnprotectData(
                &input,
                ptr::null_mut(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                0,
                &mut output,
            );
            if ok == 0 || output.pbData.is_null() {
                return None;
            }
            let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
            LocalFree(output.pbData as *mut core::ffi::c_void);
            Some(bytes)
        }
    }
}

/// 非 Windows 的密封实现：AES-256-GCM，密钥单独落盘且 0600。
#[cfg(not(windows))]
mod aes_seal {
    use aes_gcm::aead::{Aead, KeyInit};
    use aes_gcm::{Aes256Gcm, Nonce};
    use rand::RngCore;
    use std::fs;
    use std::io::Write;
    use std::path::{Path, PathBuf};

    const MAGIC: &[u8; 4] = b"WHL1";
    const NONCE_LEN: usize = 12;

    fn key_path() -> PathBuf {
        crate::config::doubao_dir().join("credentials.key")
    }

    /// 已经存在的密钥文件 mode 不会被 OpenOptions 改写，单独收紧一次。
    pub fn restrict(path: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
        #[cfg(not(unix))]
        {
            let _ = path;
        }
    }

    /// 读取本机密钥；第一次使用时生成 32 字节随机密钥。
    fn load_or_create_key() -> Result<[u8; 32], String> {
        let path = key_path();
        if let Ok(raw) = fs::read(&path) {
            if raw.len() == 32 {
                let mut key = [0u8; 32];
                key.copy_from_slice(&raw);
                return Ok(key);
            }
        }
        let mut key = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut key);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建密钥目录失败: {}", e))?;
        }
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&path).map_err(|e| format!("创建密钥失败: {}", e))?;
        f.write_all(&key).map_err(|e| format!("写入密钥失败: {}", e))?;
        drop(f);
        restrict(&path);
        Ok(key)
    }

    pub fn seal(plain: &[u8]) -> Result<Vec<u8>, String> {
        let key = load_or_create_key()?;
        let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| format!("初始化加密器失败: {}", e))?;
        let mut nonce_bytes = [0u8; NONCE_LEN];
        rand::thread_rng().fill_bytes(&mut nonce_bytes);
        let ct = cipher
            .encrypt(Nonce::from_slice(&nonce_bytes), plain)
            .map_err(|_| "AES-256-GCM 加密失败".to_string())?;
        let mut out = Vec::with_capacity(MAGIC.len() + NONCE_LEN + ct.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    pub fn open(sealed: &[u8]) -> Option<Vec<u8>> {
        if sealed.len() <= MAGIC.len() + NONCE_LEN || &sealed[..MAGIC.len()] != MAGIC {
            return None;
        }
        let key = load_or_create_key().ok()?;
        let cipher = Aes256Gcm::new_from_slice(&key).ok()?;
        let nonce = Nonce::from_slice(&sealed[MAGIC.len()..MAGIC.len() + NONCE_LEN]);
        cipher.decrypt(nonce, &sealed[MAGIC.len() + NONCE_LEN..]).ok()
    }
}

/// 落盘格式：密封后的 JSON。凭据明文绝不写盘。
#[derive(serde::Serialize, serde::Deserialize)]
struct SealedSession {
    cookie: String,
    #[serde(default)]
    pairs: HashMap<String, String>,
    #[serde(default)]
    fingerprint: DoubaoFingerprint,
}

/// 会话文件同样收紧到 0600（Windows 上是当前用户 ACL，无需额外处理）。
fn restrict_session_file(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// 保存会话：Windows 用 DPAPI，其它平台用 AES-256-GCM。
pub fn save_session(id: &str, session: &Session) -> Result<(), String> {
    let path = crate::config::doubao_session_path(id);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建会话目录失败: {}", e))?;
    }
    let payload = SealedSession {
        cookie: session.cookie_header.clone(),
        pairs: session.pairs.clone(),
        fingerprint: session.fingerprint.clone(),
    };
    let json = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;

    #[cfg(windows)]
    let sealed = dpapi::protect(&json).ok_or_else(|| "DPAPI 加密失败".to_string())?;
    #[cfg(not(windows))]
    let sealed = aes_seal::seal(&json)?;

    fs::write(&path, sealed).map_err(|e| format!("写入会话失败: {}", e))?;
    restrict_session_file(&path);
    Ok(())
}

/// 读取会话。文件不存在 / 换机器 / 换账户解不开，都返回 None，由调用方提示重新登录。
pub fn load_session(id: &str) -> Option<Session> {
    let path = crate::config::doubao_session_path(id);
    let raw = fs::read(&path).ok()?;

    #[cfg(windows)]
    let json = dpapi::unprotect(&raw)?;
    #[cfg(not(windows))]
    let json = aes_seal::open(&raw)?;

    let sealed: SealedSession = serde_json::from_slice(&json).ok()?;
    Some(Session {
        cookie_header: sealed.cookie,
        pairs: sealed.pairs,
        fingerprint: sealed.fingerprint,
    })
}

pub fn delete_session(id: &str) {
    let _ = fs::remove_file(crate::config::doubao_session_path(id));
}

// ---------------- 浏览器扫码登录（CDP） ----------------

/// 一次进行中的扫码登录。
pub struct QrLogin {
    child: std::process::Child,
    pub port: u16,
    pub started_at: u64,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// 显式指定的浏览器可执行文件，优先于所有自动探测。
///
/// 服务器、AppImage、非标准安装位置都可以用它兜底。
fn env_browser() -> Option<PathBuf> {
    for var in ["WHALE_DOUBAO_CHROME", "DSH_DOUBAO_CHROME"] {
        if let Ok(v) = std::env::var(var) {
            let v = v.trim();
            if v.is_empty() {
                continue;
            }
            let p = PathBuf::from(v);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// 在 PATH 里按名字找可执行文件（Linux 的 snap / 包管理器安装会落在这里）。
fn from_path(names: &[&str]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(path) = std::env::var("PATH") else { return out };
    for dir in std::env::split_paths(&path) {
        for name in names {
            let p = dir.join(name);
            if p.is_file() {
                out.push(p);
            }
        }
    }
    out
}

/// Windows：Chrome 优先，Edge 兜底。
#[cfg(windows)]
fn browser_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let roots: Vec<PathBuf> = [
        std::env::var("LOCALAPPDATA").ok(),
        std::env::var("ProgramFiles").ok(),
        std::env::var("ProgramFiles(x86)").ok(),
    ]
    .into_iter()
    .flatten()
    .map(PathBuf::from)
    .collect();
    for root in roots {
        out.push(root.join("Google").join("Chrome").join("Application").join("chrome.exe"));
        out.push(root.join("Microsoft").join("Edge").join("Application").join("msedge.exe"));
    }
    // 常见兜底路径（LOCALAPPDATA 缺失时）
    out.push(PathBuf::from("C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe"));
    out.push(PathBuf::from("C:\\Program Files (x86)\\Google\\Chrome\\Application\\chrome.exe"));
    out.push(PathBuf::from("C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe"));
    out.extend(from_path(&["chrome.exe", "msedge.exe"]));
    out
}

/// macOS：/Applications 与 ~/Applications 下的 .app 包内可执行文件。
#[cfg(target_os = "macos")]
fn browser_candidates() -> Vec<PathBuf> {
    let bundles = [
        ("Google Chrome.app", "Google Chrome"),
        ("Microsoft Edge.app", "Microsoft Edge"),
        ("Chromium.app", "Chromium"),
        ("Brave Browser.app", "Brave Browser"),
    ];
    let mut roots = vec![PathBuf::from("/Applications")];
    if let Ok(home) = std::env::var("HOME") {
        roots.push(PathBuf::from(home).join("Applications"));
    }
    let mut out = Vec::new();
    for root in roots {
        for (app, bin) in bundles {
            out.push(root.join(app).join("Contents").join("MacOS").join(bin));
        }
    }
    out.extend(from_path(&["google-chrome", "chromium", "microsoft-edge"]));
    out
}

/// Linux：包管理器 / snap / flatpak / AppImage 布局都覆盖。
#[cfg(all(unix, not(target_os = "macos")))]
fn browser_candidates() -> Vec<PathBuf> {
    let mut out = from_path(&[
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "microsoft-edge",
        "microsoft-edge-stable",
        "brave-browser",
    ]);
    for p in [
        "/opt/google/chrome/chrome",
        "/opt/microsoft/msedge/msedge",
        "/snap/bin/chromium",
        "/snap/bin/google-chrome",
        "/var/lib/flatpak/exports/bin/com.google.Chrome",
        "/var/lib/flatpak/exports/bin/org.chromium.Chromium",
    ] {
        out.push(PathBuf::from(p));
    }
    if let Ok(home) = std::env::var("HOME") {
        let home = PathBuf::from(home);
        out.push(home.join(".local/share/flatpak/exports/bin/com.google.Chrome"));
        out.push(home.join(".local/share/flatpak/exports/bin/org.chromium.Chromium"));
    }
    out
}

pub fn find_browser() -> Option<PathBuf> {
    if let Some(p) = env_browser() {
        return Some(p);
    }
    browser_candidates().into_iter().find(|p| p.is_file())
}

const NO_BROWSER_MSG: &str = "未找到 Chromium 内核浏览器（Chrome / Edge / Chromium）。\
可安装其一，或用环境变量 WHALE_DOUBAO_CHROME 指定浏览器可执行文件，或改用手动粘贴 Cookie。";

/// 启动一个独立的 Chrome/Edge 窗口打开豆包登录页，并开启 CDP。
///
/// 使用独立 user-data-dir：不与用户日常浏览器抢锁，也不复用它的登录态。
pub fn start_qr_login() -> Result<QrLogin, String> {
    let browser = find_browser().ok_or_else(|| NO_BROWSER_MSG.to_string())?;
    let profile = crate::config::doubao_dir().join("browser-profile");
    let _ = fs::create_dir_all(&profile);
    // DevToolsActivePort 是每次启动重写的，先删掉避免读到上次的端口
    let port_file = profile.join("DevToolsActivePort");
    let _ = fs::remove_file(&port_file);

    let mut cmd = std::process::Command::new(&browser);
    cmd.arg("--remote-debugging-port=0")
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-popup-blocking");
    // 容器 / 无桌面环境常见的两个坑：/dev/shm 太小与以 root 运行时沙箱拒绝启动
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        cmd.arg("--disable-dev-shm-usage");
        if std::env::var("USER").map(|u| u == "root").unwrap_or(false) {
            cmd.arg("--no-sandbox");
        }
    }
    cmd.arg("https://www.doubao.com/chat/");

    let mut child = cmd.spawn().map_err(|e| format!("启动浏览器失败: {}", e))?;

    // 等 DevToolsActivePort 出现，最多 20 秒
    let mut port: Option<u16> = None;
    for _ in 0..80 {
        std::thread::sleep(std::time::Duration::from_millis(250));
        if let Ok(text) = fs::read_to_string(&port_file) {
            if let Some(line) = text.lines().next() {
                if let Ok(p) = line.trim().parse::<u16>() {
                    port = Some(p);
                    break;
                }
            }
        }
        if let Ok(Some(_)) = child.try_wait() {
            break;
        }
    }
    let port = match port {
        Some(p) => p,
        None => {
            let _ = child.kill();
            return Err("浏览器调试端口未就绪，请重试或改用手动粘贴 Cookie".into());
        }
    };

    Ok(QrLogin { child, port, started_at: now_ms() })
}

/// 通过 CDP 的 browser 级 WebSocket 拉取全部 cookie。
fn fetch_cookies(port: u16) -> Result<(HashMap<String, String>, String), String> {
    use tungstenite::{connect, Message};

    let version_url = format!("http://127.0.0.1:{}/json/version", port);
    let resp = ureq::get(&version_url)
        .timeout(std::time::Duration::from_secs(5))
        .call()
        .map_err(|e| format!("读取 CDP 版本信息失败: {}", e))?;
    let v: serde_json::Value = resp.into_json().map_err(|e| format!("解析 CDP 版本信息失败: {}", e))?;
    let ws_url = v.get("webSocketDebuggerUrl").and_then(|x| x.as_str())
        .ok_or_else(|| "CDP 未返回 webSocketDebuggerUrl".to_string())?
        .to_string();
    let ua = v.get("User-Agent").and_then(|x| x.as_str()).unwrap_or("").to_string();

    let (mut socket, _) = connect(ws_url.as_str()).map_err(|e| format!("连接 CDP 失败: {}", e))?;
    socket
        .send(Message::Text("{\"id\":1,\"method\":\"Storage.getCookies\"}".to_string().into()))
        .map_err(|e| format!("发送 CDP 指令失败: {}", e))?;

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if std::time::Instant::now() > deadline {
            return Err("CDP 取 cookie 超时".into());
        }
        let msg = socket.read().map_err(|e| format!("读取 CDP 响应失败: {}", e))?;
        let text = match msg {
            Message::Text(t) => t.to_string(),
            _ => continue,
        };
        let v: serde_json::Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if v.get("id").and_then(|x| x.as_u64()) != Some(1) {
            continue;
        }
        let mut pairs = HashMap::new();
        if let Some(arr) = v.pointer("/result/cookies").and_then(|x| x.as_array()) {
            for c in arr {
                let name = c.get("name").and_then(|x| x.as_str()).unwrap_or("");
                let value = c.get("value").and_then(|x| x.as_str()).unwrap_or("");
                let domain = c.get("domain").and_then(|x| x.as_str()).unwrap_or("");
                if name.is_empty() || !is_doubao_domain(domain) {
                    continue;
                }
                pairs.insert(name.to_string(), value.to_string());
            }
        }
        let _ = socket.close(None);
        return Ok((pairs, ua));
    }
}

fn is_doubao_domain(domain: &str) -> bool {
    let d = domain.trim_start_matches('.');
    d == "doubao.com"
        || d.ends_with(".doubao.com")
        || d == "bytedance.com"
        || d.ends_with(".bytedance.com")
        || d.ends_with(".zijieapi.com")
}

/// 轮询登录结果。
///
/// 返回 Ok(None) 表示还没扫完；Ok(Some(session)) 表示登录成功。
pub fn poll_qr_login(login: &mut QrLogin) -> Result<Option<Session>, String> {
    // 用户 5 分钟内没完成就放弃，避免浏览器窗口挂一整天
    if now_ms().saturating_sub(login.started_at) > 5 * 60 * 1000 {
        let _ = login.child.kill();
        return Err("扫码超时，请重新发起登录".into());
    }
    let (pairs, ua) = fetch_cookies(login.port)?;
    let mut session = Session {
        cookie_header: String::new(),
        pairs,
        fingerprint: DoubaoFingerprint::default(),
    };
    session.cookie_header = session
        .pairs
        .iter()
        .map(|(k, v)| format!("{}={}", k, v))
        .collect::<Vec<_>>()
        .join("; ");
    if !session.is_complete() {
        return Ok(None);
    }
    if !ua.is_empty() {
        session.fingerprint.user_agent = ua;
    }
    session.fingerprint.referer = "chrome://doubao-chat/".into();
    Ok(Some(session))
}

pub fn stop_qr_login(login: &mut QrLogin) {
    let _ = login.child.kill();
}

/// 进行中的扫码登录会话表，供管理页轮询。
pub fn logins() -> &'static std::sync::Mutex<HashMap<String, QrLogin>> {
    use std::sync::{Mutex, OnceLock};
    static LOGINS: OnceLock<Mutex<HashMap<String, QrLogin>>> = OnceLock::new();
    LOGINS.get_or_init(|| Mutex::new(HashMap::new()))
}

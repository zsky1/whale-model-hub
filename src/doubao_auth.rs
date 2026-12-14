//! 豆包凭据：会话密封（Windows DPAPI / macOS·Linux AES-256-GCM）、浏览器扫码登录（CDP）、手动粘贴 Cookie。
//!
//! 与 WorkBuddy 的 OAuth 凭据完全隔离：豆包凭据写在 `data/doubao/sessions/*.bin`，
//! 删除或损坏都不会影响 WorkBuddy 账号池。

use crate::doubao::DoubaoFingerprint;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

/// 豆包鉴权唯一必需的 cookie。
///
/// 只认 `sessionid`：网页登录后它才是真正的会话票据；`sessionid_ss` / `sid_tt` /
/// `uid_tt` 等都是登录时顺带下发的配套 cookie，缺了不该判死（曾因强制四项齐全，
/// 用户只复制一行 sessionid 时永远提示「不完整」）。
pub const REQUIRED_COOKIE: &str = "sessionid";

/// 完整网页登录通常会一起下发的 cookie，只用于给用户提示「建议整段复制」。
pub const PREFERRED_COOKIE_NAMES: &[&str] =
    &["sessionid_ss", "sid_tt", "uid_tt", "sid_guard", "passport_csrf_token"];

/// 一次可用的豆包会话。
#[derive(Debug, Clone, Default)]
pub struct Session {
    /// 拼好的 `Cookie:` 头
    pub cookie_header: String,
    pub pairs: HashMap<String, String>,
    pub fingerprint: DoubaoFingerprint,
}

impl Session {
    /// 解析用户粘贴的内容。容错范围（都是真实用户会贴的形态）：
    ///
    /// - 整行 `Cookie:` 请求头（`cookie: a=1; b=2`），含大小写与首尾引号；
    /// - DevTools → Application → Cookies 表格里复制出的 `name<TAB>value` 多行文本；
    /// - `a=1; b=2`、换行分隔、`a: 1` 三种键值写法；
    /// - 只贴 `sessionid` 的值本身（32 位十六进制、无等号）。
    pub fn from_cookie_string(raw: &str) -> Self {
        let pairs = parse_pairs(raw);
        let header = join_pairs(&pairs);
        Self { cookie_header: header, pairs, fingerprint: DoubaoFingerprint::default() }
    }

    pub fn value(&self, name: &str) -> Option<&str> {
        self.pairs.get(name).map(|v| v.trim()).filter(|v| !v.is_empty())
    }

    /// 能否拿去访问上游：只认 `sessionid`。
    pub fn has_session(&self) -> bool {
        self.value(REQUIRED_COOKIE).is_some()
    }

    /// 标准网页登录才有的配套 cookie 是否齐全；缺了不阻塞，只用来提示。
    pub fn missing_preferred(&self) -> Vec<String> {
        PREFERRED_COOKIE_NAMES
            .iter()
            .filter(|n| self.value(n).is_none())
            .map(|n| (*n).to_string())
            .collect()
    }

    /// 兼容旧调用：四个核心 cookie 齐全。仅用于诊断展示，不再当作登录门槛。
    pub fn is_complete(&self) -> bool {
        self.has_session() && self.missing_preferred().is_empty()
    }

    /// 账号标识：优先用 `uid_tt`，否则退回 cookie 头的哈希，保证同一账号稳定。
    pub fn account_id(&self) -> String {
        if let Some(uid) = self.value("uid_tt") {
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

/// 拼 Cookie 头：`sessionid` 放最前，其余按名字排序，便于肉眼核对与日志比对。
fn join_pairs(pairs: &HashMap<String, String>) -> String {
    let mut names: Vec<&String> = pairs.keys().collect();
    names.sort();
    if let Some(pos) = names.iter().position(|n| n.as_str() == REQUIRED_COOKIE) {
        let first = names.remove(pos);
        names.insert(0, first);
    }
    names.iter().map(|k| format!("{}={}", k, pairs[*k])).collect::<Vec<_>>().join("; ")
}

fn trim_quotes(s: &str) -> &str {
    s.trim().trim_matches(|c| c == '"' || c == '\'' || c == '`')
}

/// 值本身是否像一个会话票据（用户只复制了 Value 单元格）。
fn looks_like_ticket(s: &str) -> bool {
    let s = s.trim();
    (16..=256).contains(&s.len()) && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '%')
}

fn insert_pair(pairs: &mut HashMap<String, String>, key: &str, value: &str) {
    let key = trim_quotes(key).trim();
    let value = trim_quotes(value).trim();
    // 表头行（Name / Value）、空值、含空格或冒号的键都不是 cookie
    if key.is_empty() || value.is_empty() || key.contains(' ') || key.contains(':') {
        return;
    }
    if key.eq_ignore_ascii_case("name") || key.eq_ignore_ascii_case("value") {
        return;
    }
    pairs.insert(key.to_string(), value.to_string());
}

fn parse_pairs(raw: &str) -> HashMap<String, String> {
    let mut pairs: HashMap<String, String> = HashMap::new();

    // 整段粘贴常带 `Cookie:` 前缀；先剥掉再看主体
    let mut text = trim_quotes(raw.trim());
    if text.len() > 7 && text.is_char_boundary(7) && text[..7].eq_ignore_ascii_case("cookie:") {
        text = text[7..].trim();
    }

    for seg in text.split(|c| c == ';' || c == '\n') {
        let seg = trim_quotes(seg.trim());
        if seg.is_empty() {
            continue;
        }
        // DevTools 表格复制：name \t value \t domain ...
        if let Some((k, rest)) = seg.split_once('\t') {
            insert_pair(&mut pairs, k, rest.split('\t').next().unwrap_or(""));
            continue;
        }
        if let Some((k, v)) = seg.split_once('=') {
            insert_pair(&mut pairs, k, v);
            continue;
        }
        // `sessionid: xxxx`
        if let Some((k, v)) = seg.split_once(':') {
            insert_pair(&mut pairs, k, v);
        }
    }

    // 只贴了值：当作 sessionid
    if pairs.is_empty() && looks_like_ticket(text) && !text.contains(' ') {
        pairs.insert(REQUIRED_COOKIE.to_string(), text.to_string());
    }

    pairs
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
    /// 最近一次从浏览器抓到的 cookie 数量，供前端显示进度
    pub cookies: usize,
    /// 首次出现 sessionid 的时间（游客态也可能有 sessionid，不能据此判定登录）
    logged_at: u64,
    /// 上次向上游校验账号信息的时间
    probe_at: u64,
    /// 上游确认过的昵称：只有它才能证明真的登录了
    probed_name: Option<String>,
    /// 最近一次 CDP 取 Cookie 的错误；扫码中途失败不结束会话，便于重试
    last_error: Option<String>,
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
        .arg("--disable-popup-blocking")
        // Chrome 111+ 会拒绝来源不明的 CDP WebSocket 握手，必须放行
        .arg("--remote-allow-origins=*")
        // 独立窗口里不继承用户常用账号，避免「已登录」假象
        .arg("--new-window");
    // 容器 / 无桌面环境常见的两个坑：/dev/shm 太小与以 root 运行时沙箱拒绝启动
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        cmd.arg("--disable-dev-shm-usage");
        if std::env::var("USER").map(|u| u == "root").unwrap_or(false) {
            cmd.arg("--no-sandbox");
        }
    }
    cmd.arg("https://www.doubao.com/chat/");

    // 浏览器自身的输出落到 data/doubao/browser.log：启动失败、策略拦截都能事后查
    let log_path = crate::config::doubao_dir().join("browser.log");
    if let Ok(log) = fs::File::create(&log_path) {
        if let Ok(log_err) = log.try_clone() {
            cmd.stdout(std::process::Stdio::from(log));
            cmd.stderr(std::process::Stdio::from(log_err));
        }
    }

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

    Ok(QrLogin {
        child,
        port,
        started_at: now_ms(),
        cookies: 0,
        logged_at: 0,
        probe_at: 0,
        probed_name: None,
        last_error: None,
    })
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
/// 返回 Ok(None) 表示还没扫完；Ok(Some(session)) 表示扫码已完成。
///
/// 关键点：游客访问也会下发 sessionid，所以「有 sessionid」不能当作登录成功。
/// 这里改为向上游要一次账号昵称（最多 5 秒一次）作为判据；若上游一直不认，
/// 45 秒后仍然放行，交由入池校验把失败原因显示出来，避免前端无限等待。
pub fn poll_qr_login(login: &mut QrLogin) -> Result<Option<Session>, String> {
    // 用户 5 分钟内没完成就放弃，避免浏览器窗口挂一整天
    if now_ms().saturating_sub(login.started_at) > 5 * 60 * 1000 {
        let _ = login.child.kill();
        return Err(format!(
            "扫码超时（最近一次抓到 {} 个 cookie）。请在弹出的窗口里完成扫码，或改用手动粘贴 Cookie",
            login.cookies
        ));
    }
    let (pairs, ua) = match fetch_cookies(login.port) {
        Ok(v) => {
            login.last_error = None;
            v
        }
        Err(e) => {
            // CDP 连接偶发失败很常见（浏览器刚启动、页面跳转），不要直接结束会话，
            // 否则页面只看到「登录会话不存在」而不知道真正原因。
            login.last_error = Some(e);
            return Ok(None);
        }
    };
    let mut session = Session::default();
    session.pairs = pairs;
    session.cookie_header = join_pairs(&session.pairs);
    login.cookies = session.pairs.len();
    if !session.has_session() {
        login.logged_at = 0;
        return Ok(None);
    }
    if !ua.is_empty() {
        session.fingerprint.user_agent = ua.clone();
    }
    session.fingerprint.referer = "chrome://doubao-chat/".into();

    let now = now_ms();
    if login.logged_at == 0 {
        login.logged_at = now;
    }
    if login.probed_name.is_none() && now.saturating_sub(login.probe_at) >= 5_000 {
        login.probe_at = now;
        if let Some(name) = crate::doubao_api::fetch_account_name(&session) {
            login.probed_name = Some(name);
            login.last_error = None;
        } else {
            login.last_error = Some("已抓到 Cookie，但上游还没确认登录；请在弹出的窗口里完成扫码".into());
        }
    }
    let waited = now.saturating_sub(login.logged_at);
    if login.probed_name.is_some() || waited >= 45_000 {
        Ok(Some(session))
    } else {
        Ok(None)
    }
}

pub fn stop_qr_login(login: &mut QrLogin) {
    let _ = login.child.kill();
}

/// 扫码期间上游确认到的昵称（用于入池时直接显示，省一次请求）。
pub fn qr_nickname(login: &QrLogin) -> Option<String> {
    login.probed_name.clone()
}

/// 最近一次 CDP / 校验错误，供管理页持续显示（不再一闪而过）。
pub fn qr_error(login: &QrLogin) -> Option<String> {
    login.last_error.clone()
}

/// 进行中的扫码登录会话表，供管理页轮询。
pub fn logins() -> &'static std::sync::Mutex<HashMap<String, QrLogin>> {
    use std::sync::{Mutex, OnceLock};
    static LOGINS: OnceLock<Mutex<HashMap<String, QrLogin>>> = OnceLock::new();
    LOGINS.get_or_init(|| Mutex::new(HashMap::new()))
}

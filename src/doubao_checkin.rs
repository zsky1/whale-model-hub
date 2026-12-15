//! 豆包每日签到：在一次性无头浏览器里让官方活动页自己生成请求。
//!
//! 为什么不能直接 POST：活动接口的签名由页面 SDK 现场生成，纯 HTTP 请求实测返回
//! 710010702，且有失败后吃掉当天领取机会的记录。这里照官方页面的流程：
//! 恢复会话 Cookie → 打开活动页 → 用桌面兼容 UA + Client Hints 重载 →
//! 核验身份 → 读取官方任务状态 → 原生鼠标事件点一次「立即签到」 →
//! 回读领取响应与活动状态。全程最多放行一笔领取请求，失败后标记为待核对，不自动重试。
//!
//! 参考实现：github.com/Jensen0925/dsh-doubao-dock 的 src/doubao/browser-checkin.ts。

use crate::doubao::DoubaoCheckin;
use crate::doubao_api::{assert_business, parse_claim_result, parse_daily_task, DailyTask};
use crate::doubao_auth::Session;
use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{connect, Message, WebSocket};

const ORIGIN: &str = "https://www.doubao.com";
const PAGE_URL: &str = "https://www.doubao.com/pc/agent-explore?enter_method=fixed_entry";
const CAMPAIGN_PATH: &str = "/alice/ug/campaign/v3/detail/";
const CHECKIN_PATH: &str = "/alice/ug/campaign/landing/checkin";
const GROUP: &str = "pc_incentive_task_mvp_v3";
/// 活动页据此判断"豆包电脑版"环境；与真实 Client Hints 一起设置，缺一不可
const COMPAT_MARKER: &str = "SamanthaDoubao/2.38.18";
const TOTAL_TIMEOUT: Duration = Duration::from_secs(120);

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

#[derive(Debug, Clone)]
pub struct CheckError {
    pub code: String,
    pub message: String,
}

impl CheckError {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self { code: code.into(), message: message.into() }
    }
}

impl From<String> for CheckError {
    fn from(message: String) -> Self {
        Self::new("CHECKIN_BROWSER_ERROR", message)
    }
}

#[derive(Debug, Clone, Default)]
pub struct CheckinOutcome {
    pub status: String,
    pub reward: f64,
    pub code: String,
    pub message: String,
    pub needs_review: bool,
}

impl CheckinOutcome {
    pub fn error(code: &str, message: impl Into<String>) -> Self {
        Self { status: "error".into(), reward: 0.0, code: code.into(), message: message.into(), needs_review: false }
    }

    pub fn counts_as_attempt(&self) -> bool {
        self.status == "error"
    }

    pub fn to_record(&self, date: &str) -> DoubaoCheckin {
        DoubaoCheckin {
            date: date.into(),
            status: self.status.clone(),
            reward: self.reward,
            attempts: 0,
            checked_at: now_ms(),
            code: self.code.clone(),
            message: self.message.clone(),
            needs_review: self.needs_review,
        }
    }
}

// ---------------- CDP 最小封装 ----------------

type Ws = WebSocket<MaybeTlsStream<TcpStream>>;

struct Cdp {
    ws: Ws,
    next: u64,
    page: Option<String>,
    /// 异步事件先入队，由调用方在处理窗口统一消费
    events: Vec<Value>,
}

impl Cdp {
    fn connect(url: &str) -> Result<Self, CheckError> {
        let (ws, _) = connect(url)
            .map_err(|e| CheckError::new("BROWSER_PROTOCOL", format!("连接签到浏览器失败: {e}")))?;
        Ok(Self { ws, next: 1, page: None, events: Vec::new() })
    }

    fn send(&mut self, method: &str, params: Value, session: Option<&str>) -> Result<u64, CheckError> {
        let id = self.next;
        self.next += 1;
        let mut frame = json!({"id": id, "method": method, "params": params});
        if let Some(s) = session {
            frame["sessionId"] = json!(s);
        }
        self.ws
            .send(Message::Text(frame.to_string().into()))
            .map_err(|e| CheckError::new("BROWSER_PROTOCOL", format!("发送 CDP 指令失败: {e}")))?;
        Ok(id)
    }

    fn call(&mut self, method: &str, params: Value, session: Option<&str>) -> Result<Value, CheckError> {
        let id = self.send(method, params, session)?;
        loop {
            let msg = self.ws.read()
                .map_err(|e| CheckError::new("BROWSER_PROTOCOL", format!("读取 CDP 响应失败: {e}")))?;
            match msg {
                Message::Text(text) => {
                    let text = text.to_string();
                    let v: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({}));
                    if v.get("id").and_then(|x| x.as_u64()) == Some(id) {
                        if let Some(err) = v.get("error") {
                            return Err(CheckError::new("BROWSER_PROTOCOL", format!("CDP {method} 失败: {err}")));
                        }
                        return Ok(v.get("result").cloned().unwrap_or_else(|| json!({})));
                    }
                    self.events.push(v);
                }
                Message::Ping(payload) => {
                    let _ = self.ws.send(Message::Pong(payload));
                }
                Message::Close(_) => return Err(CheckError::new("BROWSER_CLOSED", "签到浏览器已退出")),
                _ => {}
            }
        }
    }

    fn page_call(&mut self, method: &str, params: Value) -> Result<Value, CheckError> {
        let session = self.page.clone().ok_or_else(|| CheckError::new("BROWSER_PROTOCOL", "未连接签到页面"))?;
        self.call(method, params, Some(&session))
    }

    /// 事件只有在读取下一条 CDP 消息时才会到达。用一次廉价求值把窗口内事件冲出来，
    /// 避免给 WebSocket 加读超时（不同 tungstenite 版本的底层流 API 不一致）。
    fn pump(&mut self) -> Result<(), CheckError> {
        let _ = self.page_call("Runtime.evaluate", json!({"expression": "1", "returnByValue": true}))?;
        Ok(())
    }
}

fn eval(cdp: &mut Cdp, expression: &str) -> Result<Value, CheckError> {
    let r = cdp.page_call("Runtime.evaluate", json!({
        "expression": expression,
        "returnByValue": true,
        "awaitPromise": true,
        "userGesture": true,
    }))?;
    if r.get("exceptionDetails").is_some() {
        return Err(CheckError::new("BROWSER_PROTOCOL", "读取豆包官方页面失败"));
    }
    Ok(r.pointer("/result/value").cloned().unwrap_or_else(|| json!({})))
}

// ---------------- 一次性浏览器进程 ----------------

/// 浏览器启动阶段也要能清理子进程与临时目录，因此单独抽一个 RAII 守卫。
struct BrowserGuard {
    child: Child,
    profile: PathBuf,
}

impl Drop for BrowserGuard {
    fn drop(&mut self) {
        // 只清理本次启动的子进程，绝不碰用户日常浏览器
        #[cfg(windows)]
        {
            let _ = Command::new("taskkill")
                .args(["/PID", &self.child.id().to_string(), "/T", "/F"])
                .output();
        }
        #[cfg(not(windows))]
        {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        let _ = fs::remove_dir_all(&self.profile);
    }
}

struct Browser {
    /// 仅用于 RAII 清理子进程与临时目录
    _guard: BrowserGuard,
    cdp: Cdp,
}

fn launch_browser() -> Result<Browser, CheckError> {
    let exe = crate::doubao_auth::find_browser()
        .ok_or_else(|| CheckError::new("BROWSER_NOT_FOUND", "未找到 Chrome / Edge / Chromium，无法执行官方页面签到"))?;
    let profile = crate::config::doubao_dir().join(format!("checkin-{}", now_ms()));
    fs::create_dir_all(&profile)
        .map_err(|e| CheckError::new("BROWSER_START_FAILED", format!("创建签到临时目录失败: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&profile, fs::Permissions::from_mode(0o700));
    }

    let mut cmd = Command::new(&exe);
    cmd.arg("--headless=new")
        .arg("--window-size=1280,900")
        .arg("--remote-debugging-address=127.0.0.1")
        .arg("--remote-debugging-port=0")
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-sync")
        .arg("--remote-allow-origins=*")
        .arg("about:blank")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        cmd.arg("--disable-dev-shm-usage");
        if std::env::var("USER").map(|u| u == "root").unwrap_or(false) {
            cmd.arg("--no-sandbox");
        }
    }
    let child = cmd.spawn()
        .map_err(|e| CheckError::new("BROWSER_START_FAILED", format!("启动签到浏览器失败: {e}")))?;
    let guard = BrowserGuard { child, profile };

    // 只读本次 profile 的 DevToolsActivePort，绝不扫描系统里的其它浏览器
    let port_file = guard.profile.join("DevToolsActivePort");
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut ws_url = String::new();
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(&port_file) {
            let mut lines = text.trim().lines();
            if let (Some(port), Some(path)) = (lines.next(), lines.next()) {
                if port.parse::<u16>().map(|p| p > 0).unwrap_or(false)
                    && path.starts_with("/devtools/browser/")
                {
                    ws_url = format!("ws://127.0.0.1:{port}{path}");
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    if ws_url.is_empty() {
        return Err(CheckError::new("BROWSER_START_FAILED", "签到浏览器调试端口未就绪"));
    }
    let cdp = Cdp::connect(&ws_url)?;
    Ok(Browser { _guard: guard, cdp })
}

// ---------------- 请求与状态跟踪 ----------------

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Activity,
    Claim,
}

#[derive(Clone)]
struct Tracked {
    kind: Kind,
    order: u64,
    http_status: u16,
    response_order: u64,
    parsed: bool,
    task: Option<DailyTask>,
    payload: Option<Value>,
}

struct State {
    seq: u64,
    requests: HashMap<String, Tracked>,
    claim_network_id: Option<String>,
    armed: bool,
    forwarded: bool,
}

impl Default for State {
    fn default() -> Self {
        Self { seq: 0, requests: HashMap::new(), claim_network_id: None, armed: false, forwarded: false }
    }
}

fn is_path(url: &str, path: &str) -> bool {
    url.strip_prefix(ORIGIN).map(|rest| rest.starts_with(path)).unwrap_or(false)
}

fn body_scene(params: &Value, key: &str) -> Option<String> {
    let raw = params.get("request")?.get("postData")?.as_str()?;
    let v: Value = serde_json::from_str(raw).ok()?;
    v.get(key)?.as_str().map(|s| s.to_string())
}

fn response_body(cdp: &mut Cdp, request_id: &str) -> Result<Value, CheckError> {
    let r = cdp.page_call("Network.getResponseBody", json!({"requestId": request_id}))?;
    let mut text = r.get("body").and_then(|x| x.as_str()).unwrap_or("").to_string();
    if text.is_empty() {
        return Err(CheckError::new("CHECKIN_UNCONFIRMED", "签到响应为空"));
    }
    if r.get("base64Encoded").and_then(|x| x.as_bool()).unwrap_or(false) {
        let bytes = base64::engine::general_purpose::STANDARD.decode(&text)
            .map_err(|_| CheckError::new("CHECKIN_UNCONFIRMED", "签到响应解码失败"))?;
        text = String::from_utf8(bytes)
            .map_err(|_| CheckError::new("CHECKIN_UNCONFIRMED", "签到响应编码异常"))?;
    }
    if text.len() > 2_000_000 {
        return Err(CheckError::new("CHECKIN_UNCONFIRMED", "签到响应过大"));
    }
    serde_json::from_str(&text)
        .map_err(|_| CheckError::new("CHECKIN_UNCONFIRMED", "签到响应不是有效 JSON"))
}

/// 消费窗口内所有 CDP 事件；领取请求只放行一笔，其余一律拦下。
fn process_events(cdp: &mut Cdp, state: &mut State) -> Result<(), CheckError> {
    let events = std::mem::take(&mut cdp.events);
    for ev in events {
        state.seq += 1;
        let seq = state.seq;
        let method = ev.get("method").and_then(|x| x.as_str()).unwrap_or("");
        if let Some(session) = ev.get("sessionId").and_then(|x| x.as_str()) {
            if cdp.page.as_deref() != Some(session) {
                continue;
            }
        }
        let params = ev.get("params").cloned().unwrap_or_else(|| json!({}));

        if method == "Fetch.requestPaused" {
            let request_id = params.get("requestId").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let url = params.get("request").and_then(|r| r.get("url")).and_then(|x| x.as_str()).unwrap_or("");
            let method_name = params.get("request").and_then(|r| r.get("method")).and_then(|x| x.as_str()).unwrap_or("");
            let valid = method_name == "POST" && is_path(url, CHECKIN_PATH)
                && body_scene(&params, "scene").as_deref() == Some(GROUP);
            if valid && state.armed && !state.forwarded {
                state.armed = false;
                state.forwarded = true;
                let network_id = params.get("networkId").and_then(|x| x.as_str()).unwrap_or("").to_string();
                if network_id.is_empty() {
                    state.forwarded = false;
                    let _ = cdp.page_call("Fetch.failRequest", json!({"requestId": request_id, "errorReason": "BlockedByClient"}));
                    return Err(CheckError::new("CHECKIN_UNCONFIRMED", "无法关联签到请求，已停止领取"));
                }
                state.claim_network_id = Some(network_id);
                let _ = cdp.page_call("Fetch.continueRequest", json!({"requestId": request_id}))?;
            } else {
                let _ = cdp.page_call("Fetch.failRequest", json!({"requestId": request_id, "errorReason": "BlockedByClient"}));
                if !state.forwarded {
                    return Err(CheckError::new("CHECKIN_UNCONFIRMED", "活动页发出了非预期的领取请求，已拦截"));
                }
            }
            continue;
        }

        if method == "Network.requestWillBeSent" {
            let request_id = params.get("requestId").and_then(|x| x.as_str()).unwrap_or("");
            if request_id.is_empty() { continue; }
            let url = params.get("request").and_then(|r| r.get("url")).and_then(|x| x.as_str()).unwrap_or("");
            if params.get("request").and_then(|r| r.get("method")).and_then(|x| x.as_str()) != Some("POST") {
                continue;
            }
            let kind = if is_path(url, CAMPAIGN_PATH) && body_scene(&params, "campaign_group_code").as_deref() == Some(GROUP) {
                Some(Kind::Activity)
            } else if is_path(url, CHECKIN_PATH) && body_scene(&params, "scene").as_deref() == Some(GROUP) {
                Some(Kind::Claim)
            } else {
                None
            };
            if let Some(kind) = kind {
                state.requests.insert(request_id.to_string(), Tracked {
                    kind, order: seq, http_status: 0, response_order: 0,
                    parsed: false, task: None, payload: None,
                });
            }
            continue;
        }

        let request_id = params.get("requestId").and_then(|x| x.as_str()).unwrap_or("");
        if request_id.is_empty() { continue; }
        let Some(entry) = state.requests.get_mut(request_id) else { continue };
        if method == "Network.responseReceived" {
            entry.http_status = params.get("response").and_then(|r| r.get("status")).and_then(|x| x.as_u64()).unwrap_or(0) as u16;
            entry.response_order = seq;
        } else if method == "Network.loadingFailed" {
            if entry.kind == Kind::Claim && Some(request_id) == state.claim_network_id.as_deref() {
                return Err(CheckError::new("CHECKIN_UNCONFIRMED", "签到请求未完成，请先核对官方页面，勿重复提交"));
            }
            state.requests.remove(request_id);
        } else if method == "Network.loadingFinished" {
            if entry.kind == Kind::Claim && Some(request_id) != state.claim_network_id.as_deref() {
                continue;
            }
            let payload = response_body(cdp, request_id)?;
            assert_business(&payload, if entry.kind == Kind::Claim { "签到提交" } else { "活动查询" })
                .map_err(CheckError::from)?;
            if entry.kind == Kind::Activity {
                entry.task = parse_daily_task(&payload).map_err(CheckError::from)?;
            }
            entry.payload = Some(payload);
            entry.parsed = true;
        }
    }
    Ok(())
}

fn latest<'a>(state: &'a State, kind: Kind, after: u64) -> Option<&'a Tracked> {
    state.requests.values()
        .filter(|r| r.kind == kind && r.parsed && r.order > after)
        .max_by_key(|r| r.order)
}

fn wait_activity(cdp: &mut Cdp, state: &mut State, after: u64, secs: u64) -> Result<Tracked, CheckError> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if Instant::now() >= deadline {
            return Err(CheckError::new("TIMEOUT", "等待豆包签到活动页超时，请稍后重试"));
        }
        process_events(cdp, state)?;
        if let Some(entry) = latest(state, Kind::Activity, after) {
            return Ok(entry.clone());
        }
        cdp.pump()?;
        thread::sleep(Duration::from_millis(100));
    }
}

fn wait_page(cdp: &mut Cdp) -> Result<(), CheckError> {
    let expr = r#"({ready:document.readyState!=='loading',activityPage:location.origin==='https://www.doubao.com'&&location.pathname==='/pc/agent-explore',wrongOrigin:location.href!=='about:blank'&&(location.origin!=='https://www.doubao.com'||location.pathname!=='/pc/agent-explore')})"#;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let v = eval(cdp, expr).unwrap_or_else(|_| json!({}));
        if v.get("ready").and_then(|x| x.as_bool()) == Some(true) {
            if v.get("activityPage").and_then(|x| x.as_bool()) == Some(true) {
                return Ok(());
            }
            if v.get("wrongOrigin").and_then(|x| x.as_bool()) == Some(true) {
                return Err(CheckError::new("CHECKIN_PAGE_CHANGED", "豆包活动页发生跳转，请在官方页面核对今日状态后再试"));
            }
        }
        if Instant::now() >= deadline {
            return Err(CheckError::new("BROWSER_NAVIGATION_FAILED", "豆包活动页未能打开，请检查网络后重试"));
        }
        thread::sleep(Duration::from_millis(150));
    }
}

fn navigate(cdp: &mut Cdp) -> Result<(), CheckError> {
    let r = cdp.page_call("Page.navigate", json!({"url": PAGE_URL}))?;
    if r.get("errorText").and_then(|x| x.as_str()).is_some() {
        return Err(CheckError::new("BROWSER_NAVIGATION_FAILED", "豆包活动页导航失败，请检查网络后重试"));
    }
    wait_page(cdp)
}

const IDENTITY_JS: &str = r#"(async()=>{const c=new AbortController(),t=setTimeout(()=>c.abort(),10000);try{const r=await fetch('https://www.doubao.com/passport/account/info/v2/',{credentials:'include',redirect:'error',signal:c.signal});const txt=await r.text();let p;try{p=JSON.parse(txt)}catch{return{httpStatus:r.status}};const d=p.data||{};return{httpStatus:r.status,code:p.code??p.error_code??0,accountCode:d.error_code??0,userId:d.user_id_str??d.user_id??d.uid??''}}catch(e){return{timedOut:c.signal.aborted}}finally{clearTimeout(t)}})()"#;

fn verify_identity(cdp: &mut Cdp, expected: Option<&str>) -> Result<(), CheckError> {
    let v = eval(cdp, IDENTITY_JS)?;
    if v.get("timedOut").and_then(|x| x.as_bool()) == Some(true) {
        return Err(CheckError::new("TIMEOUT", "豆包账号核验超时，请稍后重试"));
    }
    let http = v.get("httpStatus").and_then(|x| x.as_u64()).unwrap_or(200);
    if http == 401 || http == 403 {
        return Err(CheckError::new("SESSION_EXPIRED", "豆包未接受当前登录会话，请重新登录"));
    }
    let code = v.get("code").and_then(|x| x.as_i64()).unwrap_or(0);
    if ![0, 200].contains(&code) || v.get("accountCode").and_then(|x| x.as_i64()).unwrap_or(0) != 0 {
        return Err(CheckError::new("SESSION_EXPIRED", "豆包未接受当前登录会话，请重新登录"));
    }
    let uid = v.get("userId").and_then(|x| x.as_str()).unwrap_or("");
    if uid.is_empty() || uid.len() > 200 || uid.chars().any(|c| c.is_control()) {
        return Err(CheckError::new("IDENTITY_UNCONFIRMED", "无法确认签到账号的稳定身份，已停止签到"));
    }
    if let Some(expected) = expected.filter(|s| !s.is_empty()) {
        if expected != uid {
            return Err(CheckError::new("ACCOUNT_CHANGED", "签到浏览器中的账号与所选账号不一致，已停止签到"));
        }
    }
    Ok(())
}

fn ua_metadata(cdp: &mut Cdp) -> Value {
    let js = r#"(async()=>{const d=navigator.userAgentData;if(!d||typeof d.getHighEntropyValues!=='function')return null;try{const h=await d.getHighEntropyValues(['architecture','bitness','model','platformVersion','fullVersionList','wow64']);return{brands:d.brands,platform:d.platform,mobile:d.mobile,...h}}catch(e){return null}})()"#;
    let v = eval(cdp, js).unwrap_or_else(|_| json!({}));
    let mut out = json!({});
    for key in ["brands", "fullVersionList", "platform", "platformVersion", "architecture", "model", "mobile", "bitness", "wow64"] {
        if let Some(value) = v.get(key) {
            out[key] = value.clone();
        }
    }
    // 元数据缺失时用桌面 Chrome 的保守值兜底；绝不只覆盖 UA 字符串而丢掉 Client Hints
    if out.get("brands").is_none() {
        out["brands"] = json!([{"brand": "Chromium", "version": "147"}, {"brand": "Not.A/Brand", "version": "8"}]);
    }
    if out.get("fullVersionList").is_none() {
        out["fullVersionList"] = json!([{"brand": "Chromium", "version": "147.0.7727.149"}]);
    }
    if out.get("platform").is_none() { out["platform"] = json!("Windows"); }
    if out.get("platformVersion").is_none() { out["platformVersion"] = json!("10.0.0"); }
    if out.get("architecture").is_none() { out["architecture"] = json!("x86"); }
    if out.get("model").is_none() { out["model"] = json!(""); }
    if out.get("mobile").is_none() { out["mobile"] = json!(false); }
    if out.get("bitness").is_none() { out["bitness"] = json!("64"); }
    if out.get("wow64").is_none() { out["wow64"] = json!(false); }
    out
}

fn desktop_ua(browser_ua: &str) -> String {
    // 去掉浏览器自带的 Samantha 版本标记，统一换成兼容值；
    // HeadlessChrome 不能被上游识别为桌面版，替换成普通 Chrome。
    let base = browser_ua
        .split_whitespace()
        .filter(|token| !token.starts_with("Samantha"))
        .collect::<Vec<_>>()
        .join(" ")
        .replace("HeadlessChrome/", "Chrome/")
        .trim()
        .to_string();
    if base.is_empty() { COMPAT_MARKER.to_string() } else { format!("{base} {COMPAT_MARKER}") }
}

fn button_probe(point: bool) -> String {
    let tail = if point {
        "b[0].scrollIntoView({block:'center',inline:'center',behavior:'instant'});const r=b[0].getBoundingClientRect(),x=r.x+r.width/2,y=r.y+r.height/2;if(x<0||y<0||x>=innerWidth||y>=innerHeight||!b[0].contains(document.elementFromPoint(x,y)))return {blocked:true};return {count:1,x:x,y:y}"
    } else {
        "return {count:1}"
    };
    format!(r#"(()=>{{if(location.origin!=='https://www.doubao.com'||location.pathname!=='/pc/agent-explore')return {{wrongOrigin:true}};const b=[...document.querySelectorAll('button,[role="button"]')].filter(e=>e.textContent?.replace(/\s/g,'')==='立即签到'&&!e.disabled&&e.getAttribute('aria-disabled')!=='true'&&e.getClientRects().length&&getComputedStyle(e).visibility!=='hidden'&&getComputedStyle(e).display!=='none');if(b.length!==1)return {{count:b.length}};{tail}}})()"#)
}

fn click_signin(cdp: &mut Cdp) -> Result<(f64, f64), CheckError> {
    for _ in 0..150 {
        let v = eval(cdp, &button_probe(false))?;
        if v.get("wrongOrigin").and_then(|x| x.as_bool()) == Some(true) {
            return Err(CheckError::new("CHECKIN_PAGE_CHANGED", "活动页跳转，请核对官方页面后再试"));
        }
        let count = v.get("count").and_then(|x| x.as_u64()).unwrap_or(0);
        if count > 1 {
            return Err(CheckError::new("CHECKIN_BUTTON_UNCONFIRMED", format!("检测到 {count} 个「立即签到」按钮，无法唯一确认")));
        }
        if count != 1 {
            thread::sleep(Duration::from_millis(200));
            continue;
        }
        let p = eval(cdp, &button_probe(true))?;
        if p.get("wrongOrigin").and_then(|x| x.as_bool()) == Some(true) {
            return Err(CheckError::new("CHECKIN_PAGE_CHANGED", "活动页跳转，请核对官方页面后再试"));
        }
        let x = p.get("x").and_then(|x| x.as_f64()).unwrap_or(-1.0);
        let y = p.get("y").and_then(|x| x.as_f64()).unwrap_or(-1.0);
        if p.get("blocked").and_then(|x| x.as_bool()) == Some(true)
            || p.get("count").and_then(|x| x.as_u64()) != Some(1)
            || x < 0.0 || y < 0.0
        {
            return Err(CheckError::new("CHECKIN_BUTTON_UNCONFIRMED", "无法确认签到按钮的可点击位置"));
        }
        return Ok((x, y));
    }
    Err(CheckError::new("CHECKIN_BUTTON_UNCONFIRMED", "活动页未出现可点击的「立即签到」按钮"))
}

/// 执行一次签到（read_only=true 时只读状态，绝不点按钮）。
pub fn browser_checkin(session: &Session, expected_user_id: Option<&str>, read_only: bool) -> Result<CheckinOutcome, CheckError> {
    if !session.has_session() {
        return Err(CheckError::new("SESSION_EXPIRED", "缺少 sessionid，请重新登录"));
    }
    let deadline = Instant::now() + TOTAL_TIMEOUT;
    let mut browser = launch_browser()?;
    let cdp = &mut browser.cdp;

    let targets = cdp.call("Target.getTargets", json!({}), None)?;
    let target = targets.get("targetInfos").and_then(|x| x.as_array())
        .and_then(|arr| arr.iter().find(|t| {
            t.get("type").and_then(|x| x.as_str()) == Some("page")
                && t.get("url").and_then(|x| x.as_str()) == Some("about:blank")
        }))
        .and_then(|t| t.get("targetId").and_then(|x| x.as_str()).map(str::to_string))
        .ok_or_else(|| CheckError::new("BROWSER_START_FAILED", "无法定位本次签到页面"))?;
    let attached = cdp.call("Target.attachToTarget", json!({"targetId": target, "flatten": true}), None)?;
    cdp.page = attached.get("sessionId").and_then(|x| x.as_str()).map(str::to_string);
    if cdp.page.is_none() {
        return Err(CheckError::new("BROWSER_PROTOCOL", "无法连接本次签到页面"));
    }

    cdp.page_call("Page.enable", json!({}))?;
    cdp.page_call("Runtime.enable", json!({}))?;
    cdp.page_call("Network.enable", json!({
        "maxTotalBufferSize": 10_000_000,
        "maxResourceBufferSize": 2_000_000,
        "enableDurableMessages": true,
    }))?;
    cdp.page_call("Fetch.enable", json!({
        "patterns": [{"urlPattern": format!("{ORIGIN}{CHECKIN_PATH}*"), "requestStage": "Request"}]
    }))?;

    let version = cdp.call("Browser.getVersion", json!({}), None)?;
    let browser_ua = version.get("userAgent").and_then(|x| x.as_str()).unwrap_or("");
    if browser_ua.is_empty() || browser_ua.contains('\n') || browser_ua.contains('\r') {
        return Err(CheckError::new("BROWSER_PROTOCOL", "无法读取签到浏览器身份"));
    }

    // 子域 Cookie（domain=.doubao.com），host-only Cookie 会让活动页反复跳转到聊天页
    let cookies: Vec<Value> = session.pairs.iter().map(|(name, value)| {
        let http_only = !name.to_ascii_lowercase().contains("csrf")
            && !name.to_ascii_lowercase().contains("xsrf")
            && (name.starts_with("session") || name.starts_with("sid") || name.starts_with("uid") || name.starts_with("passport"));
        json!({
            "name": name, "value": value, "domain": ".doubao.com", "path": "/",
            "secure": true, "httpOnly": http_only, "sameSite": "Lax"
        })
    }).collect();
    cdp.page_call("Network.setCookies", json!({"cookies": cookies}))?;

    navigate(cdp)?;
    let metadata = ua_metadata(cdp);
    cdp.page_call("Emulation.setUserAgentOverride", json!({
        "userAgent": desktop_ua(browser_ua),
        "acceptLanguage": "zh-CN,zh;q=0.9",
        "userAgentMetadata": metadata,
    }))?;

    let mut state = State::default();
    // 丢掉兼容 UA 生效前的活动响应与事件，以重载后的官方结果为准
    cdp.events.clear();
    navigate(cdp)?;
    verify_identity(cdp, expected_user_id)?;
    let initial = wait_activity(cdp, &mut state, 0, 30)?;
    let task = initial.task.clone();
    if task.is_none() {
        return Ok(CheckinOutcome {
            status: "unavailable".into(),
            message: "豆包当前未向该账号提供每日签到活动".into(),
            ..Default::default()
        });
    }
    let task = task.unwrap();
    if task.reward_failed {
        return Err(CheckError::new("CHECKIN_REWARD_FAILED", "豆包已记录签到，但奖励发放失败，请在官方页面查看"));
    }
    if task.checked_in_today {
        return Ok(CheckinOutcome {
            status: "already".into(),
            reward: task.reward,
            message: "今日已签到".into(),
            ..Default::default()
        });
    }
    if read_only {
        return Ok(CheckinOutcome {
            status: "pending".into(),
            reward: task.reward,
            message: "今日尚未签到".into(),
            ..Default::default()
        });
    }

    // 点击前再次核验身份，确保页面没被换号
    verify_identity(cdp, expected_user_id)?;
    let (x, y) = click_signin(cdp)?;
    state.armed = true;
    cdp.page_call("Input.dispatchMouseEvent", json!({"type": "mouseMoved", "x": x, "y": y}))?;
    cdp.page_call("Input.dispatchMouseEvent", json!({"type": "mousePressed", "x": x, "y": y, "button": "left", "buttons": 1, "clickCount": 1}))?;
    cdp.page_call("Input.dispatchMouseEvent", json!({"type": "mouseReleased", "x": x, "y": y, "button": "left", "buttons": 0, "clickCount": 1}))?;

    // 领取请求可能在鼠标事件返回后才到达；保持一次放行额度直到流程结束
    let claim = loop {
        if Instant::now() >= deadline {
            // 按钮已点击，结果不明：必须标记待核对，禁止自动重试
            return Err(CheckError::new("CHECKIN_UNCONFIRMED", "等待签到结果超时，请先在官方页面核对后再决定是否重试"));
        }
        process_events(cdp, &mut state)?;
        if let Some(id) = state.claim_network_id.clone() {
            if let Some(entry) = state.requests.get(&id) {
                if entry.parsed {
                    break entry.clone();
                }
            }
        }
        cdp.pump()?;
        thread::sleep(Duration::from_millis(100));
    };
    let payload = claim.payload.clone().unwrap_or_else(|| json!({}));
    let parsed = parse_claim_result(&payload)
        .map_err(|e| CheckError::new("CHECKIN_UNCONFIRMED", format!("{e}；请先核对官方页面，勿重复提交")))?;
    if !parsed.success {
        return Err(CheckError::new("CHECKIN_UNCONFIRMED", "上游未明确确认签到完成，请先核对官方页面，勿重复提交"));
    }
    if claim.http_status != 200 && claim.http_status != 0 {
        return Err(CheckError::new("CHECKIN_UNCONFIRMED", format!("签到请求 HTTP {}，请先核对官方页面", claim.http_status)));
    }

    // 提交后回查活动：必须确认今日已签且奖励未失败
    let verified = wait_activity(cdp, &mut state, claim.response_order, 30)?;
    let confirmed = verified.task.clone().ok_or_else(|| CheckError::new("CHECKIN_UNCONFIRMED", "签到后未能确认活动状态"))?;
    if !confirmed.checked_in_today || confirmed.reward_failed {
        return Err(CheckError::new("CHECKIN_UNCONFIRMED", "签到后活动页仍未确认今日完成，请先核对官方页面"));
    }
    verify_identity(cdp, expected_user_id)?;
    Ok(CheckinOutcome {
        status: if parsed.idempotent { "already".into() } else { "success".into() },
        reward: if parsed.reward > 0.0 { parsed.reward } else { confirmed.reward },
        message: if parsed.idempotent { "今日已签到".into() } else { "签到成功".into() },
        ..Default::default()
    })
}

/// 签到异常统一转成可落盘的结论。
pub fn outcome_from_error(e: &CheckError) -> CheckinOutcome {
    let unconfirmed = e.code == "CHECKIN_UNCONFIRMED";
    CheckinOutcome {
        status: "error".into(),
        reward: 0.0,
        code: e.code.clone(),
        message: e.message.clone(),
        needs_review: unconfirmed,
    }
}

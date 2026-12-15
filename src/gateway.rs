//! HTTP 网关：统一 API（OpenAI Chat / Anthropic Messages / Responses）+ 管理接口。
//! 并发模型：每个连接独立线程，账号池用短锁（请求头快照后释放），网络请求不持锁。
use crate::accounts::AccountPool;
use crate::config::{self, Settings};
use crate::protocols::{self, Protocol};
use crate::store::{self, RateLimiter, UsageEvent};
use crate::upstream;
#[cfg(target_os = "windows")]
#[link(name = "shell32")]
extern "system" {
    /// ShellExecuteW 比 cmd /C start 可靠：不经过 cmd 解析，URL 里的 & ? = 都不会被当成命令分隔符。
    fn ShellExecuteW(
        hwnd: *mut std::ffi::c_void,
        operation: *const u16,
        file: *const u16,
        parameters: *const u16,
        directory: *const u16,
        show_cmd: i32,
    ) -> *mut std::ffi::c_void;
}
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub struct GatewayState {
    pub settings: Mutex<Settings>,
    pub pool: Mutex<AccountPool>,
    /// 豆包通道账号池。与 WorkBuddy 的 pool 完全独立，互不加锁影响。
    pub doubao: Mutex<crate::doubao::DoubaoPool>,
    pub running: Mutex<bool>,
    pub limiter: Arc<RateLimiter>,
    pub refresh_seq: Mutex<u64>,
    /// 无锁轮询游标：并发请求从这里取递增序号，对候选账号数取模，
    /// 让不同请求分散到不同账号，避免全部撞在积分最高的那一个上。
    pub rr_cursor: std::sync::atomic::AtomicUsize,
}

/// 按模型名决定这次请求使用哪个通道，并在短锁内取出账号快照。
///
/// 关键：这里拿到 Vec<Account> 快照后锁就释放了，后续网络 IO 全程不持锁，
/// 多个请求得以真正并行；状态变更在 route_chat 结束时用短锁回写。
/// 一旦锁定通道，换号也只在该通道内进行，绝不跨池重试。
enum PoolSnapshot {
    WorkBuddy(Vec<crate::accounts::Account>),
    Doubao(Vec<crate::doubao::DoubaoAccount>),
}

fn acquire_snapshot(state: &Arc<GatewayState>, model: &str) -> PoolSnapshot {
    use std::sync::atomic::Ordering;
    // 全局递增序号：各请求取到不同的值，用于分散到不同账号
    let seq = state.rr_cursor.fetch_add(1, Ordering::Relaxed);
    // 按 Provider 前缀分流；今天只有两个池，未来 qwen/ huawei/ 在这里继续扩展
    if crate::providers::provider_of(model) == crate::providers::DOUBAO {
        let mut candidates = state.doubao.lock().unwrap().ranked();
        rotate_candidates(&mut candidates, seq);
        PoolSnapshot::Doubao(candidates)
    } else {
        // pick_candidates 内部只读，锁在 clone 出快照后立即释放
        let mut candidates = {
            let pool = state.pool.lock().unwrap();
            crate::upstream::pick_candidates(&pool)
        };
        rotate_candidates(&mut candidates, seq);
        PoolSnapshot::WorkBuddy(candidates)
    }
}

/// 按序号旋转候选列表起点：并发请求轮流以不同账号为首选，实现"各用各个"。
/// 不改变相对优先级顺序，只是换起点；只有一个账号时等价于不旋转。
fn rotate_candidates<T>(list: &mut Vec<T>, seq: usize) {
    let n = list.len();
    if n <= 1 { return; }
    let start = seq % n;
    list.rotate_left(start);
}

/// 统一的两通道对话入口。返回的 body 一律是标准 OpenAI SSE，
/// 所以上层三种协议的转换逻辑不需要知道请求最终走了哪条通道。
fn route_chat(
    state: &Arc<GatewayState>,
    snapshot: PoolSnapshot,
    body_json: &str,
    settings: &Settings,
    stream_out: Option<&mut crate::upstream::ChunkSink<'_>>,
) -> Result<crate::upstream::ChatResult, String> {
    match snapshot {
        PoolSnapshot::WorkBuddy(candidates) => {
            let result = crate::upstream::chat_with_failover_snapshot(
                candidates, body_json, settings, stream_out,
                &mut |ev| {
                    // 短锁回写：仅更新内存状态 + 落盘，不覆盖网络 IO
                    let mut pool = state.pool.lock().unwrap();
                    match ev {
                        crate::upstream::AccountReport::Success(id) => pool.record_success(&id),
                        crate::upstream::AccountReport::Failure(id, kind, reset) => pool.record_failure(&id, kind, reset),
                    }
                },
            );
            result
        }
        PoolSnapshot::Doubao(candidates) => {
            if !settings.doubao.enabled {
                return Err("豆包通道已在设置中关闭".into());
            }
            crate::doubao_chat::chat_with_failover_snapshot(
                candidates, body_json, settings, stream_out,
                &mut |ev| {
                    let mut pool = state.doubao.lock().unwrap();
                    match ev {
                        crate::doubao_chat::DoubaoReport::Success(id) => pool.record_success(&id),
                        crate::doubao_chat::DoubaoReport::Failure(id, msg, ms) => pool.record_failure(&id, &msg, ms),
                        crate::doubao_chat::DoubaoReport::SessionDead(id, reason) => pool.mark_session_dead(&id, &reason),
                    }
                },
            ).map(|r| {
                crate::upstream::ChatResult {
                    body: r.body,
                    events: r.events,
                    account: r.account,
                    first_byte_ms: r.first_byte_ms,
                    status: 200,
                    success: true,
                }
            })
        }
    }
}

struct Request { method: String, path: String, headers: String, body: String }

fn read_request(stream: &mut TcpStream) -> Option<Request> {
    stream.set_read_timeout(Some(Duration::from_secs(60))).ok()?;
    let mut buf = Vec::new();
    let mut temp = [0u8; 8192];
    let header_end;
    loop {
        let n = stream.read(&mut temp).ok()?;
        if n == 0 { return None; }
        buf.extend_from_slice(&temp[..n]);
        if let Some(pos) = find_bytes(&buf, b"\r\n\r\n") { header_end = pos + 4; break; }
        if buf.len() > 64 * 1024 * 1024 { return None; }
    }
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.lines();
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut content_len = 0usize;
    for line in lines {
        if line.to_lowercase().starts_with("content-length:") {
            content_len = line[15..].trim().parse().unwrap_or(0);
        }
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_len && content_len <= 64 * 1024 * 1024 {
        let n = stream.read(&mut temp).ok()?;
        if n == 0 { break; }
        body.extend_from_slice(&temp[..n]);
    }
    Some(Request { method, path, headers: head, body: String::from_utf8_lossy(&body).to_string() })
}

fn find_bytes(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn response_line(status: u16) -> &'static str {
    match status {
        200 => "OK", 400 => "Bad Request", 401 => "Unauthorized", 403 => "Forbidden",
        404 => "Not Found", 413 => "Payload Too Large", 429 => "Too Many Requests",
        500 => "Internal Server Error", 503 => "Service Unavailable", _ => "OK",
    }
}

fn write_response(stream: &mut TcpStream, status: u16, content_type: &str, body: &str, extra: &str) {
    // 防御：无论调用方传的 extra 是否带结尾换行，都保证 header/body 之间有且仅有一个空行 (\r\n\r\n)。
    // 之前 extra="Cache-Control:...\r\nX-Accel-Buffering: no" 不带结尾 \r\n，导致拼出的 header
    // 以单个 \r\n 结束，缺少空行分隔符。严格 HTTP 客户端（如 WorkBuddy/Tauri 内嵌内核）会报
    // "Missing expected CR after header value" 并回 502。
    let extra = extra.trim_end_matches("\r\n").trim_end_matches("\n").trim_end_matches("\r");
    let extra_line = if extra.is_empty() { String::new() } else { format!("{}\r\n", extra) };
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: *\r\nAccess-Control-Allow-Methods: GET,POST,DELETE,OPTIONS\r\nConnection: close\r\n{}\r\n",
        status, response_line(status), content_type, body.as_bytes().len(), extra_line
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

fn write_json(stream: &mut TcpStream, status: u16, v: &serde_json::Value) {
    write_response(stream, status, "application/json", &v.to_string(), "");
}

fn json_err(msg: &str) -> serde_json::Value {
    serde_json::json!({"error":{"message":msg,"type":"server_error","code":"server_error"}})
}

/// 用系统默认浏览器打开 URL（Tauri WebView 里的 window.open 会被拦截，必须走系统浏览器）。
/// 供无 GUI 服务进程调用：用系统默认浏览器打开管理页。
pub fn open_browser(url: &str) -> Result<(), String> { open_url_in_browser(url) }

fn open_url_in_browser(url: &str) -> Result<(), String> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("仅允许打开 http/https 链接".into());
    }
    #[cfg(target_os = "windows")]
    {
        // 直接调用 ShellExecuteW("open", url)：这是 Windows 打开默认浏览器的系统 API。
        // 不再经过 cmd.exe：cmd 对引号和 & 的解析容易出错，且任务栏/权限环境下可能静默失败。
        use std::os::windows::ffi::OsStrExt;
        let to_wide = |s: &str| -> Vec<u16> {
            std::ffi::OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
        };
        let op = to_wide("open");
        let file = to_wide(url);
        let r = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                op.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1, // SW_SHOWNORMAL
            )
        };
        // ShellExecuteW 返回值 > 32 表示成功，否则是 Windows 错误码。
        let code = r as usize;
        crate::logging::info("open-url", &format!("ShellExecuteW url={} result={}", url, code));
        if code > 32 { Ok(()) } else { Err(format!("打开浏览器失败: Windows 错误码 {}", code)) }
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(url).spawn().map(|_| ()).map_err(|e| format!("打开浏览器失败: {}", e))
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open").arg(url).spawn().map(|_| ()).map_err(|e| format!("打开浏览器失败: {}", e))
    }
}

fn auth_err(msg: &str) -> serde_json::Value {
    serde_json::json!({"error":{"message":msg,"type":"authentication_error","code":"invalid_api_key"}})
}

/// 估算请求 token（粗估：字符数/4 + 图片部分加权）。
fn estimate_tokens(body: &str) -> u64 {
    let base = (body.len() / 4) as u64;
    let imgs = body.matches("\"image_url\"").count() as u64 * 512;
    base + imgs
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListenerKind { Api, Admin }

fn handle_client(mut stream: TcpStream, state: &Arc<GatewayState>, kind: ListenerKind) {
    // 一次性取 settings 快照：避免"持有 pool 锁时再取 settings 锁"与
    // admin 里"持有 settings 锁时取 pool 锁"形成反向锁顺序导致死锁。
    let settings = state.settings.lock().unwrap().clone();
    let Some(req) = read_request(&mut stream) else { return; };
    let path = req.path.split('?').next().unwrap_or(&req.path).to_string();
    let query = req.path.split_once('?').map(|(_, q)| q).unwrap_or("");

    if req.method == "OPTIONS" {
        return write_response(&mut stream, 200, "text/plain", "", "");
    }

    // 两个端口都可以做健康检查，便于启动脚本探测真实端口。
    if path == "/health" {
        let accounts = state.pool.lock().unwrap().view();
        let usable = accounts.iter().filter(|a| a.usable).count();
        return write_json(&mut stream, 200, &serde_json::json!({
            "ok": true, "service": "whale", "accounts": accounts.len(), "usable": usable,
            "version": env!("CARGO_PKG_VERSION"),
            "apiPort": settings.server.port, "adminPort": settings.server.admin_port,
            "listener": if kind == ListenerKind::Api { "api" } else { "admin" },
        }));
    }

    // 管理页只存在于管理端口；API 端口绝不暴露管理入口。
    if kind == ListenerKind::Api {
        if path == "/" || path == "/logo" || path.starts_with("/admin/") {
            return write_json(&mut stream, 404, &json_err("管理页请访问独立管理端口"));
        }
    } else {
        if path.starts_with("/v1/") {
            return write_json(&mut stream, 404, &json_err("API 请访问独立 API 端口"));
        }
    }

    // 以下管理页面仅在管理端口可达。
    if kind == ListenerKind::Admin && path == "/" {
        const HTML: &str = include_str!("webui.html");
        let token = std::env::var("WHALE_ADMIN_TOKEN").unwrap_or_default();
        let body = if token.is_empty() {
            HTML.to_string()
        } else {
            let injected = format!(
                "<script>window.__WHALE_ADMIN_TOKEN__={};</script>",
                serde_json::to_string(&token).unwrap_or_default()
            );
            HTML.replacen("</head>", &format!("{}</head>", injected), 1)
        };
        return write_response(&mut stream, 200, "text/html; charset=utf-8", &body, "");
    }
    if path == "/logo" {
        let raw = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, crate::logo_data::LOGO_PNG_BASE64)
            .unwrap_or_default();
        let head = format!("HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", raw.len());
        let mut out = head.into_bytes(); out.extend_from_slice(&raw);
        let _ = stream.write_all(&out); let _ = stream.flush(); return;
    }

    // 管理接口（本机）
    if path.starts_with("/admin/") { return admin::handle(&mut stream, &req, &path, query, state); }

    // 对外 API：密钥鉴权
    let presented = match store::extract_key(&req.headers) {
        Some(k) => k,
        None => return write_json(&mut stream, 401, &auth_err("missing api key")),
    };
    let key = match store::check_key(&presented) {
        Some(k) => k,
        None => return write_json(&mut stream, 401, &auth_err("invalid api key")),
    };
    // 单 key RPM 配额
    if key.rpm_limit > 0 && key.requests >= key.rpm_limit && key.last_used_at + 60_000 > store::now_ms() {
        return write_json(&mut stream, 429, &json_err("api key rate limit exceeded"));
    }
    // 单 key token 配额
    if key.token_quota > 0 && key.tokens_used >= key.token_quota {
        return write_json(&mut stream, 429, &json_err("api key token quota exceeded"));
    }

    let proto = if path == "/v1/chat/completions" { Protocol::Chat }
        else if path == "/v1/messages" { Protocol::Anthropic }
        else if path == "/v1/responses" { Protocol::Responses }
        else { Protocol::Chat };

    let is_api = matches!(path.as_str(), "/v1/chat/completions" | "/v1/messages" | "/v1/responses" | "/v1/models")
        || path.starts_with("/v1/images") || path.starts_with("/v1/videos") || path == "/v1/search";

    // 全局令牌桶限流
    let est = estimate_tokens(&req.body);
    if is_api {
        match state.limiter.acquire(est) {
            Ok(()) => {}
            Err(reason) => {
                let msg = match reason { "rpm" => "global rpm limit", "tpm" => "global tpm limit", _ => "concurrency limit" };
                return write_json(&mut stream, 429, &json_err(msg));
            }
        }
    }

    // /v1/models
    if path == "/v1/models" && req.method == "GET" {
        state.limiter.release(est, 0);
        // model_ids 已返回带 Provider 前缀的完整名称，这里原样输出；
        // 旧代码无脑套 workbuddy/，会把 doubao/3 变成 workbuddy/doubao/3。
        let data: Vec<serde_json::Value> = model_ids(state).into_iter().map(|id| {
            let owned_by = crate::providers::owned_by(&id);
            serde_json::json!({
                "id": id,
                "object": "model",
                "created": 0,
                "owned_by": owned_by,
            })
        }).collect();
        return write_json(&mut stream, 200, &serde_json::json!({"object":"list","data":data}));
    }

    // 生图/生视频/搜索
    if path.starts_with("/v1/images") && req.method == "POST" {
        let enabled = settings.features.image_gen;
        if !enabled { state.limiter.release(est, 0); return write_json(&mut stream, 403, &json_err("image generation disabled")); }
        let account = { state.pool.lock().unwrap().ranked().into_iter().next() };
        let r = match account {
            Some(a) => upstream::image_generate_snapshot(a, &req.body, &settings),
            None => Err("没有可用账号".to_string()),
        };
        state.limiter.release(est, 0);
        return match r { Ok(b) => write_response(&mut stream, 200, "application/json", &b, ""), Err(e) => write_json(&mut stream, 502, &json_err(&e)) };
    }
    if path.starts_with("/v1/videos") && req.method == "POST" {
        let enabled = settings.features.video_gen;
        if !enabled { state.limiter.release(est, 0); return write_json(&mut stream, 403, &json_err("video generation disabled")); }
        let submit = path.ends_with("/tasks");
        let account = { state.pool.lock().unwrap().ranked().into_iter().next() };
        let r = match account {
            Some(a) if submit => {
                let tid = serde_json::from_str::<serde_json::Value>(&req.body).ok()
                    .and_then(|v| v.get("task_id").and_then(|t| t.as_str()).map(|s| s.to_string()))
                    .ok_or_else(|| "missing task_id".to_string());
                match tid { Ok(id) => upstream::video_poll_snapshot(a, &id, &settings), Err(e) => Err(e) }
            }
            Some(a) => upstream::video_submit_snapshot(a, &req.body, &settings),
            None => Err("没有可用账号".to_string()),
        };
        state.limiter.release(est, 0);
        return match r { Ok(b) => write_response(&mut stream, 200, "application/json", &b, ""), Err(e) => write_json(&mut stream, 502, &json_err(&e)) };
    }

    let is_chat = matches!(path.as_str(), "/v1/chat/completions" | "/v1/messages" | "/v1/responses") && req.method == "POST";
    if !is_chat {
        state.limiter.release(est, 0);
        return write_json(&mut stream, 404, &json_err("not found"));
    }

    let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&req.body) else {
        state.limiter.release(est, 0);
        return write_json(&mut stream, 400, &json_err("invalid json"));
    };
    // 出站响应格式需与客户端实际发送的格式一致，但只在"明确错配"时才覆盖路径：
    // 唯一确认的错配是 WorkBuddy 把 Responses 格式 body 打到 /v1/chat/completions
    // （有 input 无 messages）。此时入站转成 Chat 发给上游，出站必须转回 Responses，
    // 否则客户端读 chat.completion.chunk 事件 → "没响应"。
    // 其余情况一律信任路径协议——尤其不能让简单 Anthropic 请求被误判为 Chat，
    // 否则 Trae/Qoder 的 /v1/messages 会收到 Chat 事件而读不到内容。
    let shape = protocols::detect_shape(&v);
    let proto = if shape == Protocol::Responses && proto != Protocol::Responses {
        crate::logging::info("protocol", &format!("protocol auto-detected: path={:?} body={:?}", proto, shape));
        Protocol::Responses
    } else {
        proto
    };
    // 是否非流式
    let want_stream = v.get("stream").and_then(|s| s.as_bool()).unwrap_or(false);
    let v = protocols::normalize(v, proto);
    let model = v.get("model").and_then(|m| m.as_str()).unwrap_or("").to_string();
    let body_json = v.to_string();

    // 流式：先写 SSE 头，用闭包逐块转换（Responses 增量流式；Anthropic 全量转换故缓冲）
    // 按模型名选择通道并取账号快照；豆包请求不会触碰 WorkBuddy 的账号池
    if want_stream {
        // Anthropic/Responses 的转换需要看完整帧边界，用缓冲；Chat 直接真流式转发
        if proto == Protocol::Chat {
            upstream::write_sse_headers(&mut stream);
            let mut sink = |chunk: &[u8]| { let _ = stream.write_all(chunk); let _ = stream.flush(); };
            let snapshot = acquire_snapshot(state, &model);
            let result = route_chat(state, snapshot, &body_json, &settings, Some(&mut sink));
            drop(sink); // 释放对 stream 的可变借用，错误帧才能再次写 stream
            let (tokens, ev) = match &result {
                Ok(r) => (estimate_tokens(&r.body), UsageEvent {
                    at: store::now_ms(), path: path.clone(), model: model.clone(), key_id: key.id.clone(),
                    key_name: key.name.clone(), account: r.account.clone(), events: r.events.clone(),
                    tokens_in: est, tokens_out: (r.body.len() / 4) as u64, success: true,
                    first_byte_ms: r.first_byte_ms, status: 200,
                }),
                Err(e) => (0, UsageEvent {
                    at: store::now_ms(), path: path.clone(), model: model.clone(), key_id: key.id.clone(),
                    key_name: key.name.clone(), account: String::new(), events: vec![e.clone()],
                    tokens_in: est, tokens_out: 0, success: false, first_byte_ms: 0, status: 500,
                }),
            };
            if result.is_err() {
                // 头已发出，只能在流内写错误帧
                let e = result.err().unwrap();
                let _ = stream.write_all(format!("data: {}\n\ndata: [DONE]\n\n", json_err(&e)).as_bytes());
            }
            store::append_usage(&ev); store::bump_key_usage(&key.id, tokens);
            state.limiter.release(est, tokens);
            return;
        }
        // Responses：增量流式转换（边收边发，首字即达；completed 末尾补全 output）
        if proto == Protocol::Responses {
            use std::sync::Mutex;
            let converter = std::sync::Arc::new(Mutex::new(protocols::ResponsesStreamer::new(&model)));
            upstream::write_sse_headers(&mut stream);
            let sink_conv = converter.clone();
            let mut sink = |chunk: &[u8]| {
                let out = sink_conv.lock().unwrap().push(chunk);
                if !out.is_empty() { let _ = stream.write_all(&out); let _ = stream.flush(); }
            };
            let snapshot = acquire_snapshot(state, &model);
            let result = route_chat(state, snapshot, &body_json, &settings, Some(&mut sink));
            drop(sink);
            // 流结束：补发残留帧与 completed
            let tail = converter.lock().unwrap().finish();
            if !tail.is_empty() { let _ = stream.write_all(&tail); let _ = stream.flush(); }
            let (tokens, ev) = match &result {
                Ok(r) => (estimate_tokens(&r.body), UsageEvent {
                    at: store::now_ms(), path: path.clone(), model: model.clone(), key_id: key.id.clone(),
                    key_name: key.name.clone(), account: r.account.clone(), events: r.events.clone(),
                    tokens_in: est, tokens_out: (r.body.len()/4) as u64, success: true,
                    first_byte_ms: r.first_byte_ms, status: 200,
                }),
                Err(e) => (0, UsageEvent {
                    at: store::now_ms(), path: path.clone(), model: model.clone(), key_id: key.id.clone(),
                    key_name: key.name.clone(), account: String::new(), events: vec![e.clone()],
                    tokens_in: est, tokens_out: 0, success: false, first_byte_ms: 0, status: 500,
                }),
            };
            if result.is_err() {
                let e = result.err().unwrap();
                let _ = stream.write_all(format!("data: {}\n\ndata: [DONE]\n\n", json_err(&e)).as_bytes());
            }
            store::append_usage(&ev); store::bump_key_usage(&key.id, tokens);
            state.limiter.release(est, tokens);
            return;
        }
        // Anthropic：仍需缓冲后整体转换
        let snapshot = acquire_snapshot(state, &model);
        let result = route_chat(state, snapshot, &body_json, &settings, None);
        match result {
            Ok(r) => {
                let out = if proto == Protocol::Anthropic { protocols::openai_to_anthropic_sse(&r.body) }
                    else { protocols::openai_to_responses_sse(&r.body, &model) };
                store::append_usage(&UsageEvent {
                    at: store::now_ms(), path: path.clone(), model: model.clone(), key_id: key.id.clone(),
                    key_name: key.name.clone(), account: r.account.clone(), events: r.events.clone(),
                    tokens_in: est, tokens_out: (r.body.len()/4) as u64, success: true,
                    first_byte_ms: r.first_byte_ms, status: 200,
                });
                store::bump_key_usage(&key.id, r.body.len() as u64 / 4);
                state.limiter.release(est, r.body.len() as u64 / 4);
                write_response(&mut stream, 200, "text/event-stream; charset=utf-8", &out, "Cache-Control: no-cache\r\nX-Accel-Buffering: no\r\n");
            }
            Err(e) => {
                crate::logging::error("chat", &format!("upstream failed (buffered stream) for model {}: {}", model, e));
                store::append_usage(&UsageEvent {
                    at: store::now_ms(), path: path.clone(), model: model.clone(), key_id: key.id.clone(),
                    key_name: key.name.clone(), account: String::new(), events: vec![e.clone()],
                    tokens_in: est, tokens_out: 0, success: false, first_byte_ms: 0, status: 502,
                });
                store::bump_key_usage(&key.id, 0); state.limiter.release(est, 0);
                let body = if proto == Protocol::Anthropic { protocols::anthropic_error(&e).to_string() } else { json_err(&e).to_string() };
                write_response(&mut stream, 502, "application/json", &body, "");
            }
        }
        return;
    }

    // 非流式：缓冲上游 SSE，转成 JSON
    let snapshot = acquire_snapshot(state, &model);
    let result = route_chat(state, snapshot, &body_json, &settings, None);
    match result {
        Ok(r) => {
            let out = match proto {
                Protocol::Chat => protocols::sse_to_chat_json(&r.body, &model),
                Protocol::Anthropic => protocols::sse_to_anthropic_json(&r.body, &model),
                Protocol::Responses => protocols::sse_to_responses_json(&r.body, &model),
            };
            store::append_usage(&UsageEvent {
                at: store::now_ms(), path: path.clone(), model: model.clone(), key_id: key.id.clone(),
                key_name: key.name.clone(), account: r.account.clone(), events: r.events.clone(),
                tokens_in: est, tokens_out: (r.body.len()/4) as u64, success: true,
                first_byte_ms: r.first_byte_ms, status: 200,
            });
            store::bump_key_usage(&key.id, r.body.len() as u64 / 4);
            state.limiter.release(est, r.body.len() as u64 / 4);
            write_json(&mut stream, 200, &out);
        }
        Err(e) => {
            crate::logging::error("chat", &format!("upstream failed for model {}: {}", model, e));
            store::append_usage(&UsageEvent {
                at: store::now_ms(), path: path.clone(), model: model.clone(), key_id: key.id.clone(),
                key_name: key.name.clone(), account: String::new(), events: vec![e.clone()],
                tokens_in: est, tokens_out: 0, success: false, first_byte_ms: 0, status: 502,
            });
            store::bump_key_usage(&key.id, 0); state.limiter.release(est, 0);
            let body = if proto == Protocol::Anthropic { protocols::anthropic_error(&e).to_string() } else { json_err(&e).to_string() };
            write_response(&mut stream, 502, "application/json", &body, "");
        }
    }
}

fn model_ids(state: &GatewayState) -> Vec<String> {
    // 统一带 Provider 前缀：workbuddy/<id>、doubao/<key>
    let mut ids: Vec<String> = workbuddy_model_ids(state)
        .into_iter()
        .map(|id| crate::providers::public_model_id(crate::providers::WORKBUDDY, &id))
        .collect();
    ids.extend(doubao_model_ids(state));
    ids
}

/// 豆包通道对外暴露的模型（`doubao/<key>`）。
///
/// 只在该通道开启且至少有一个已登录账号时出现：没有账号却列出模型，
/// 客户端选过去只会拿到「账号池为空」的报错。
fn doubao_model_ids(state: &GatewayState) -> Vec<String> {
    if !state.settings.lock().unwrap().doubao.enabled {
        return Vec::new();
    }
    let has_login = state.doubao.lock().unwrap().accounts.iter().any(|a| a.logged_in);
    if !has_login {
        return Vec::new();
    }
    if let Ok(text) = std::fs::read_to_string(crate::config::doubao_catalog_path()) {
        if let Ok(models) = serde_json::from_str::<Vec<crate::doubao_api::DoubaoModel>>(&text) {
            if !models.is_empty() {
                return models.iter().map(|m| crate::doubao_api::public_model_id(&m.key)).collect();
            }
        }
    }
    crate::doubao_api::static_catalog()
        .iter()
        .map(|m| crate::doubao_api::public_model_id(&m.key))
        .collect()
}

fn workbuddy_model_ids(state: &GatewayState) -> Vec<String> {
    use crate::store::{Catalog, CatalogModel};
    let cat = store::load_catalog();
    if !cat.models.is_empty() {
        return cat.models.into_iter().map(|m| m.id).collect();
    }
    // 目录为空时实时向上游拉取，绝不返回硬编码的假模型清单。
    let settings = state.settings.lock().unwrap().clone();
    let account = {
        let pool = state.pool.lock().unwrap();
        pool.ranked().first().cloned().or_else(|| pool.accounts.first().cloned())
    };
    if let Some(a) = account {
        if let Some(models) = catalog::fetch_catalog(&a, &settings) {
            let c = Catalog { fetched_at: store::now_ms(), models: models.clone() };
            let _ = store::save_catalog(&c);
            return models.into_iter().map(|m: CatalogModel| m.id).collect();
        }
        crate::logging::warn("models", "上游目录拉取失败，/v1/models 返回空列表（不使用硬编码假数据）");
    }
    Vec::new()
}

/// 执行自动运营任务（签到 / 兑换 / 点亮），供后台定时任务与手动端点共用。
/// force=true 时忽略"当天已执行"限制。返回执行摘要。
pub fn run_auto_ops(state: &Arc<GatewayState>, force: bool) -> serde_json::Value {
    let settings = state.settings.lock().unwrap().clone();
    let today = store::today_str();
    let mut rec = store::load_auto_ops();
    let want_checkin = settings.accounts.auto_checkin;
    let want_redeem = settings.accounts.auto_redeem;
    let want_lightup = settings.accounts.auto_lightup;
    let want_doubao_checkin = settings.doubao.auto_checkin;
    if !(want_checkin || want_redeem || want_lightup || want_doubao_checkin) {
        return serde_json::json!({"skipped":true,"reason":"未启用任何自动任务"});
    }
    // 豆包的自动签到按北京时间 09:00 起单独记一天，不能被 WorkBuddy 的凌晨任务吃掉
    let doubao_today_done = rec.get("last_doubao_day").and_then(|v| v.as_str()) == Some(crate::doubao::beijing_today().as_str());
    if !force && rec.get("last_day").and_then(|v| v.as_str()) == Some(today.as_str())
        && (!want_doubao_checkin || doubao_today_done) {
        return serde_json::json!({"skipped":true,"reason":"今日已执行","last_run_at":rec.get("last_run_at")});
    }
    let mut ran_doubao = false;
    // 只处理入池账号；一次取快照后释放锁，网络请求不持锁
    let accounts: Vec<_> = {
        let pool = state.pool.lock().unwrap();
        let all = pool.pool_members.is_empty();
        pool.accounts.iter()
            .filter(|a| all || pool.pool_members.contains(&a.id))
            .cloned().collect()
    };
    let mut results = Vec::new();
    for a in accounts {
        if want_checkin {
            match upstream::checkin_claim(&a, &settings) {
                Some(r) => { store::log_activity(&a.nickname, "自动签到", true, &format!("+{} 积分", r["credit"])); results.push(serde_json::json!({"account":a.nickname,"op":"签到","ok":true,"credit":r["credit"]})); }
                None => { store::log_activity(&a.nickname, "自动签到", false, "失败或已签"); results.push(serde_json::json!({"account":a.nickname,"op":"签到","ok":false})); }
            }
        }
        if want_redeem {
            // 自动兑换所有可领档位（从高到低）
            if let Some(g) = upstream::growth_streak(&a, &settings) {
                let tiers: Vec<String> = g.get("availableTiers").and_then(|v| v.as_array()).map(|arr| arr.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect()).unwrap_or_default();
                for tier in tiers {
                    match upstream::growth_redeem(&a, &settings, &tier) {
                        Some(r) => { store::log_activity(&a.nickname, &format!("自动兑换 {}", tier), true, &format!("+{} 积分", r["credit"])); results.push(serde_json::json!({"account":a.nickname,"op":"兑换","tier":tier,"ok":true,"credit":r["credit"]})); }
                        None => { store::log_activity(&a.nickname, &format!("自动兑换 {}", tier), false, "不可兑换"); }
                    }
                }
            }
        }
        if want_lightup {
            match upstream::light_up_today(&a, &settings) {
                Ok(msg) => { store::log_activity(&a.nickname, "自动点亮", true, &msg); results.push(serde_json::json!({"account":a.nickname,"op":"点亮","ok":true})); }
                Err(e) => { let d = e.chars().take(80).collect::<String>(); store::log_activity(&a.nickname, "自动点亮", false, &d); results.push(serde_json::json!({"account":a.nickname,"op":"点亮","ok":false,"message":d})); }
            }
        }
    }

    // 豆包自动签到（北京时间 09:00 起）：一次性独立浏览器 + 官方活动页原生点击。
    // 每题只提交一次；待核对 / 当天已成功 / 当天尝试超过 3 次的账号都跳过。
    if want_doubao_checkin {
        use chrono::Timelike;
        let now_local = chrono::Utc::now().with_timezone(
            &chrono::FixedOffset::east_opt(8 * 3600).unwrap_or_else(|| chrono::FixedOffset::east_opt(0).unwrap())
        );
        let today = crate::doubao::beijing_today();
        if now_local.hour() < 9 {
            results.push(serde_json::json!({"account":"豆包","op":"签到","ok":false,"message":"北京时间 09:00 前不执行自动签到"}));
        } else {
            ran_doubao = true;
            let targets: Vec<(String, String, String)> = {
                let pool = state.doubao.lock().unwrap();
                pool.accounts.iter()
                    .filter(|a| a.logged_in && !a.checkin.needs_review)
                    .filter(|a| a.checkin.date != today || (a.checkin.status != "success" && a.checkin.status != "already"))
                    .filter(|a| {
                        a.checkin.date != today || (a.checkin.attempts < 3
                            && store::now_ms().saturating_sub(a.checkin.checked_at) >= 3_600_000)
                    })
                    .map(|a| (a.id.clone(), a.nickname.clone(), a.user_id.clone()))
                    .collect()
            };
            for (id, nickname, user_id) in targets {
                let Some(session) = crate::doubao_auth::load_session(&id) else { continue };
                let label = format!("豆包·{}", nickname);
                let result = crate::doubao_checkin::browser_checkin(&session, Some(&user_id), false);
                let outcome = result.unwrap_or_else(|e| crate::doubao_checkin::outcome_from_error(&e));
                state.doubao.lock().unwrap().update_checkin(&id, &outcome);
                let detail = if outcome.reward > 0.0 {
                    format!("{} +{}", outcome.message, outcome.reward)
                } else {
                    outcome.message.clone()
                };
                let ok = outcome.status != "error";
                store::log_activity(&label, "自动签到", ok, &detail);
                results.push(serde_json::json!({
                    "account": label, "op": "签到", "ok": ok,
                    "status": outcome.status, "code": outcome.code,
                    "message": detail,
                }));
            }
        }
    }

    let total = results.len();
    let success = results.iter().filter(|r| r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false)).count();
    let now = store::now_ms();
    rec["last_day"] = serde_json::json!(today);
    if ran_doubao {
        rec["last_doubao_day"] = serde_json::json!(crate::doubao::beijing_today());
    }
    rec["last_run_at"] = serde_json::json!(now);
    rec["success"] = serde_json::json!(success);
    rec["total"] = serde_json::json!(total);
    rec["last_result"] = serde_json::json!(&results);
    store::save_auto_ops(&rec);
    crate::logging::info("auto-ops", &format!("daily run: {}/{} ok", success, total));
    serde_json::json!({"skipped":false,"total":total,"success":success,"last_run_at":now,"results":results})
}

/// 在 base..base+19 内找可用端口；skip 用于避免管理端口撞上 API 端口。
fn bind_with_probe(host: &str, base: u16, skip: &[u16]) -> Result<(TcpListener, u16), String> {
    for offset in 0..20u16 {
        let port = base.saturating_add(offset);
        if skip.contains(&port) { continue; }
        if let Ok(l) = TcpListener::bind(format!("{}:{}", host, port)) {
            return Ok((l, port));
        }
    }
    Err(format!("端口 {}-{} 均被占用", base, base.saturating_add(19)))
}

fn accept_loop(listener: TcpListener, state: Arc<GatewayState>, kind: ListenerKind) {
    for incoming in listener.incoming() {
        if let Ok(stream) = incoming {
            let s = state.clone();
            std::thread::Builder::new().stack_size(2 * 1024 * 1024)
                .spawn(move || handle_client(stream, &s, kind)).ok();
        }
    }
}

/// 启动两套独立监听：API 端口只提供 /v1，管理端口只提供页面与 /admin。
/// 返回 (api_port, admin_port)，实际端口写回 settings 持久化。
pub fn start_gateway(state: Arc<GatewayState>) -> Result<(u16, u16), String> {
    let (host, api_base, admin_base) = {
        let s = state.settings.lock().unwrap();
        (s.server.host.clone(), s.server.port, s.server.admin_port)
    };

    let (api_listener, api_port) = bind_with_probe(&host, api_base, &[])?;
    let (admin_listener, admin_port) = bind_with_probe(&host, admin_base, &[api_port])?;

    {
        let mut s = state.settings.lock().unwrap();
        s.server.port = api_port;
        s.server.admin_port = admin_port;
    }
    let _ = config::save_settings(&state.settings.lock().unwrap());
    *state.running.lock().unwrap() = true;
    crate::logging::info("gateway", &format!("API listening on {}:{}", host, api_port));
    crate::logging::info("gateway", &format!("Admin listening on {}:{}", host, admin_port));

    let admin_state = state.clone();
    std::thread::Builder::new().name("whale-admin-http".into()).stack_size(4 * 1024 * 1024)
        .spawn(move || accept_loop(admin_listener, admin_state, ListenerKind::Admin))
        .map_err(|e| format!("管理端口线程启动失败: {}", e))?;
    std::thread::Builder::new().name("whale-api-http".into()).stack_size(4 * 1024 * 1024)
        .spawn(move || accept_loop(api_listener, state, ListenerKind::Api))
        .map_err(|e| format!("API 端口线程启动失败: {}", e))?;
    Ok((api_port, admin_port))
}

/// 对单个账号发一次最小真实请求，把限流/停权状态写回主池。
/// 新扫码入池的账号默认 usable=true 只表示"还没查过"，必须探测才知道真实状态。
pub fn probe_account_state(state: &Arc<GatewayState>, account_id: &str) {
    let settings = state.settings.lock().unwrap().clone();
    let account = {
        let pool = state.pool.lock().unwrap();
        pool.accounts.iter().find(|a| a.id == account_id).cloned()
    };
    let a = match account { Some(a) => a, None => return };
    let probe_model = if settings.models.default_model.is_empty() {
        "hy4flash-free".to_string()
    } else { settings.models.default_model.clone() };
    let probe_body = serde_json::json!({
        "model": probe_model,
        "messages": [{"role":"user","content":"hi"}],
        "max_tokens": 1,
        "stream": true,
    }).to_string();
    // 临时池绕过冷却强制探测，解析出的错误分类/恢复时间再合并回主池
    let mut probe = crate::accounts::AccountPool::single_for_test(a.clone());
    match upstream::chat_with_failover(&mut probe, &probe_body, &settings, None) {
        Ok(_) => {
            state.pool.lock().unwrap().record_success(&a.id);
            store::log_activity(&a.nickname, "状态探测", true, "可用");
        }
        Err(e) => {
            state.pool.lock().unwrap().merge_state_from(&a.id, &probe);
            store::log_activity(&a.nickname, "状态探测", false, e.chars().take(80).collect::<String>().as_str());
        }
    }
}

/// 定时全量探测：重测所有入池账号的真实状态。
/// 关键：不能跳过冷却中的账号 —— 否则一次误判（如模型级频率限制 6004 被当成
/// 账号限流写入冷却）会让账号永久卡在"限流"显示，定时任务再也纠正不了。
/// 真实限流的账号重测仍会拿到上游 resetAt，冷却会被刷新到正确时间，不会误清除。
/// 只用极小请求（max_tokens=1）探测，成本可控。
pub fn probe_all_accounts(state: &Arc<GatewayState>) -> usize {
    let ids: Vec<String> = {
        let pool = state.pool.lock().unwrap();
        pool.accounts.iter()
            .filter(|a| pool.pool_members.is_empty() || pool.pool_members.contains(&a.id))
            .map(|a| a.id.clone()).collect()
    };
    for id in &ids { probe_account_state(state, &id); }
    ids.len()
}

// ================= 管理接口 =================
mod admin {
    use super::*;
    use crate::store::{ApiKey, Catalog, CatalogModel, ModelOption};

    /// 解析 body 中的 id/ids/all，返回要操作的账号（从当前池快照中取）
    fn resolve_accounts(body: &serde_json::Value, state: &Arc<GatewayState>) -> Vec<crate::accounts::Account> {
        let pool = state.pool.lock().unwrap();
        let want: Vec<String> = if let Some(arr) = body.get("ids").and_then(|x| x.as_array()) {
            arr.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect()
        } else if let Some(id) = body.get("id").and_then(|x| x.as_str()) {
            vec![id.to_string()]
        } else if body.get("all").and_then(|x| x.as_bool()).unwrap_or(false) {
            pool.accounts.iter().filter(|a| pool.pool_members.is_empty() || pool.pool_members.contains(&a.id)).map(|a| a.id.clone()).collect()
        } else { vec![] };
        pool.accounts.iter().filter(|a| want.contains(&a.id)).cloned().collect()
    }

    pub fn handle(stream: &mut TcpStream, req: &Request, path: &str, query: &str, state: &Arc<GatewayState>) {
        // 远程部署时可用 WHALE_ADMIN_TOKEN 保护所有 /admin/* 接口；
        // 本机默认不设置，保持桌面版零配置可用。
        let required = std::env::var("WHALE_ADMIN_TOKEN").unwrap_or_default();
        if !required.is_empty() {
            let lower = req.headers.to_ascii_lowercase();
            let provided = lower.lines().find_map(|l| l.trim().strip_prefix("x-admin-token:").map(|v| v.trim()))
                .or_else(|| lower.lines().find_map(|l| l.trim().strip_prefix("authorization:"))
                    .and_then(|v| v.strip_prefix("bearer ")).map(|v| v.trim()));
            if provided != Some(required.as_str()) {
                return write_json(stream, 401, &auth_err("invalid admin token"));
            }
        }
        // 账号
        if path == "/admin/accounts" && req.method == "GET" {
            let accounts = state.pool.lock().unwrap().view();
            return write_json(stream, 200, &serde_json::json!({"accounts":accounts,"total":accounts.len()}));
        }
        if path == "/admin/accounts/refresh" && req.method == "POST" {
            let (regions, enabled, line) = {
                let s = state.settings.lock().unwrap();
                (s.accounts.regions.clone(), s.accounts.pool_enabled, s.accounts.safety_line)
            };
            let pending: Vec<String> = {
                let mut pool = state.pool.lock().unwrap();
                // 增量重扫：保留积分等内存数据，不要让重新扫描把它们清回 null
                pool.rescan(&regions);
                pool.pool_enabled = enabled;
                pool.safety_line = line;
                // 重测所有入池账号（含冷却中的）。只对从未测过账号做探测会导致
                // 误判的限流冷却永远无法被纠正 —— 用户点"重新扫描"却毫无变化。
                pool.accounts.iter()
                    .filter(|a| pool.pool_members.is_empty() || pool.pool_members.contains(&a.id))
                    .map(|a| a.id.clone()).collect()
            };
            for id in &pending { probe_account_state(state, id); }
            let total = state.pool.lock().unwrap().accounts.len();
            return write_json(stream, 200, &serde_json::json!({
                "ok":true,"total":total,"probed":pending.len()
            }));
        }
        if path == "/admin/accounts/pool" && req.method == "POST" {
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or(serde_json::json!({}));
            // 先改 pool 并取出快照，退出作用域释放 pool 锁后再取 settings 锁，避免反向锁顺序死锁
            let (members_snapshot, count) = {
                let mut pool = state.pool.lock().unwrap();
                if let Some(enabled) = body.get("enabled").and_then(|v| v.as_bool()) { pool.pool_enabled = enabled; }
                if let Some(members) = body.get("members").and_then(|v| v.as_array()) {
                    pool.pool_members = members.iter().filter_map(|m| m.as_str().map(|s| s.to_string())).collect();
                }
                if let Some(line) = body.get("safety_line").and_then(|v| v.as_f64()) { pool.safety_line = line; }
                (pool.pool_members.clone(), pool.pool_members.len())
            };
            // 持久化到 settings.json，重启后不再还原
            {
                let mut s = state.settings.lock().unwrap();
                s.accounts.pool_members = members_snapshot;
                if let Err(e) = crate::config::save_settings(&s) {
                    crate::logging::error("gateway", &format!("persist pool_members failed: {}", e));
                }
            }
            return write_json(stream, 200, &serde_json::json!({"ok":true,"members":count}));
        }
        if path == "/admin/accounts/delete" && req.method == "POST" {
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or(serde_json::json!({}));
            let id = body.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if id.is_empty() {
                return write_json(stream, 400, &serde_json::json!({"ok":false,"error":"缺少账号 id"}));
            }
            let result = {
                let mut pool = state.pool.lock().unwrap();
                pool.delete_account(&id)
            };
            match result {
                Ok(name) => {
                    // 同步持久化入池成员（删除后 pool_members 已剔除该 id）
                    let members_snapshot = state.pool.lock().unwrap().pool_members.clone();
                    {
                        let mut s = state.settings.lock().unwrap();
                        s.accounts.pool_members = members_snapshot;
                        let _ = crate::config::save_settings(&s);
                    }
                    write_json(stream, 200, &serde_json::json!({"ok":true,"id":id,"file":name}))
                }
                Err(e) => write_json(stream, 404, &serde_json::json!({"ok":false,"error":e})),
            }
        }
        if path == "/admin/accounts/test" && req.method == "POST" {
            // 单账号测试：只让被测账号参与，发一个极小 chat 请求验证可用性
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or(serde_json::json!({}));
            let id = body.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let settings = state.settings.lock().unwrap().clone();
            let (ok, msg, elapsed_ms) = {
                let account = { let p = state.pool.lock().unwrap(); p.accounts.iter().find(|a| a.id == id).cloned() };
                match account {
                    None => (false, "账号不存在".to_string(), 0u128),
                    Some(a) => {
                        // 构造只含该账号的临时池，绕过冷却强制测试
                        let mut probe = crate::accounts::AccountPool::single_for_test(a);
                        // 用设置里真实选定的模型发探测请求，不再写死某个模型。
                        let probe_model = if settings.models.default_model.is_empty() {
                            "hy4flash-free".to_string()
                        } else { settings.models.default_model.clone() };
                        let probe_body = serde_json::json!({
                            "model": probe_model,
                            "messages": [{"role":"user","content":"hi"}],
                            "max_tokens": 1,
                            "stream": true,
                        }).to_string();
                        let t = std::time::Instant::now();
                        match upstream::chat_with_failover(&mut probe, &probe_body, &settings, None) {
                            Ok(_) => {
                                let ms = t.elapsed().as_millis();
                                state.pool.lock().unwrap().record_success(&id);
                                (true, format!("可用 · {}ms", ms), ms)
                            }
                            Err(e) => {
                                let ms = t.elapsed().as_millis();
                                // 合并探测池里已解析好的错误分类与恢复时间（含 retryAt），
                                // 不用 classify(502) 覆盖，否则限流小时数会丢失
                                state.pool.lock().unwrap().merge_state_from(&id, &probe);
                                (false, e.chars().take(120).collect(), ms)
                            }
                        }
                    }
                }
            };
            return write_json(stream, 200, &serde_json::json!({
                "ok":ok,"message":msg,"elapsedMs":elapsed_ms,"lastTested":chrono::Utc::now().to_rfc3339()
            }));
        }

        // ===== 账号导出 / 导入（本项目自持凭据，仅本机 127.0.0.1） =====
        if path == "/admin/accounts/export" && req.method == "GET" {
            let regions = state.settings.lock().unwrap().accounts.regions.clone();
            let mut docs = Vec::new();
            for region in &regions {
                let dir = crate::config::credentials_dir(region);
                if let Ok(rd) = fs::read_dir(&dir) {
                    for e in rd.flatten() {
                        let name = e.file_name().to_string_lossy().to_string();
                        if !name.ends_with(".json") || name.starts_with('.') { continue; }
                        if let Ok(text) = fs::read_to_string(e.path()) {
                            if let Ok(doc) = serde_json::from_str::<serde_json::Value>(&text) {
                                docs.push(serde_json::json!({"region":region,"file":name,"doc":doc}));
                            }
                        }
                    }
                }
            }
            return write_json(stream, 200, &serde_json::json!({"version":1,"exportedAt":chrono::Utc::now().to_rfc3339(),"count":docs.len(),"accounts":docs}));
        }
        if path == "/admin/accounts/import" && req.method == "POST" {
            // 去掉可能的 UTF-8 BOM（Windows 记事本/PowerShell 保存的 JSON 常带 BOM，
            // serde_json 会因首字节 0xEF 报 "expected value at line 1 column 1" 而静默跳过）
            let raw = req.body.trim_start_matches('\u{feff}').trim();
            let body: serde_json::Value = serde_json::from_str(raw).unwrap_or(serde_json::json!({}));

            // 兼容三种输入形态：
            //  1) 本项目「导出账号」包裹：{"accounts":[{"region","file","doc"}]}
            //  2) 裸凭据对象：{"auth":{...},"accountId":...}（单个账号文件）
            //  3) 裸凭据数组：[{...},{...}]
            let mut entries: Vec<(String, String, serde_json::Value)> = Vec::new(); // (region, file, doc)
            let has_wrapper = body.get("accounts").and_then(|x| x.as_array()).is_some();
            if has_wrapper {
                for item in body.get("accounts").and_then(|x| x.as_array()).unwrap() {
                    let region = item.get("region").and_then(|x| x.as_str()).unwrap_or("cn").to_string();
                    let doc = match item.get("doc") { Some(d) => d.clone(), None => continue };
                    let name = item.get("file").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    entries.push((region, name, doc));
                }
            } else if let Some(arr) = body.as_array() {
                // 裸数组：可能是标准凭据，也可能是 workbuddy-accounts 扁平格式
                // （字段如 access_token/uid/nickname + auth_raw，auth_raw 是字符串化的标准凭据）
                for item in arr {
                    let mut doc = item.clone();
                    // workbuddy-accounts 格式：优先用 auth_raw 还原标准凭据
                    if let Some(ar) = item.get("auth_raw") {
                        let parsed: Option<serde_json::Value> = match ar {
                            serde_json::Value::String(s) => serde_json::from_str(s).ok(),
                            other => Some(other.clone()),
                        };
                        if let Some(mut standard) = parsed {
                            // auth_raw 里通常没有 accountId。用 uin 的 sha256[:24] 生成，
                            // 与扫码登录(oauth_poll)及现有凭据保持同一 id 规则，避免同一账号重复导入。
                            let uid = item.get("uid").and_then(|x| x.as_str()).unwrap_or("");
                            let uin = item.get("uin").and_then(|x| x.as_str()).unwrap_or("")
                                .to_string();
                            let uin_from_doc = standard.get("account").and_then(|a| a.get("uin"))
                                .and_then(|x| x.as_str()).unwrap_or("").to_string();
                            let seed = if !uin.is_empty() { uin }
                                       else if !uin_from_doc.is_empty() { uin_from_doc }
                                       else { uid.to_string() };
                            if standard.get("accountId").and_then(|x| x.as_str()).unwrap_or("").is_empty() && !seed.is_empty() {
                                use sha2::Digest;
                                let hash = hex::encode(sha2::Sha256::digest(seed.as_bytes()));
                                standard["accountId"] = serde_json::json!(&hash[..24]);
                            }
                            doc = standard;
                        }
                    } else if item.get("auth").is_none() && item.get("access_token").is_some() {
                        // 纯扁平格式（无 auth_raw）：从下划线字段重建标准凭据
                        let g = |k: &str| item.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
                        let uid = g("uid");
                        doc = serde_json::json!({
                            "accountId": uid,
                            "auth": {
                                "accessToken": g("access_token"),
                                "refreshToken": g("refresh_token"),
                                "expiresAt": item.get("expiresAt").and_then(|x| x.as_i64()).unwrap_or(0),
                                "domain": g("domain"),
                            },
                            "account": { "uid": uid, "nickname": g("nickname") }
                        });
                    }
                    entries.push(("cn".to_string(), String::new(), doc));
                }
            } else if body.get("auth").is_some() {
                let region = body.get("region").and_then(|x| x.as_str()).unwrap_or("cn").to_string();
                entries.push((region, String::new(), body.clone()));
            }

            let mut imported = 0; let mut skipped = 0; let mut errors = Vec::new();
            let mut names: Vec<String> = Vec::new();
            let regions_set = {
                let s = state.settings.lock().unwrap();
                s.accounts.regions.clone()
            };

            // 建立现有凭据的身份索引：uid(前8位) / uin / accountId -> 现有文件名。
            // 导入时按身份匹配，命中就覆盖原文件，避免同一账号反复导入产生重复条目。
            // value = (region, 文件名, 现有accountId)
            let mut identity_to_file: std::collections::HashMap<String, (String, String, String)> = std::collections::HashMap::new();
            for reg in &regions_set {
                let d = crate::config::credentials_dir(reg);
                if let Ok(rd) = fs::read_dir(&d) {
                    for e in rd.flatten() {
                        let fname = e.file_name().to_string_lossy().to_string();
                        if !fname.ends_with(".json") { continue; }
                        if let Ok(txt) = fs::read_to_string(e.path()) {
                            let txt = txt.trim_start_matches('\u{feff}');
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(txt) {
                                let acc = v.get("account");
                                let uid = acc.and_then(|a| a.get("uid")).and_then(|x| x.as_str()).unwrap_or("");
                                let uin = acc.and_then(|a| a.get("uin")).and_then(|x| x.as_str()).unwrap_or("");
                                let aid = v.get("accountId").and_then(|x| x.as_str()).unwrap_or("");
                                let existing_id = if !aid.is_empty() { aid.to_string() }
                                                  else { fname.trim_end_matches(".json").to_string() };
                                let mut keys = Vec::new();
                                if !uid.is_empty() { keys.push(uid.chars().take(8).collect::<String>()); keys.push(uid.to_string()); }
                                if !uin.is_empty() { keys.push(uin.to_string()); }
                                if !aid.is_empty() { keys.push(aid.to_string()); }
                                keys.push(fname.trim_end_matches(".json").to_string());
                                for k in keys {
                                    identity_to_file.entry(k).or_insert((reg.clone(), fname.clone(), existing_id.clone()));
                                }
                            }
                        }
                    }
                }
            }

            for (region_in, name_in, doc) in &entries {
                let region = if region_in.is_empty() { "cn" } else { region_in.as_str() };
                let account_id = doc.get("accountId").and_then(|x| x.as_str()).unwrap_or("");
                let doc_uid = doc.get("account").and_then(|a| a.get("uid")).and_then(|x| x.as_str()).unwrap_or("");
                let doc_uin = doc.get("account").and_then(|a| a.get("uin")).and_then(|x| x.as_str()).unwrap_or("");

                // 身份去重：按 uid前8位 / uin / accountId 找现有文件，命中则覆盖它
                let mut matched: Option<(String, String, String)> = None;
                for k in [doc_uid.chars().take(8).collect::<String>(), doc_uid.to_string(), doc_uin.to_string(), account_id.to_string()] {
                    if k.is_empty() { continue; }
                    if let Some(f) = identity_to_file.get(&k) { matched = Some(f.clone()); break; }
                }

                // 目标文件名 + 保留现有 accountId（避免限流/积分等状态因 id 变化而丢失）
                let mut doc = doc.clone();
                let mut name = name_in.clone();
                if let Some((ref reg, ref existing_file, ref existing_id)) = matched {
                    if name.is_empty() { name = existing_file.clone(); }
                    // 保留原账号 id，状态文件 account-states.json 仍能对上
                    doc["accountId"] = serde_json::json!(existing_id);
                } else if name.is_empty() {
                    name = if !account_id.is_empty() { format!("{}.json", account_id) }
                           else {
                               let seed = if !doc_uid.is_empty() { doc_uid } else { doc_uin };
                               if seed.is_empty() { String::new() } else { format!("{}.json", seed) }
                           };
                }
                let has_token = doc.get("auth").and_then(|a| a.get("accessToken")).and_then(|t| t.as_str()).map(|s| !s.is_empty()).unwrap_or(false);
                if name.is_empty() || !has_token { skipped += 1; continue; }
                let region = if !account_id.is_empty() { region.to_string() }
                             else if regions_set.contains(&region.to_string()) { region.to_string() }
                             else if regions_set.len() == 1 { regions_set[0].clone() }
                             else { region.to_string() };
                // 命中现有账号时，用其所在 region
                let region = if let Some((ref reg, _, _)) = matched { reg.clone() } else { region };
                let dir = crate::config::credentials_dir(&region);
                let _ = fs::create_dir_all(&dir);
                let dest = dir.join(&name);
                match fs::write(&dest, serde_json::to_string_pretty(&doc).unwrap_or_default()) {
                    Ok(_) => { imported += 1; names.push(name.trim_end_matches(".json").chars().take(10).collect()); }
                    Err(e) => errors.push(format!("{}: {}", name, e)),
                }
            }
            // 导入后立即重扫账号池，让新凭据立刻进入列表并自动入池（避免竞态/需手动刷新）
            if imported > 0 {
                let regions = state.settings.lock().unwrap().accounts.regions.clone();
                {
                    let mut pool = state.pool.lock().unwrap();
                    pool.rescan(&regions);
                    // 同步新入池成员到 settings 以便持久化
                    state.settings.lock().unwrap().accounts.pool_members = pool.pool_members.clone();
                }
            }
            let _ = crate::config::save_settings(&state.settings.lock().unwrap());
            store::log_activity("系统", "导入账号", errors.is_empty(), &format!("导入 {} / 跳过 {}", imported, skipped));
            return write_json(stream, 200, &serde_json::json!({"ok":errors.is_empty(),"imported":imported,"skipped":skipped,"names":names,"errors":errors}));
        }
        if path == "/admin/accounts/login-guide" && req.method == "GET" {
            return write_json(stream, 200, &serde_json::json!({
                "ok":true,
                "steps":[
                    "1. 点「扫码登录」，Whale Model Hub 会打开授权页",
                    "2. 用微信/手机号在网页完成登录",
                    "3. 登录后账号自动写入本项目凭据目录并出现在账号池",
                    "4. 如需迁移到别的机器，用「导出账号」拿到 JSON，再到新机器「导入账号」"
                ],
                "vaultPath":"data/credentials/{region}/*.json（本项目自持，与 DSH 无关）"
            }));
        }
        if path == "/admin/login/start" && req.method == "POST" {
            // 启动扫码登录：申请 state，返回登录页 URL（前端负责打开浏览器）
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or(serde_json::json!({}));
            let region = body.get("region").and_then(|x| x.as_str()).unwrap_or("cn").to_string();
            match upstream::oauth_start(&region) {
                Ok((login_id, url, expires_in)) => write_json(stream, 200, &serde_json::json!({
                    "ok":true,"login_id":login_id,"url":url,"expires_in":expires_in,"region":region
                })),
                Err(e) => write_json(stream, 200, &serde_json::json!({"ok":false,"error":e})),
            }
            return;
        }
        if path == "/admin/login/poll" && req.method == "POST" {
            // 轮询登录结果：pending / 成功（凭据已落 vault）/ 失败
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or(serde_json::json!({}));
            let login_id = body.get("login_id").and_then(|x| x.as_str()).unwrap_or("");
            match upstream::oauth_poll(login_id) {
                upstream::OAuthPoll::Pending => write_json(stream, 200, &serde_json::json!({"status":"pending"})),
                upstream::OAuthPoll::Ok { nickname, account_id } => {
                    // 凭据已写入本项目凭据目录，增量重扫让新账号出现（保留已有账号的积分）
                    let regions = state.settings.lock().unwrap().accounts.regions.clone();
                    {
                        let mut pool = state.pool.lock().unwrap();
                        pool.rescan(&regions);
                    }
                    // 新账号默认 usable=true 只表示"还没检测过"。这里发一次真实请求，
                    // 把限流/停权状态落盘，避免页面显示"可用"但实际已被限流。
                    probe_account_state(state, &account_id);
                    store::log_activity(&nickname, "扫码登录", true, &format!("账号 {} 已入池", account_id.chars().take(8).collect::<String>()));
                    write_json(stream, 200, &serde_json::json!({"status":"ok","nickname":nickname,"account_id":account_id}))
                }
                upstream::OAuthPoll::Err(e) => write_json(stream, 200, &serde_json::json!({"status":"error","error":e})),
            }
            return;
        }
        if path == "/admin/open-url" && req.method == "POST" {
            // 用系统默认浏览器打开链接（Tauri WebView 内 window.open 会被拦截）
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or(serde_json::json!({}));
            let url = body.get("url").and_then(|x| x.as_str()).unwrap_or("");
            match open_url_in_browser(url) {
                Ok(()) => write_json(stream, 200, &serde_json::json!({"ok":true})),
                Err(e) => write_json(stream, 200, &serde_json::json!({"ok":false,"error":e})),
            }
            return;
        }

        // ===== 活动记录 =====
        if path == "/admin/activity" && req.method == "GET" {
            let n = query.split('&').find_map(|kv| kv.strip_prefix("n=")).and_then(|s| s.parse().ok()).unwrap_or(50usize);
            return write_json(stream, 200, &serde_json::json!({"items":store::load_activity(n)}));
        }
        if path == "/admin/activity/clear" && req.method == "POST" {
            store::clear_activity();
            return write_json(stream, 200, &serde_json::json!({"ok":true}));
        }

        // ===== 运营接口：签到 / 成长 / 福利 / 点亮 =====
        if path == "/admin/ops/auto-status" && req.method == "GET" {
            let s = state.settings.lock().unwrap();
            let rec = store::load_auto_ops();
            return write_json(stream, 200, &serde_json::json!({
                "auto_checkin":s.accounts.auto_checkin,
                "doubao_auto_checkin":s.doubao.auto_checkin,
                "auto_redeem":s.accounts.auto_redeem,
                "auto_lightup":s.accounts.auto_lightup,
                "last_run_at":rec.get("last_run_at"),
                "last_day":rec.get("last_day"),
                "today":store::today_str(),
                "success":rec.get("success"),"total":rec.get("total")
            }));
        }
        if path == "/admin/ops/auto-run" && req.method == "POST" {
            let r = super::run_auto_ops(state, true);
            return write_json(stream, 200, &r);
        }
        if path == "/admin/ops/status" && req.method == "GET" {
            // 单账号聚合状态：签到 + 成长 + 福利
            let id = query.split('&').find_map(|kv| kv.strip_prefix("id=")).unwrap_or("");
            let settings = state.settings.lock().unwrap().clone();
            let acc = { state.pool.lock().unwrap().accounts.iter().find(|a| a.id == id).cloned() };
            let data = match acc {
                Some(a) => serde_json::json!({
                    "checkin": upstream::checkin_status(&a, &settings),
                    "growthToday": upstream::growth_today(&a, &settings),
                    "growthStreak": upstream::growth_streak(&a, &settings),
                    "benefits": upstream::benefits(&a, &settings),
                }),
                None => serde_json::json!({"error":"账号不存在"}),
            };
            return write_json(stream, 200, &data);
        }
        if path == "/admin/ops/checkin" && req.method == "POST" {
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or(serde_json::json!({}));
            let settings = state.settings.lock().unwrap().clone();
            let accounts = resolve_accounts(&body, &state);
            let total = accounts.len(); let mut ok = 0; let mut results = Vec::new();
            for a in &accounts {
                match upstream::checkin_claim(a, &settings) {
                    Some(r) => { ok += 1; store::log_activity(&a.nickname, "签到", true, &format!("+{} 积分", r["credit"])); results.push(serde_json::json!({"nickname":a.nickname,"ok":true,"credit":r["credit"]})); }
                    None => { store::log_activity(&a.nickname, "签到", false, "失败或已签"); results.push(serde_json::json!({"nickname":a.nickname,"ok":false})); }
                }
            }
            return write_json(stream, 200, &serde_json::json!({"ok":true,"total":total,"success":ok,"results":results}));
        }
        if path == "/admin/ops/redeem" && req.method == "POST" {
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or(serde_json::json!({}));
            let tier = body.get("tier").and_then(|x| x.as_str()).unwrap_or("7d").to_string();
            let settings = state.settings.lock().unwrap().clone();
            let accounts = resolve_accounts(&body, &state);
            let mut results = Vec::new();
            for a in &accounts {
                match upstream::growth_redeem(a, &settings, &tier) {
                    Some(r) => { store::log_activity(&a.nickname, &format!("兑换连签 {}", tier), true, &format!("+{} 积分", r["credit"])); results.push(serde_json::json!({"nickname":a.nickname,"ok":true,"credit":r["credit"]})); }
                    None => { store::log_activity(&a.nickname, &format!("兑换连签 {}", tier), false, "不可兑换"); results.push(serde_json::json!({"nickname":a.nickname,"ok":false})); }
                }
            }
            return write_json(stream, 200, &serde_json::json!({"ok":true,"results":results}));
        }
        if path == "/admin/ops/benefit-claim" && req.method == "POST" {
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or(serde_json::json!({}));
            let kind = body.get("kind").and_then(|x| x.as_str()).unwrap_or("gift").to_string();
            let settings = state.settings.lock().unwrap().clone();
            let accounts = resolve_accounts(&body, &state);
            let mut results = Vec::new();
            for a in &accounts {
                match upstream::benefit_claim(a, &settings, &kind) {
                    Some(r) => { store::log_activity(&a.nickname, &format!("领取{}", kind), true, &format!("+{} 积分", r["creditNum"])); results.push(serde_json::json!({"nickname":a.nickname,"ok":true,"creditNum":r["creditNum"]})); }
                    None => { store::log_activity(&a.nickname, &format!("领取{}", kind), false, "不可领取"); results.push(serde_json::json!({"nickname":a.nickname,"ok":false})); }
                }
            }
            return write_json(stream, 200, &serde_json::json!({"ok":true,"results":results}));
        }
        if path == "/admin/ops/lightup" && req.method == "POST" {
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or(serde_json::json!({}));
            let settings = state.settings.lock().unwrap().clone();
            let accounts = resolve_accounts(&body, &state);
            let mut results = Vec::new();
            for a in &accounts {
                match upstream::light_up_today(a, &settings) {
                    Ok(msg) => { store::log_activity(&a.nickname, "点亮今日活跃", true, &msg); results.push(serde_json::json!({"nickname":a.nickname,"ok":true,"message":msg})); }
                    Err(e) => { store::log_activity(&a.nickname, "点亮今日活跃", false, e.chars().take(80).collect::<String>().as_str()); results.push(serde_json::json!({"nickname":a.nickname,"ok":false,"message":e.chars().take(80).collect::<String>()})); }
                }
            }
            return write_json(stream, 200, &serde_json::json!({"ok":true,"results":results}));
        }
        if path == "/admin/accounts/detect" && req.method == "POST" {
            // 全量重新检测：逐个发最小请求，写回状态 + 活动记录
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or(serde_json::json!({}));
            let settings = state.settings.lock().unwrap().clone();
            let accounts = resolve_accounts(&body, &state);
            let mut results = Vec::new();
            let probe_model = if settings.models.default_model.is_empty() {
                "hy4flash-free".to_string()
            } else { settings.models.default_model.clone() };
            let probe_body = serde_json::json!({
                "model": probe_model,
                "messages": [{"role":"user","content":"hi"}],
                "max_tokens": 1,
                "stream": true,
            }).to_string();
            for a in &accounts {
                let mut probe = crate::accounts::AccountPool::single_for_test(a.clone());
                match upstream::chat_with_failover(&mut probe, &probe_body, &settings, None) {
                    Ok(_) => { state.pool.lock().unwrap().record_success(&a.id); store::log_activity(&a.nickname, "检测", true, "可用"); results.push(serde_json::json!({"nickname":a.nickname,"ok":true})); }
                    Err(e) => { state.pool.lock().unwrap().merge_state_from(&a.id, &probe); store::log_activity(&a.nickname, "检测", false, e.chars().take(80).collect::<String>().as_str()); results.push(serde_json::json!({"nickname":a.nickname,"ok":false,"message":e.chars().take(80).collect::<String>()})); }
                }
            }
            return write_json(stream, 200, &serde_json::json!({"ok":true,"results":results}));
        }

        if path == "/admin/accounts/credits" && req.method == "POST" {
            // 刷新所有账号余额（只读，POST billing/meter）
            let snapshot: Vec<crate::accounts::Account> = state.pool.lock().unwrap().accounts.clone();
            let settings = state.settings.lock().unwrap().clone();
            let mut updated = Vec::new();
            let mut failed: Vec<String> = Vec::new();
            for a in &snapshot {
                match upstream::fetch_credits(a, &settings) {
                    Some((c, expiry)) => {
                        state.pool.lock().unwrap().update_credits(&a.id, c, expiry);
                        updated.push(serde_json::json!({"id":a.id,"credits":c}));
                    }
                    None => failed.push(a.id.clone()),
                }
            }
            crate::logging::info("credits", &format!("refreshed {}/{} accounts", updated.len(), snapshot.len()));
            return write_json(stream, 200, &serde_json::json!({
                "ok":true,"updated":updated,"failed":failed,"total":snapshot.len()
            }));
        }

        // 模型目录
        if path == "/admin/models" && req.method == "GET" {
            let cat = store::load_catalog();
            let opts = store::load_model_options();
            // 目录为空时不造模型、不造倍率：返回空列表并明确提示去拉取真实目录。
            let mut error: Option<String> = None;
            if cat.models.is_empty() {
                error = Some("模型目录尚未从上游拉取，请点「刷新模型」".into());
            }
            let models: Vec<serde_json::Value> = if cat.models.is_empty() {
                Vec::new()
            } else {
                cat.models.iter().map(|m| {
                    let o = opts.get(&m.id);
                    serde_json::json!({"id":format!("workbuddy/{}",m.id),"bare":m.id,"free":m.credit_multiplier==0.0,
                        "enabled":o.map(|x|x.enabled).unwrap_or(true),"multiplier":m.credit_multiplier,
                        "supportsImages":o.map(|x|x.image_input).unwrap_or(m.supports_images),
                        "tiers":m.tiers,"promos":m.promos,"region":m.region,
                        "defaultTier":o.map(|x|x.default_tier.clone()).unwrap_or_default(),
                        "offThinking":o.map(|x|x.off_thinking).unwrap_or(false)})
                }).collect()
            };
            let mut out = serde_json::json!({"models":models});
            if let Some(e) = error { out["error"] = serde_json::json!(e); }
            return write_json(stream, 200, &out);
        }
        if path == "/admin/models/options" && req.method == "POST" {
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or(serde_json::json!({}));
            let mut opts = store::load_model_options();
            if let Some(arr) = body.get("options").and_then(|v| v.as_array()) {
                for item in arr {
                    if let Some(id) = item.get("id").and_then(|x| x.as_str()) {
                        let bare = crate::providers::bare_id(id);
                        let e = opts.entry(bare.to_string()).or_insert_with(ModelOption::default);
                        if let Some(v) = item.get("enabled").and_then(|x| x.as_bool()) { e.enabled = v; }
                        if let Some(v) = item.get("defaultTier").and_then(|x| x.as_str()) { e.default_tier = v.into(); }
                        if let Some(v) = item.get("supportsImages").and_then(|x| x.as_bool()) { e.image_input = v; }
                        if let Some(v) = item.get("offThinking").and_then(|x| x.as_bool()) { e.off_thinking = v; }
                        if let Some(v) = item.get("contextBudget").and_then(|x| x.as_u64()) { e.context_budget = v; }
                    }
                }
            }
            match store::save_model_options(&opts) {
                Ok(_) => write_json(stream, 200, &serde_json::json!({"ok":true})),
                Err(e) => write_json(stream, 500, &json_err(&e)),
            }
            return;
        }
        if path == "/admin/models/refresh" && req.method == "POST" {
            // 从上游 /v3/config 拉目录（功能等价：解析 modelId + 倍率）
            let settings = state.settings.lock().unwrap().clone();
            let snapshot: Vec<crate::accounts::Account> = state.pool.lock().unwrap().accounts.clone();
            let mut models = Vec::new();
            for a in snapshot.iter().take(1) {
                if let Some(cat) = catalog::fetch_catalog(a, &settings) { models = cat; break; }
            }
            if models.is_empty() {
                // 拉取失败时不写入任何伪造目录，保留上一次真实缓存。
                return write_json(stream, 200, &serde_json::json!({
                    "ok":false,"error":"上游目录拉取失败，未写入任何假数据；已保留上一次真实目录"
                }));
            }
            let c = Catalog { fetched_at: store::now_ms(), models };
            let n = c.models.len();
            match store::save_catalog(&c) {
                Ok(_) => write_json(stream, 200, &serde_json::json!({"ok":true,"count":n})),
                Err(e) => write_json(stream, 500, &json_err(&e)),
            }
            return;
        }

        // 密钥
        if path == "/admin/keys" && req.method == "GET" {
            let keys = store::load_keys();
            let list: Vec<serde_json::Value> = keys.iter().map(|k| serde_json::json!({
                "id":k.id,"name":k.name,"fingerprint":k.fingerprint,"enabled":k.enabled,
                "rpmLimit":k.rpm_limit,"tokenQuota":k.token_quota,"tokensUsed":k.tokens_used,
                "requests":k.requests,"createdAt":k.created_at,"lastUsedAt":k.last_used_at,
                "expiresAt":k.expires_at,"protected":k.protected,
            })).collect();
            return write_json(stream, 200, &serde_json::json!({"keys":list}));
        }
        if path == "/admin/keys" && req.method == "POST" {
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or(serde_json::json!({}));
            let name = body.get("name").and_then(|n| n.as_str()).unwrap_or("default");
            let raw = format!("sk-whale-{}", base64::encode(rand::random::<[u8; 24]>()).replace(['+','/','='], ""));
            let hash = store::hash_key(&raw);
            let fingerprint = format!("sk-whale-{}…{}", &raw[10..16], &raw[raw.len()-4..]);
            let mut keys = store::load_keys();
            let rec = ApiKey {
                id: hash.chars().take(12).collect(), name: name.into(), hash, fingerprint,
                enabled: true,
                rpm_limit: body.get("rpmLimit").and_then(|v| v.as_u64()).unwrap_or(0),
                token_quota: body.get("tokenQuota").and_then(|v| v.as_u64()).unwrap_or(0),
                tokens_used: 0, requests: 0, created_at: store::now_ms(), last_used_at: 0,
                expires_at: body.get("expiresAt").and_then(|v| v.as_u64()).unwrap_or(0),
                protected: body.get("protected").and_then(|v| v.as_bool()).unwrap_or(false),
            };
            keys.push(rec.clone());
            match store::save_keys(&keys) {
                Ok(_) => write_json(stream, 200, &serde_json::json!({"ok":true,"key":raw,"id":rec.id,"warning":"请立即复制保存，明文不再显示"})),
                Err(e) => write_json(stream, 500, &json_err(&e)),
            }
            return;
        }
        if path == "/admin/keys" && req.method == "PUT" {
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or(serde_json::json!({}));
            let id = body.get("id").and_then(|x| x.as_str()).unwrap_or("");
            let mut keys = store::load_keys();
            if let Some(k) = keys.iter_mut().find(|k| k.id == id) {
                if let Some(v) = body.get("enabled").and_then(|x| x.as_bool()) { k.enabled = v; }
                if let Some(v) = body.get("name").and_then(|x| x.as_str()) { k.name = v.into(); }
                if let Some(v) = body.get("rpmLimit").and_then(|x| x.as_u64()) { k.rpm_limit = v; }
                if let Some(v) = body.get("tokenQuota").and_then(|x| x.as_u64()) { k.token_quota = v; }
                if let Some(v) = body.get("expiresAt").and_then(|x| x.as_u64()) { k.expires_at = v; }
                if let Some(v) = body.get("protected").and_then(|x| x.as_bool()) { k.protected = v; }
                let _ = store::save_keys(&keys);
                return write_json(stream, 200, &serde_json::json!({"ok":true}));
            }
            return write_json(stream, 404, &json_err("key not found"));
        }
        if path == "/admin/keys" && req.method == "DELETE" {
            let id = query.split('&').find_map(|kv| kv.strip_prefix("id=")).unwrap_or("");
            let all = store::load_keys();
            if let Some(target) = all.iter().find(|k| k.id == id) {
                if target.protected {
                    return write_json(stream, 403, &json_err("该密钥受保护，禁止删除。请先在编辑中取消保护。"));
                }
            }
            let keys: Vec<ApiKey> = all.into_iter().filter(|k| k.id != id).collect();
            let _ = store::save_keys(&keys);
            return write_json(stream, 200, &serde_json::json!({"ok":true}));
        }

        // 用量
        if path == "/admin/usage" && req.method == "GET" {
            let events = store::load_usage();
            let total = events.len();
            // 按时间倒序返回全部记录，由前端分页（每页 50 条）。
            // 不再在后端截断 200 条，避免历史记录丢失导致分页不完整。
            let recent: Vec<&UsageEvent> = events.iter().rev().collect();
            let by_key = summarize(&events, |e| e.key_name.clone());
            let by_model = summarize(&events, |e| e.model.clone());
            let successes = events.iter().filter(|e| e.success).count();
            let avg_first = if successes > 0 {
                events.iter().filter(|e| e.success).map(|e| e.first_byte_ms).sum::<u64>() / successes as u64
            } else { 0 };
            return write_json(stream, 200, &serde_json::json!({
                "total":total,"recent":recent,"byKey":by_key,"byModel":by_model,
                "successRate": if total>0 { successes as f64 / total as f64 } else { 0.0 },
                "avgFirstByteMs": avg_first,
            }));
        }
        if path == "/admin/usage/clear" && req.method == "POST" {
            let _ = fs::write(config::usage_path(), "");
            return write_json(stream, 200, &serde_json::json!({"ok":true}));
        }
        // 按密钥 -> 模型聚合：每个密钥用了哪些模型、最近时间、token 量、消耗的账号
        if path == "/admin/usage/by-key" && req.method == "GET" {
            use std::collections::{BTreeMap, BTreeSet};
            let events = store::load_usage();
            #[derive(Default)]
            struct Agg {
                requests: u64, tokens_in: u64, tokens_out: u64, last_at: u64,
                errors: u64, accounts: BTreeSet<String>,
            }
            // key_key -> (key_name, model -> Agg)
            let mut by_key: BTreeMap<String, (String, BTreeMap<String, Agg>)> = BTreeMap::new();
            for e in &events {
                let kid = if e.key_id.is_empty() { "(internal)".to_string() } else { e.key_id.clone() };
                let kentry = by_key.entry(kid).or_insert_with(|| (e.key_name.clone(), BTreeMap::new()));
                if e.key_name.len() > kentry.0.len() { kentry.0 = e.key_name.clone(); }
                let a = kentry.1.entry(e.model.clone()).or_default();
                a.requests += 1;
                a.tokens_in += e.tokens_in;
                a.tokens_out += e.tokens_out;
                if e.at > a.last_at { a.last_at = e.at; }
                if !e.success { a.errors += 1; }
                if !e.account.is_empty() { a.accounts.insert(e.account.clone()); }
            }
            let mut groups: Vec<serde_json::Value> = Vec::new();
            for (kid, (kname, models)) in by_key {
                let mut model_list: Vec<serde_json::Value> = Vec::new();
                let mut k_req = 0u64; let mut k_in = 0u64; let mut k_out = 0u64; let mut k_last = 0u64;
                for (model, a) in models {
                    k_req += a.requests; k_in += a.tokens_in; k_out += a.tokens_out;
                    if a.last_at > k_last { k_last = a.last_at; }
                    let accounts: Vec<String> = a.accounts.into_iter().collect();
                    model_list.push(serde_json::json!({
                        "model": model,
                        "requests": a.requests,
                        "tokensIn": a.tokens_in,
                        "tokensOut": a.tokens_out,
                        "tokens": a.tokens_in + a.tokens_out,
                        "lastAt": a.last_at,
                        "errors": a.errors,
                        "accounts": accounts,
                    }));
                }
                model_list.sort_by(|a, b| b["lastAt"].as_u64().unwrap_or(0).cmp(&a["lastAt"].as_u64().unwrap_or(0)));
                groups.push(serde_json::json!({
                    "keyId": kid,
                    "keyName": kname,
                    "requests": k_req,
                    "tokensIn": k_in,
                    "tokensOut": k_out,
                    "tokens": k_in + k_out,
                    "lastAt": k_last,
                    "models": model_list,
                }));
            }
            groups.sort_by(|a, b| b["lastAt"].as_u64().unwrap_or(0).cmp(&a["lastAt"].as_u64().unwrap_or(0)));
            return write_json(stream, 200, &serde_json::json!({"groups":groups}));
        }

        // 设置
        if path == "/admin/settings" && req.method == "GET" {
            let s = state.settings.lock().unwrap();
            return write_json(stream, 200, &serde_json::json!({
                "server":s.server,"upstream":s.upstream,"accounts":s.accounts,
                "models":s.models,"limits":s.limits,"features":s.features,
            }));
        }
        if path == "/admin/settings" && req.method == "POST" {
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or(serde_json::json!({}));
            {
                let mut s = state.settings.lock().unwrap();
                if let Some(l) = body.get("limits") {
                    if let Some(v) = l.get("rpm").and_then(|x| x.as_u64()) { s.limits.rpm = v; }
                    if let Some(v) = l.get("tpm").and_then(|x| x.as_u64()) { s.limits.tpm = v; }
                    if let Some(v) = l.get("concurrency").and_then(|x| x.as_u64()) { s.limits.concurrency = v as usize; }
                    state.limiter.update(s.limits.rpm, s.limits.tpm, s.limits.concurrency);
                }
                if let Some(f) = body.get("features") {
                    if let Some(v) = f.get("image_gen").and_then(|x| x.as_bool()) { s.features.image_gen = v; }
                    if let Some(v) = f.get("video_gen").and_then(|x| x.as_bool()) { s.features.video_gen = v; }
                    if let Some(v) = f.get("web_search").and_then(|x| x.as_bool()) { s.features.web_search = v; }
                    if let Some(v) = f.get("cli_bridge").and_then(|x| x.as_bool()) { s.features.cli_bridge = v; }
                    if let Some(v) = f.get("usage_identity").and_then(|x| x.as_bool()) { s.features.usage_identity = v; }
                }
                if let Some(m) = body.get("models") {
                    if let Some(v) = m.get("default_model").and_then(|x| x.as_str()) { if !v.is_empty() { s.models.default_model = v.trim_start_matches("workbuddy/").to_string(); } }
                }
                if let Some(a) = body.get("accounts") {
                    if let Some(v) = a.get("pool_enabled").and_then(|x| x.as_bool()) { s.accounts.pool_enabled = v; state.pool.lock().unwrap().pool_enabled = v; }
                    if let Some(v) = a.get("safety_line").and_then(|x| x.as_f64()) { s.accounts.safety_line = v; state.pool.lock().unwrap().safety_line = v; }
                    if let Some(v) = a.get("auto_checkin").and_then(|x| x.as_bool()) { s.accounts.auto_checkin = v; }
                    if let Some(v) = a.get("auto_redeem").and_then(|x| x.as_bool()) { s.accounts.auto_redeem = v; }
                    if let Some(v) = a.get("auto_lightup").and_then(|x| x.as_bool()) { s.accounts.auto_lightup = v; }
                    if let Some(v) = a.get("test_size").and_then(|x| x.as_str()) { s.accounts.test_size = v.to_string(); }
                }
                if let Some(d) = body.get("doubao") {
                    if let Some(v) = d.get("enabled").and_then(|x| x.as_bool()) { s.doubao.enabled = v; }
                    if let Some(v) = d.get("pool_enabled").and_then(|x| x.as_bool()) {
                        s.doubao.pool_enabled = v;
                        state.doubao.lock().unwrap().pool_enabled = v;
                    }
                    if let Some(v) = d.get("gap_ms").and_then(|x| x.as_u64()) { s.doubao.gap_ms = v; }
                    if let Some(v) = d.get("auto_checkin").and_then(|x| x.as_bool()) { s.doubao.auto_checkin = v; }
                }
                let _ = config::save_settings(&s);
            }
            return write_json(stream, 200, &serde_json::json!({"ok":true}));
        }

        if path == "/admin/limits" && req.method == "GET" {
            return write_json(stream, 200, &state.limiter.snapshot());
        }

        // ---------------- 豆包通道（独立账号池，独立登录） ----------------
        if path.starts_with("/admin/doubao/") {
            return handle_doubao_admin(stream, req, path, state);
        }

        // 诊断 doctor（功能等价 DSH doctor）
        if path == "/admin/doctor" && req.method == "GET" {
            let s = state.settings.lock().unwrap();
            let pool = state.pool.lock().unwrap();
            let keys = store::load_keys();
            let cat = store::load_catalog();
            return write_json(stream, 200, &serde_json::json!({
                "service":"whale","version":env!("CARGO_PKG_VERSION"),
                "server":format!("{}:{}",s.server.host,s.server.port),
                "upstream":{"cn":s.upstream.cn_base,"global":s.upstream.global_base},
                "accounts":pool.accounts.len(),"usable":pool.view().iter().filter(|a|a.usable).count(),
                "poolEnabled":pool.pool_enabled,"models":cat.models.len(),
                "apiKeys":keys.len(),"catalogFetchedAt":cat.fetched_at,
                "dataDir":config::home().to_string_lossy(),
                "limits":state.limiter.snapshot(),
            }));
        }

        // 在线更新：状态 / 检查 / 下载安装
        if path == "/admin/update/status" && req.method == "GET" {
            return write_json(stream, 200, &crate::update::status());
        }
        if path == "/admin/update/check" {
            return write_json(stream, 200, &crate::update::check(true));
        }
        if path == "/admin/update/apply" && req.method == "POST" {
            let body: serde_json::Value =
                serde_json::from_str(&req.body).unwrap_or_else(|_| serde_json::json!({}));
            let version = body
                .get("version")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            return match crate::update::apply(&version) {
                Ok(()) => write_json(
                    stream,
                    200,
                    &serde_json::json!({"ok": true, "job": crate::update::job()}),
                ),
                Err(e) => write_json(
                    stream,
                    400,
                    &serde_json::json!({"ok": false, "error": e}),
                ),
            };
        }

        write_json(stream, 404, &json_err("unknown admin endpoint"));
    }

    /// 登录成功后写入池：先读额度与昵称，读不到也照常入池（登录态本身有效）。
    ///
    /// 返回 `(id, 是否校验通过, 校验失败原因)`。校验只看上游是否认这份 cookie：
    /// 额度或账号信息任意一个能读到，就算通过。
    fn doubao_upsert(
        pool: &mut crate::doubao::DoubaoPool,
        session: &crate::doubao_auth::Session,
        nickname: Option<String>,
    ) -> (String, bool, Option<String>) {
        let id = session.account_id();
        let quota = crate::doubao_api::fetch_quota(session);
        let identity = crate::doubao_api::fetch_identity(session);
        let upstream_name = identity.as_ref().ok().map(|i| i.nickname.clone()).filter(|s| !s.is_empty());
        let quota_err = quota.as_ref().err().cloned();
        let quota = quota.ok();
        let ok = quota.is_some() || identity.is_ok();
        let name = nickname
            .filter(|s| !s.trim().is_empty())
            .or(upstream_name)
            .unwrap_or_else(|| "豆包账号".to_string());
        let now = store::now_ms();
        // 重新登录 / 导入同一账号时保留当天的签到记录，避免重复领取
        let existing = pool.accounts.iter().find(|a| a.id == id);
        let checkin = existing.map(|a| a.checkin.clone()).unwrap_or_default();
        let existing_user = existing.map(|a| a.user_id.clone()).unwrap_or_default();
        let acct = crate::doubao::DoubaoAccount {
            id: id.clone(),
            nickname: name,
            user_id: identity.as_ref().map(|i| i.user_id.clone()).unwrap_or(existing_user),
            logged_in: ok,
            fingerprint: session.fingerprint.clone(),
            checkin,
            plan: quota.as_ref().map(|q| q.plan.clone()).unwrap_or_default(),
            package_used: quota.as_ref().map(|q| q.package_used).unwrap_or(0.0),
            package_total: quota.as_ref().map(|q| q.package_total).unwrap_or(0.0),
            package_resets_at: quota.as_ref().map(|q| q.package_resets_at).unwrap_or(0),
            incentive_used: quota.as_ref().map(|q| q.incentive_used).unwrap_or(0.0),
            incentive_total: quota.as_ref().map(|q| q.incentive_total).unwrap_or(0.0),
            incentive_expires_at: quota.as_ref().map(|q| q.incentive_expires_at).unwrap_or(0),
            exhausted: quota.as_ref().map(|q| q.exhausted).unwrap_or(false),
            available: quota.as_ref().map(|q| q.available).unwrap_or(0.0),
            expiring_soon: quota.as_ref().map(|q| q.expiring_soon).unwrap_or(0.0),
            last_checked: now,
            created_at: 0,
        };
        pool.upsert(acct);
        if ok {
            pool.record_success(&id);
            (id, true, None)
        } else {
            let reason = quota_err.unwrap_or_else(|| "上游未识别该会话".to_string());
            pool.mark_session_dead(&id, &reason);
            (id, false, Some(reason))
        }
    }

    /// 豆包通道的所有管理接口。与 WorkBuddy 的账号接口没有共享状态。
    fn handle_doubao_admin(stream: &mut TcpStream, req: &Request, path: &str, state: &Arc<GatewayState>) {
        if path == "/admin/doubao/status" && req.method == "GET" {
            let pool = state.doubao.lock().unwrap();
            let cfg = state.settings.lock().unwrap().doubao.clone();
            let logged = pool.accounts.iter().filter(|a| a.logged_in).count();
            return write_json(stream, 200, &serde_json::json!({
                "enabled": cfg.enabled,
                "accounts": pool.len(),
                "loggedIn": logged,
                "poolEnabled": pool.pool_enabled,
                "autoCheckin": cfg.auto_checkin,
                "platform": std::env::consts::OS,
                "supported": true,
                "seal": if cfg!(windows) { "dpapi" } else { "aes-256-gcm" },
            }));
        }

        if path == "/admin/doubao/accounts" && req.method == "GET" {
            let pool = state.doubao.lock().unwrap();
            let list = pool.view();
            return write_json(stream, 200, &serde_json::json!({"accounts": list, "total": list.len()}));
        }

        if path == "/admin/doubao/login/start" && req.method == "POST" {
            match crate::doubao_auth::start_qr_login() {
                Ok(login) => {
                    let id = format!("login-{}", store::now_ms());
                    let port = login.port;
                    crate::doubao_auth::logins().lock().unwrap().insert(id.clone(), login);
                    return write_json(stream, 200, &serde_json::json!({"ok": true, "loginId": id, "port": port}));
                }
                Err(e) => return write_json(stream, 400, &json_err(&e)),
            }
        }

        if path == "/admin/doubao/login/poll" && req.method == "POST" {
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or_default();
            let login_id = body.get("loginId").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if login_id.is_empty() {
                return write_json(stream, 400, &json_err("缺少 loginId"));
            }
            let polled = {
                let mut all = crate::doubao_auth::logins().lock().unwrap();
                all.get_mut(&login_id).map(|l| {
                    let r = crate::doubao_auth::poll_qr_login(l);
                    (r, l.cookies, crate::doubao_auth::qr_nickname(l), crate::doubao_auth::qr_error(l))
                })
            };
            let Some((result, cookies, nickname, qr_err)) = polled else {
                return write_json(stream, 404, &json_err("登录会话不存在或已结束"));
            };
            match result {
                Ok(None) => {
                    return write_json(stream, 200, &serde_json::json!({
                        "ok": true, "pending": true,
                        "cookies": cookies, "error": qr_err,
                    }))
                }
                Ok(Some(session)) => {
                    // 扫码完成：先关浏览器，再落盘
                    {
                        let mut all = crate::doubao_auth::logins().lock().unwrap();
                        if let Some(mut l) = all.remove(&login_id) {
                            crate::doubao_auth::stop_qr_login(&mut l);
                        }
                    }
                    let id = session.account_id();
                    if let Err(e) = crate::doubao_auth::save_session(&id, &session) {
                        return write_json(stream, 500, &json_err(&e));
                    }
                    let (id, valid, warning) = {
                        let mut pool = state.doubao.lock().unwrap();
                        doubao_upsert(&mut pool, &session, nickname)
                    };
                    return write_json(stream, 200, &serde_json::json!({
                        "ok": true,
                        "pending": false,
                        "accountId": id,
                        "valid": valid,
                        "warning": warning,
                        "cookieCount": session.pairs.len(),
                    }));
                }
                Err(e) => {
                    let mut all = crate::doubao_auth::logins().lock().unwrap();
                    if let Some(mut l) = all.remove(&login_id) {
                        crate::doubao_auth::stop_qr_login(&mut l);
                    }
                    return write_json(stream, 400, &json_err(&e));
                }
            }
        }

        if path == "/admin/doubao/login/cancel" && req.method == "POST" {
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or_default();
            let login_id = body.get("loginId").and_then(|x| x.as_str()).unwrap_or("");
            let mut all = crate::doubao_auth::logins().lock().unwrap();
            if let Some(mut l) = all.remove(login_id) {
                crate::doubao_auth::stop_qr_login(&mut l);
            }
            return write_json(stream, 200, &serde_json::json!({"ok": true}));
        }

        // 手动粘贴 Cookie（扫码不可用时的兜底）
        if path == "/admin/doubao/import" && req.method == "POST" {
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or_default();
            let raw = body
                .get("cookie")
                .or_else(|| body.get("cookies"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim();
            if raw.is_empty() {
                return write_json(stream, 400, &json_err("请粘贴豆包 Cookie"));
            }
            let mut session = crate::doubao_auth::Session::from_cookie_string(raw);
            if !session.has_session() {
                // 说清楚「到底缺什么」，避免用户反复试
                let found: Vec<&str> = session.pairs.keys().take(6).map(|s| s.as_str()).collect();
                let msg = if found.is_empty() {
                    "没有识别出任何 Cookie。请复制整行 `cookie:` 请求头（形如 sessionid=...; ），\
                     或只复制 sessionid 的值"
                        .to_string()
                } else {
                    format!(
                        "已识别 {} 项（{}），但没有 sessionid。请到 DevTools → Application → \
                         Cookies → https://www.doubao.com 找到 sessionid 再复制一次",
                        session.pairs.len(),
                        found.join(", ")
                    )
                };
                return write_json(stream, 400, &json_err(&msg));
            }
            if let Some(ua) = body.get("userAgent").and_then(|x| x.as_str()).filter(|s| !s.is_empty()) {
                session.fingerprint.user_agent = ua.to_string();
            }
            let nickname = body.get("name").and_then(|x| x.as_str()).map(|s| s.to_string());
            let missing = session.missing_preferred();
            let id = session.account_id();
            if let Err(e) = crate::doubao_auth::save_session(&id, &session) {
                return write_json(stream, 500, &json_err(&e));
            }
            let (id, valid, warning) = {
                let mut pool = state.doubao.lock().unwrap();
                doubao_upsert(&mut pool, &session, nickname)
            };
            return write_json(stream, 200, &serde_json::json!({
                "ok": true,
                "accountId": id,
                "valid": valid,
                "warning": warning,
                "cookieCount": session.pairs.len(),
                "missing": missing,
            }));
        }

        if path == "/admin/doubao/refresh" && req.method == "POST" {
            let ids: Vec<String> = state.doubao.lock().unwrap().accounts.iter().map(|a| a.id.clone()).collect();
            let mut refreshed = 0usize;
            let mut errors: Vec<String> = Vec::new();
            for id in &ids {
                let Some(session) = crate::doubao_auth::load_session(id) else {
                    state.doubao.lock().unwrap().mark_session_dead(id, "会话文件缺失或无法解密，请重新登录");
                    errors.push(format!("{}: 需要重新登录", id));
                    continue;
                };
                match crate::doubao_api::fetch_quota(&session) {
                    Ok(q) => {
                        state.doubao.lock().unwrap().update_quota(id, &q);
                        refreshed += 1;
                    }
                    Err(e) => errors.push(format!("{}: {}", id, e)),
                }
            }
            return write_json(stream, 200, &serde_json::json!({
                "ok": true, "refreshed": refreshed, "errors": errors,
            }));
        }

        // 豆包签到状态（只读）。默认走轻量 HTTP；browser=true 时用独立浏览器读官方活动页。
        if path == "/admin/doubao/checkin/status" && req.method == "POST" {
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or_default();
            let only = body.get("id").and_then(|x| x.as_str()).unwrap_or("");
            let use_browser = body.get("browser").and_then(|x| x.as_bool()).unwrap_or(false);
            let accounts: Vec<(String, String, String, bool)> = {
                let pool = state.doubao.lock().unwrap();
                pool.accounts.iter()
                    .filter(|a| only.is_empty() || a.id == only)
                    .map(|a| (a.id.clone(), a.nickname.clone(), a.user_id.clone(), a.logged_in))
                    .collect()
            };
            let mut rows = serde_json::Map::new();
            for (id, name, user_id, logged) in accounts {
                let v = if !logged {
                    serde_json::json!({"error": "账号未登录，请重新登录"})
                } else if use_browser {
                    match crate::doubao_auth::load_session(&id) {
                        None => serde_json::json!({"error": "会话缺失，请重新登录"}),
                        Some(s) => match crate::doubao_checkin::browser_checkin(&s, Some(&user_id), true) {
                            Ok(o) => {
                                let outcome = o;
                                state.doubao.lock().unwrap().update_checkin(&id, &outcome);
                                serde_json::json!({
                                    "supported": outcome.status != "unavailable",
                                    "checkedIn": outcome.status == "already",
                                    "status": outcome.status,
                                    "reward": outcome.reward,
                                    "message": outcome.message,
                                    "source": "browser",
                                })
                            }
                            Err(e) => {
                                let outcome = crate::doubao_checkin::outcome_from_error(&e);
                                state.doubao.lock().unwrap().update_checkin(&id, &outcome);
                                serde_json::json!({"error": outcome.message, "code": outcome.code, "source": "browser"})
                            }
                        },
                    }
                } else {
                    match crate::doubao_auth::load_session(&id) {
                        None => serde_json::json!({"error": "会话缺失，请重新登录"}),
                        Some(s) => match crate::doubao_api::checkin_status(&s) {
                            Ok(mut st) => {
                                st["source"] = serde_json::json!("http");
                                st
                            }
                            Err(e) => serde_json::json!({"error": e, "source": "http"}),
                        },
                    }
                };
                let mut v = v;
                v["nickname"] = serde_json::json!(name);
                rows.insert(id, v);
            }
            return write_json(stream, 200, &serde_json::json!({"ok": true, "status": rows}));
        }

        // 豆包手动 / 一键签到：每个账号用一次性无界面浏览器让官方页面提交；
        // 单个账号失败不影响其余账号，结果不明时标记「待核对」并阻止自动重试。
        if path == "/admin/doubao/checkin/claim" && req.method == "POST" {
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or_default();
            let id = body.get("id").and_then(|x| x.as_str()).unwrap_or("");
            let accounts: Vec<(String, String, String, bool)> = {
                let pool = state.doubao.lock().unwrap();
                pool.accounts.iter()
                    .filter(|a| id.is_empty() || a.id == id)
                    .map(|a| (a.id.clone(), a.nickname.clone(), a.user_id.clone(), a.logged_in))
                    .collect()
            };
            let mut results = Vec::new();
            let mut claimed = 0usize;
            let mut already = 0usize;
            let mut failed = 0usize;
            for (id, nickname, user_id, logged) in accounts {
                let outcome = if !logged {
                    crate::doubao_checkin::CheckinOutcome::error("NOT_LOGGED_IN", "账号未登录，请重新登录")
                } else {
                    match crate::doubao_auth::load_session(&id) {
                        None => crate::doubao_checkin::CheckinOutcome::error("SESSION_MISSING", "会话缺失或无法解密，请重新登录"),
                        Some(session) => {
                            match crate::doubao_checkin::browser_checkin(&session, Some(&user_id), false) {
                                Ok(o) => o,
                                Err(e) => crate::doubao_checkin::outcome_from_error(&e),
                            }
                        }
                    }
                };
                state.doubao.lock().unwrap().update_checkin(&id, &outcome);
                match outcome.status.as_str() {
                    "success" => claimed += 1,
                    "already" => already += 1,
                    _ => failed += 1,
                }
                let detail = if outcome.reward > 0.0 {
                    format!("{} +{}", outcome.message, outcome.reward)
                } else {
                    outcome.message.clone()
                };
                store::log_activity(&format!("豆包·{}", nickname), "签到", outcome.status != "error", &detail);
                results.push(serde_json::json!({
                    "id": id, "nickname": nickname, "ok": outcome.status != "error",
                    "status": outcome.status, "code": outcome.code,
                    "reward": outcome.reward, "message": detail,
                    "needsReview": outcome.needs_review,
                }));
            }
            return write_json(stream, 200, &serde_json::json!({
                "ok": true, "results": results,
                "summary": {"claimed": claimed, "already": already, "failed": failed},
            }));
        }

        // 账号状态自动检查：距上次检查超过 24 小时才查，避免刷新页面就打上游。
        if path == "/admin/doubao/check" && req.method == "POST" {
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or_default();
            let force = body.get("force").and_then(|x| x.as_bool()).unwrap_or(false);
            let ids: Vec<String> = {
                let pool = state.doubao.lock().unwrap();
                pool.accounts.iter()
                    .filter(|a| a.logged_in && (force || store::now_ms().saturating_sub(a.last_checked) >= 24 * 3600 * 1000))
                    .map(|a| a.id.clone())
                    .collect()
            };
            let mut checked = Vec::new();
            for id in ids {
                let Some(session) = crate::doubao_auth::load_session(&id) else { continue };
                let quota = crate::doubao_api::fetch_quota(&session).ok();
                let identity = crate::doubao_api::fetch_identity(&session).ok();
                let mut pool = state.doubao.lock().unwrap();
                if let Some(a) = pool.accounts.iter_mut().find(|a| a.id == id) {
                    if let Some(q) = quota { a.available = q.available; a.expiring_soon = q.expiring_soon; }
                    if let Some(i) = identity { a.nickname = i.nickname; a.user_id = i.user_id; }
                    a.last_checked = store::now_ms();
                    a.logged_in = true;
                }
                pool.save();
                checked.push(id);
            }
            return write_json(stream, 200, &serde_json::json!({"ok": true, "checked": checked}));
        }

        // 账号备份导出：含明文 Cookie，前端必须明确提示用户妥善保管。
        if path == "/admin/doubao/backup/export" && req.method == "POST" {
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or_default();
            let only = body.get("id").and_then(|x| x.as_str()).filter(|s| !s.is_empty());
            let pool = state.doubao.lock().unwrap();
            match crate::doubao_backup::export_backup(&pool, only) {
                Ok(backup) => return write_json(stream, 200, &serde_json::json!({"ok": true, "backup": backup})),
                Err(e) => return write_json(stream, 400, &json_err(&e)),
            }
        }

        // 账号备份导入：逐份验证身份，成功后按用户 ID 合并（不覆盖当前选择）。
        if path == "/admin/doubao/backup/import" && req.method == "POST" {
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or_default();
            let backup = match body.get("backup").cloned() {
                Some(v) => v,
                None => match body.get("text").and_then(|x| x.as_str())
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok()) {
                    Some(v) => v,
                    None => return write_json(stream, 400, &json_err("请提供有效的账号备份 JSON")),
                },
            };
            let results = match crate::doubao_backup::verify_backup(&backup) {
                Ok(v) => v,
                Err(e) => return write_json(stream, 400, &json_err(&e)),
            };
            let mut added = 0usize;
            let mut updated = 0usize;
            for entry in results.iter().filter(|r| r.ok) {
                let session = entry.session.clone().unwrap();
                if let Err(e) = crate::doubao_auth::save_session(&session.account_id(), &session) {
                    return write_json(stream, 500, &json_err(&e));
                }
                let mut pool = state.doubao.lock().unwrap();
                let existing = pool.accounts.iter().find(|a| !a.user_id.is_empty() && a.user_id == entry.user_id).cloned();
                let mut account = match existing.clone() {
                    Some(a) => a,
                    None => crate::doubao::DoubaoAccount {
                        id: session.account_id(), nickname: entry.nickname.clone(), user_id: entry.user_id.clone(),
                        ..Default::default()
                    },
                };
                account.nickname = if entry.nickname.is_empty() { entry.label.clone() } else { entry.nickname.clone() };
                account.user_id = entry.user_id.clone();
                account.logged_in = true;
                account.fingerprint = session.fingerprint.clone();
                account.last_checked = store::now_ms();
                pool.upsert(account);
                pool.record_success(&session.account_id());
                if existing.is_some() { updated += 1 } else { added += 1 }
            }
            let out: Vec<serde_json::Value> = results.iter().map(|r| serde_json::json!({
                "index": r.index, "label": r.label, "ok": r.ok, "error": r.error,
                "userId": r.user_id, "nickname": r.nickname,
            })).collect();
            return write_json(stream, 200, &serde_json::json!({
                "ok": true, "added": added, "updated": updated, "results": out,
            }));
        }

        if path == "/admin/doubao/delete" && req.method == "POST" {
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or_default();
            let id = body.get("id").and_then(|x| x.as_str()).unwrap_or("");
            if id.is_empty() {
                return write_json(stream, 400, &json_err("缺少 id"));
            }
            crate::doubao_auth::delete_session(id);
            let removed = state.doubao.lock().unwrap().remove(id);
            return write_json(stream, 200, &serde_json::json!({"ok": removed}));
        }

        if path == "/admin/doubao/models" && req.method == "GET" {
            let ids: Vec<String> = state.doubao.lock().unwrap().accounts
                .iter().filter(|a| a.logged_in).map(|a| a.id.clone()).collect();
            let mut models = Vec::new();
            for id in &ids {
                if let Some(session) = crate::doubao_auth::load_session(id) {
                    let list = crate::doubao_api::fetch_catalog(&session);
                    if !list.is_empty() {
                        models = list;
                        break;
                    }
                }
            }
            let source = if models.iter().any(|m| m.source == "remote") { "remote" } else { "static" };
            if models.is_empty() {
                models = crate::doubao_api::static_catalog();
            }
            let out: Vec<serde_json::Value> = models.iter().map(|m| serde_json::json!({
                "id": crate::doubao_api::public_model_id(&m.key),
                "key": m.key,
                "name": m.name,
                "provider": "doubao",
                "taskOnly": m.task_only,
                "rate": m.rate,
                "source": m.source,
            })).collect();
            // 缓存给 /v1/models 用，避免每次列模型都打上游
            if let Ok(text) = serde_json::to_string_pretty(&models) {
                let _ = std::fs::write(crate::config::doubao_catalog_path(), text);
            }
            return write_json(stream, 200, &serde_json::json!({
                "models": out, "source": source, "total": out.len(),
            }));
        }

        write_json(stream, 404, &json_err("unknown doubao endpoint"));
    }

    fn summarize<F: Fn(&UsageEvent) -> String>(events: &[UsageEvent], key: F) -> serde_json::Value {
        use std::collections::BTreeMap;
        let mut m: BTreeMap<String, serde_json::Value> = BTreeMap::new();
        for e in events {
            let k = if key(e).is_empty() { "(internal)".into() } else { key(e) };
            let entry = m.entry(k).or_insert_with(|| serde_json::json!({"requests":0,"tokens":0,"errors":0}));
            entry["requests"] = serde_json::json!(entry["requests"].as_u64().unwrap_or(0) + 1);
            entry["tokens"] = serde_json::json!(entry["tokens"].as_u64().unwrap_or(0) + e.tokens_in + e.tokens_out);
            if !e.success { entry["errors"] = serde_json::json!(entry["errors"].as_u64().unwrap_or(0) + 1); }
        }
        serde_json::Value::Object(m.into_iter().collect())
    }
}

/// 模型目录抓取：GET /v3/config，解析 data.models 里的 id 与倍率。
mod catalog {
    use crate::accounts::Account;
    use crate::config::Settings;
    use crate::store::CatalogModel;
    use std::time::Duration;

    pub fn fetch_catalog(a: &Account, settings: &Settings) -> Option<Vec<CatalogModel>> {
        let host = if a.region == "global" { &settings.upstream.global_base } else { &settings.upstream.cn_base };
        let url = format!("{}/v3/config", host);
        // 用 CLI channel 读目录：实测 CLI UA 的 agents[cli].models 正好 17 个，
        // 且 credits 倍率是结算价；app channel 会多出 fast/balanced/deep 三个别名。
        let ua = "CLI/2.63.2 CodeBuddy/2.63.2";
        let txt = ureq::get(&url)
            .set("Authorization", &format!("Bearer {}", a.access_token))
            .set("User-Agent", ua)
            .set("X-User-Id", if a.uid.is_empty() { "0" } else { &a.uid })
            .set("X-Requested-With", "XMLHttpRequest")
            .timeout(Duration::from_millis(30_000))
            .call().ok()?.into_string().ok()?;
        let v: serde_json::Value = serde_json::from_str(&txt).ok()?;
        let data = v.get("data")?;

        // 1) CLI agent 的白名单（实测 /v3/config 的 data.agents[] 中 name="cli" 的 models，正好 17 个）
        let cli_ids: Vec<String> = data.get("agents").and_then(|x| x.as_array())
            .and_then(|agents| agents.iter().find(|a| a.get("name").and_then(|n| n.as_str()) == Some("cli")))
            .and_then(|a| a.get("models")).and_then(|x| x.as_array())
            .map(|arr| arr.iter().filter_map(|m| m.as_str().map(|s| s.to_string())).collect())
            .unwrap_or_default();

        // 2) data.models[] 里带 credits 倍率串的完整条目，建 id -> 模型 映射
        let mut by_id: std::collections::HashMap<String, serde_json::Value> = std::collections::HashMap::new();
        if let Some(arr) = data.get("models").and_then(|x| x.as_array()) {
            for m in arr {
                if let Some(id) = m.get("id").and_then(|x| x.as_str()) {
                    by_id.insert(id.to_string(), m.clone());
                }
            }
        }

        // 3) 优先按 CLI 白名单顺序输出 17 个；白名单为空时退化为全部 models（兼容上游改版）
        let ordered: Vec<(String, serde_json::Value)> = if !cli_ids.is_empty() {
            cli_ids.iter().filter_map(|id| by_id.get(id).cloned().map(|m| (id.clone(), m))).collect()
        } else {
            by_id.into_iter().collect()
        };

        let mut models: Vec<CatalogModel> = ordered.into_iter().map(|(id, m)| {
            // 上游倍率是字符串："x0.29 credits" / "x0.00 credits" / "x1.62 credits"
            let mult = m.get("credits").and_then(|x| x.as_str())
                .and_then(parse_credits)
                .or_else(|| m.get("creditMultiplier").and_then(|x| x.as_f64()))
                .unwrap_or(0.0);
            let tiers: Vec<String> = m.get("reasoning").and_then(|r| {
                r.get("supportedEfforts").and_then(|x| x.as_array())
                    .or_else(|| r.get("effort").and_then(|x| x.as_array()))
                    .or_else(|| r.get("efforts").and_then(|x| x.as_array()))
            }).map(|a| a.iter().filter_map(|t| t.as_str().map(|s| s.to_string())).collect()).unwrap_or_default();
            let promos = data.get("modelPromotions").and_then(|x| x.as_array())
                .map(|arr| arr.iter().filter(|p| p.get("modelIds").and_then(|m| m.as_array())
                    .map(|ids| ids.iter().any(|i| i.as_str() == Some(id.as_str()))).unwrap_or(false))
                    .cloned().collect()).unwrap_or_default();
            let disabled_mm = m.get("disabledMultimodal").and_then(|x| x.as_bool()).unwrap_or(false);
            CatalogModel {
                id, provider: "workbuddy".into(), credit_multiplier: mult,
                supports_images: !disabled_mm && m.get("supportsImages").and_then(|x| x.as_bool()).unwrap_or(false),
                tiers, promos, region: String::new(),
            }
        }).collect();
        if models.is_empty() { return None; }
        Some(models)
    }

    /// 解析上游 credits 字符串 "x0.29 credits" -> 0.29（解析不出返回 None，不虚构倍率）
    fn parse_credits(s: &str) -> Option<f64> {
        let lower = s.to_ascii_lowercase();
        let bytes = lower.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'x' && i + 1 < bytes.len() && (bytes[i+1].is_ascii_digit() || bytes[i+1] == b'.') {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b'.') { end += 1; }
                if let Ok(v) = lower[start..end].parse::<f64>() {
                    if v >= 0.0 { return Some(v); }
                }
                i = end;
            } else { i += 1; }
        }
        None
    }
}

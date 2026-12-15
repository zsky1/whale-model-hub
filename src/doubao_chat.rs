//! 豆包对话链路：请求体构造、私有流解析、输出 OpenAI 兼容 SSE。
//!
//! 豆包的上游响应不是标准 SSE：每个帧是 `id:` / `event:` / `data:` 三行再加空行，
//! 只认 `data:` 的通用解析器会把正文全部丢掉，所以这里自己按块切分。
//!
//! 对外只产出标准 OpenAI chat.completion.chunk，后续三种协议的转换完全复用
//! WorkBuddy 通道已有的 protocols 层，两条通道在客户端看来没有区别。

use crate::config::Settings;
use crate::doubao::{DoubaoPool, MODEL_PREFIX};
use crate::doubao_api;
use crate::doubao_auth;
use serde_json::{json, Value};
use std::io::Read;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CHAT_PATH: &str = "/chat/completion";
/// 豆包对请求体有 256 KiB 的硬上限，预留信封空间后按 200 KB 截断历史。
const PROMPT_BUDGET_BYTES: usize = 200_000;

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

fn uuid4() -> String {
    use rand::Rng;
    let mut b = [0u8; 16];
    rand::thread_rng().fill(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

/// 把 content（字符串或块数组）压平成纯文本。
fn flatten_content(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => {
            let mut parts = Vec::new();
            for it in items {
                if let Some(s) = it.as_str() {
                    parts.push(s.to_string());
                } else if let Some(t) = it.get("text").and_then(|x| x.as_str()) {
                    parts.push(t.to_string());
                } else if let Some(t) = it.get("content").and_then(|x| x.as_str()) {
                    parts.push(t.to_string());
                }
            }
            parts.join("\n")
        }
        _ => String::new(),
    }
}

/// 按参考实现拼接：user 原样，其它角色加 `[role]` 前缀，轮次之间空行分隔。
pub fn build_prompt(messages: &Value) -> String {
    let Some(arr) = messages.as_array() else { return String::new() };
    let mut turns: Vec<String> = Vec::new();
    for m in arr {
        let role = m.get("role").and_then(|x| x.as_str()).unwrap_or("user");
        let text = flatten_content(m.get("content"));
        if text.is_empty() {
            continue;
        }
        if role == "user" {
            turns.push(text);
        } else if role == "tool" {
            let name = m.get("name").and_then(|x| x.as_str()).unwrap_or("tool");
            turns.push(format!("[tool result: {}] {}", name, text));
        } else {
            turns.push(format!("[{}] {}", role, text));
        }
    }
    let joined = turns.join("\n\n");
    // 超长历史从最旧处截断，但一定保住最后一轮提问
    if joined.len() > PROMPT_BUDGET_BYTES {
        let mut start = joined.len() - PROMPT_BUDGET_BYTES;
        while start < joined.len() && !joined.is_char_boundary(start) {
            start += 1;
        }
        return format!("[较早的对话已截断]\n\n{}", &joined[start..]);
    }
    joined
}

/// 构造豆包对话请求体（agent_mode=2 普通对话，mode_id=1）。
pub fn build_chat_body(prompt: &str, model_key: &str, reasoning: u8) -> Value {
    let local_message_id = uuid4();
    let level = reasoning.clamp(1, 5);
    json!({
        "messages": [{
            "local_message_id": local_message_id,
            "message_status": 0,
            "content_block": [{
                "block_type": 10000,
                "block_id": uuid4(),
                "parent_id": "",
                "meta_info": [],
                "append_fields": [],
                "content": {
                    "text_block": { "text": prompt, "icon_url": "", "icon_url_dark": "", "summary": "" },
                    "pc_event_block": ""
                }
            }]
        }],
        "option": {
            "send_message_scene": "",
            "create_time_ms": now_ms(),
            "collect_id": "",
            "is_audio": false,
            "answer_with_suggest": false,
            "agent_mode": 2,
            "tts_switch": false,
            "need_deep_think": 0,
            "click_clear_context": false,
            "from_suggest": false,
            "is_regen": false,
            "is_replace": false,
            "is_from_click_option": false,
            "is_from_click_softlink": false,
            "disable_sse_cache": false,
            "select_text_action": "",
            "is_select_text": false,
            "resend_for_regen": false,
            "scene_type": 0,
            "unique_key": uuid4(),
            "start_seq": 0,
            "need_create_conversation": true,
            "conversation_init_option": { "need_ack_conversation": true },
            "conversation_init_ext": {
                "model_item_key": model_key,
                "reasoning_effort": level.to_string(),
                "mode_id": "1"
            },
            "regen_query_id": [],
            "edit_query_id": [],
            "regen_instruction": "",
            "no_replace_for_regen": false,
            "message_from": 0,
            "shared_app_name": "",
            "shared_app_id": "",
            "sse_recv_event_options": { "support_chunk_delta": true },
            "support_lazy_fetch_stream": true,
            "is_ai_playground": false,
            "is_old_user": true,
            "general_task_param": { "server_do_compare": true },
            "recovery_option": {
                "is_recovery": false,
                "req_create_time_sec": now_ms() / 1000,
                "append_sse_event_scene": 0
            },
            "message_storage_type": 0,
            "related_deleted_message_ids": {},
            "connector_info_list": [],
            "model_config": {
                "model_item_key": model_key,
                "model_extra_params": {},
                "reasoning_effort": level
            },
            "aggregate_params": {
                "mention_skill_list": "[]",
                "mention_plugin_list": "[]",
                "mention_ext": "[{}]",
                "conversation_mode": "",
                "mode_id": "1",
                "model_item_key": model_key,
                "agent_mode": "2",
                "reasoning_effort": level.to_string(),
                "provider_id": ""
            }
        }
    })
}

/// 从一帧 data JSON 里取出正文增量。
///
/// 正文固定在 `content_block[].content.text_block.text`。这里只认这个路径，
/// 避免把思考块、标题、建议问句混进回答。
fn text_of_frame(v: &Value) -> String {
    let mut out = String::new();
    fn walk(node: &Value, out: &mut String) {
        match node {
            Value::Array(arr) => {
                for it in arr {
                    walk(it, out);
                }
            }
            Value::Object(map) => {
                if let Some(blocks) = map.get("content_block").and_then(|x| x.as_array()) {
                    for b in blocks {
                        let bt = b.get("block_type").and_then(|x| x.as_i64()).unwrap_or(0);
                        // 10000 = 普通文本块；其余（思考、创作）不进入正文
                        if bt != 0 && bt != 10000 {
                            continue;
                        }
                        if let Some(t) = b.pointer("/content/text_block/text").and_then(|x| x.as_str()) {
                            out.push_str(t);
                        }
                    }
                }
                for (k, v) in map {
                    if k == "content_block" {
                        continue;
                    }
                    if v.is_object() || v.is_array() {
                        walk(v, out);
                    }
                }
            }
            _ => {}
        }
    }
    walk(v, &mut out);
    out
}

/// 按空行切出完整帧，返回帧列表并把已消费部分从缓冲里移除。
fn split_frames(buf: &mut String) -> Vec<String> {
    let mut frames = Vec::new();
    loop {
        // CRLF 与 LF 两种分隔都要认，取最早出现的那个
        let crlf = buf.find("\r\n\r\n").map(|i| (i, 4usize));
        let lf = buf.find("\n\n").map(|i| (i, 2usize));
        let (idx, sep) = match (crlf, lf) {
            (Some(a), Some(b)) => if a.0 <= b.0 { a } else { b },
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => break,
        };
        let block = buf[..idx].to_string();
        buf.drain(..idx + sep);
        if !block.trim().is_empty() {
            frames.push(block);
        }
    }
    frames
}

/// 取出一帧里的所有 `data:` 载荷。
fn frame_payloads(block: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in block.split('\n') {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("data:") {
            out.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        }
    }
    out
}

/// 一次对话的结果。
pub struct DoubaoChatResult {
    /// 标准 OpenAI SSE 全文，供非流式/其它协议转换复用
    pub body: String,
    pub account: String,
    pub first_byte_ms: u64,
    pub events: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fail {
    /// 710022004 风控验证：账号级，需冷却
    Risk,
    /// 会话 Cookie 失效
    SessionDead,
    /// 额度/频率限制
    Rate,
    /// 其他（协议、参数、5xx）
    Other,
}

impl Fail {
    fn name(self) -> &'static str {
        match self {
            Fail::Risk => "risk_challenge",
            Fail::SessionDead => "session_dead",
            Fail::Rate => "rate_limited",
            Fail::Other => "upstream_error",
        }
    }
    /// 换号是否有意义
    fn failover(self) -> bool {
        matches!(self, Fail::Risk | Fail::SessionDead | Fail::Rate)
    }
}

fn classify(status: u16, text: &str) -> Fail {
    if text.contains("710022004") || text.contains("rate limited") && text.contains("verify") {
        return Fail::Risk;
    }
    if status == 401 || status == 403 {
        return Fail::SessionDead;
    }
    if status == 429 || text.contains("710020202") && text.contains("frequency") {
        return Fail::Rate;
    }
    Fail::Other
}

fn sse_chunk(id: &str, model: &str, created: u64, delta: &Value, finish: Option<&str>) -> String {
    let payload = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish,
        }]
    });
    format!("data: {}\n\n", payload)
}

/// 豆包账号状态回写事件。IO 在锁外完成后，由调用方在短锁内应用。
pub enum DoubaoReport {
    Success(String),
    Failure(String, String, u64),
    SessionDead(String, String),
}

/// 豆包对话主入口（无锁快照版）：候选账号由调用方在短锁内 clone，
/// 本函数全程不碰账号池锁，网络 IO 完成后通过 report 回写状态。
pub fn chat_with_failover_snapshot(
    candidates: Vec<crate::doubao::DoubaoAccount>,
    body_json: &str,
    settings: &Settings,
    mut stream_out: Option<&mut crate::upstream::ChunkSink<'_>>,
    report: &mut dyn FnMut(DoubaoReport),
) -> Result<DoubaoChatResult, String> {
    let v: Value = serde_json::from_str(body_json).map_err(|_| "invalid json")?;
    let public_model = v.get("model").and_then(|x| x.as_str()).unwrap_or("");
    let model_key = public_model.strip_prefix(MODEL_PREFIX).unwrap_or(public_model).to_string();
    if model_key.is_empty() {
        return Err("豆包请求缺少 model".into());
    }
    let prompt = build_prompt(v.get("messages").unwrap_or(&Value::Null));
    if prompt.trim().is_empty() {
        return Err("豆包请求没有可发送的文本内容".into());
    }
    let reasoning = v.get("reasoning_effort").and_then(|x| x.as_u64()).unwrap_or(4) as u8;

    if candidates.is_empty() {
        return Err("豆包账号池没有可用账号（未登录或全部冷却）".into());
    }

    let mut events: Vec<String> = Vec::new();
    let mut last_error = String::new();

    for (i, account) in candidates.iter().enumerate() {
        if i > 0 && settings.doubao.gap_ms > 0 {
            std::thread::sleep(Duration::from_millis(settings.doubao.gap_ms));
        }
        let Some(session) = doubao_auth::load_session(&account.id) else {
            report(DoubaoReport::SessionDead(account.id.clone(), "会话文件缺失或无法解密".into()));
            events.push(format!("账号 {} 需要重新登录", account.nickname));
            continue;
        };
        if !session.has_session() {
            report(DoubaoReport::SessionDead(account.id.clone(), "缺少 sessionid，Cookie 已失效".into()));
            events.push(format!("账号 {} 缺少 sessionid，需要重新登录", account.nickname));
            continue;
        }

        events.push(format!("尝试豆包账号 {} ({}/{})", account.nickname, i + 1, candidates.len()));
        let url = doubao_api::build_url(CHAT_PATH, &session);
        let body = build_chat_body(&prompt, &model_key, reasoning).to_string();
        let req = doubao_api::apply_headers(ureq::post(&url), &session, true);
        let started = Instant::now();

        let resp = match req
            .timeout(Duration::from_millis(settings.doubao.request_timeout_ms))
            .send_string(&body)
        {
            Ok(r) => r,
            Err(ureq::Error::Status(status, r)) => {
                let mut text = String::new();
                let _ = r.into_reader().take(4096).read_to_string(&mut text);
                let kind = classify(status, &text);
                let cooldown = match kind {
                    Fail::Risk => settings.doubao.risk_cooldown_ms,
                    Fail::SessionDead => 0,
                    Fail::Rate => settings.doubao.risk_cooldown_ms / 2,
                    Fail::Other => 0,
                };
                if kind == Fail::SessionDead {
                    report(DoubaoReport::SessionDead(account.id.clone(), "会话已失效，请重新登录".into()));
                } else {
                    report(DoubaoReport::Failure(account.id.clone(), format!("{} {}", kind.name(), status), cooldown));
                }
                events.push(format!("账号 {} 失败：{} ({})", account.nickname, kind.name(), status));
                last_error = format!("{} ({}) {}", kind.name(), status, text.chars().take(160).collect::<String>());
                if !kind.failover() {
                    events.push("该错误换号无意义，停止".into());
                    return Err(last_error);
                }
                continue;
            }
            Err(e) => {
                report(DoubaoReport::Failure(account.id.clone(), format!("network {}", e), 0));
                events.push(format!("账号 {} 网络错误：{}", account.nickname, e));
                last_error = format!("network {}", e);
                continue;
            }
        };

        // 逐帧解析：边收边发，首字即达
        let chunk_id = format!("chatcmpl-doubao-{}", &uuid4()[..8]);
        let created = now_ms() / 1000;
        let mut reader = resp.into_reader();
        let mut buf = [0u8; 8192];
        let mut pending = String::new();
        let mut raw = Vec::new();
        let mut emitted = String::new();
        let mut sse = String::new();
        let mut first_byte_ms = 0u64;

        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => {
                    events.push(format!("账号 {} 流中断：{}", account.nickname, e));
                    break;
                }
            };
            if first_byte_ms == 0 {
                first_byte_ms = started.elapsed().as_millis() as u64;
            }
            raw.extend_from_slice(&buf[..n]);
            pending.push_str(&String::from_utf8_lossy(&buf[..n]));

            for frame in split_frames(&mut pending) {
                for payload in frame_payloads(&frame) {
                    if payload == "[DONE]" {
                        continue;
                    }
                    let Ok(v) = serde_json::from_str::<Value>(&payload) else { continue };
                    let full = text_of_frame(&v);
                    if full.is_empty() {
                        continue;
                    }
                    // 兼容「全量覆盖」与「增量追加」两种上游形态
                    let delta = if full.starts_with(&emitted) {
                        full[emitted.len()..].to_string()
                    } else if emitted.ends_with(&full) {
                        String::new()
                    } else {
                        full.clone()
                    };
                    if delta.is_empty() {
                        continue;
                    }
                    emitted.push_str(&delta);
                    let piece = sse_chunk(&chunk_id, public_model, created, &json!({ "content": delta }), None);
                    sse.push_str(&piece);
                    if let Some(sink) = stream_out.as_deref_mut() {
                        let _ = sink(piece.as_bytes());
                    }
                }
            }
        }

        if emitted.is_empty() {
            let text = String::from_utf8_lossy(&raw).chars().take(300).collect::<String>();
            let kind = classify(200, &text);
            report(DoubaoReport::Failure(account.id.clone(), "空响应".into(), settings.doubao.risk_cooldown_ms));
            events.push(format!("账号 {} 返回空内容", account.nickname));
            last_error = format!("豆包返回空内容：{}", text);
            if !kind.failover() {
                return Err(last_error);
            }
            continue;
        }

        // 收尾帧
        let tail = sse_chunk(&chunk_id, public_model, created, &json!({}), Some("stop"));
        sse.push_str(&tail);
        sse.push_str("data: [DONE]\n\n");
        if let Some(sink) = stream_out.as_deref_mut() {
            let _ = sink(tail.as_bytes());
            let _ = sink(b"data: [DONE]\n\n");
        }

        report(DoubaoReport::Success(account.id.clone()));
        events.push(format!("账号 {} 命中（首字 {}ms）", account.nickname, first_byte_ms));
        return Ok(DoubaoChatResult {
            body: sse,
            account: account.nickname.clone(),
            first_byte_ms,
            events,
        });
    }

    if last_error.is_empty() {
        last_error = "没有可用豆包账号".into();
    }
    Err(format!("所有豆包账号均不可用：{}", last_error))
}

/// 原签名包装：短锁内取账号快照，IO 全程不持锁，结束时在短锁内回写状态。
pub fn chat_with_failover(
    pool: &mut DoubaoPool,
    body_json: &str,
    settings: &Settings,
    stream_out: Option<&mut crate::upstream::ChunkSink<'_>>,
) -> Result<DoubaoChatResult, String> {
    let candidates = pool.ranked();
    chat_with_failover_snapshot(candidates, body_json, settings, stream_out, &mut |ev| {
        match ev {
            DoubaoReport::Success(id) => pool.record_success(&id),
            DoubaoReport::Failure(id, msg, ms) => pool.record_failure(&id, &msg, ms),
            DoubaoReport::SessionDead(id, reason) => pool.mark_session_dead(&id, &reason),
        }
    })
}

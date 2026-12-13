//! 协议适配层：OpenAI Chat Completions / Anthropic Messages / OpenAI Responses 三协议互转。
//! 入站统一归一为 OpenAI 形态转发上游；出站把 OpenAI SSE 转回请求方协议。
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol { Chat, Anthropic, Responses }

/// Anthropic Messages -> OpenAI Chat
pub fn anthropic_to_openai(v: &Value) -> Value {
    let mut messages = Vec::new();
    if let Some(sys) = v.get("system") {
        let text = match sys {
            Value::Array(a) => a.iter().filter_map(|x| x.get("text").and_then(|t| t.as_str())).collect::<Vec<_>>().join("\n"),
            Value::String(s) => s.clone(),
            _ => String::new(),
        };
        if !text.is_empty() { messages.push(json!({"role":"system","content":text})); }
    }
    if let Some(arr) = v.get("messages").and_then(|m| m.as_array()) {
        for m in arr {
            let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("user");
            // content 可能是字符串或 [{type:text,text:...},{type:image,...}] 块
            let (text, images) = content_blocks(m.get("content"));
            let content = if images.is_empty() {
                Value::String(text)
            } else {
                let mut parts = vec![json!({"type":"text","text":text})];
                for img in images { parts.push(img); }
                Value::Array(parts)
            };
            messages.push(json!({"role":role,"content":content}));
        }
    }
    let mut out = json!({
        "model": v.get("model").and_then(|m| m.as_str()).unwrap_or(""),
        "messages": messages,
        "max_tokens": v.get("max_tokens").and_then(|m| m.as_u64()).unwrap_or(4096),
    });
    // tools 透传（Anthropic 的 tools 结构与 OpenAI 近似的 name/description/input_schema）
    if let Some(tools) = v.get("tools").and_then(|t| t.as_array()) {
        let converted: Vec<Value> = tools.iter().map(|t| {
            let schema = t.get("input_schema").cloned().unwrap_or_else(|| json!({"type":"object","properties":{}}));
            json!({"type":"function","function":{
                "name": t.get("name").and_then(|x| x.as_str()).unwrap_or("tool"),
                "description": t.get("description").and_then(|x| x.as_str()).unwrap_or(""),
                "parameters": schema,
            }})
        }).collect();
        out["tools"] = Value::Array(converted);
    }
    out
}

/// Responses API -> OpenAI Chat
pub fn responses_to_openai(v: &Value) -> Value {
    let mut messages = Vec::new();
    if let Some(inst) = v.get("instructions").and_then(|s| s.as_str()) {
        messages.push(json!({"role":"system","content":inst}));
    }
    match v.get("input") {
        Some(Value::String(s)) => messages.push(json!({"role":"user","content":s})),
        Some(Value::Array(a)) => for item in a {
            let role = item.get("role").and_then(|r| r.as_str()).unwrap_or("user");
            let content = match item.get("content") {
                Some(Value::String(s)) => Value::String(s.clone()),
                Some(c) => c.clone(),
                None => Value::String(item.get("text").and_then(|t| t.as_str()).unwrap_or("").to_string()),
            };
            messages.push(json!({"role":role,"content":content}));
        },
        _ => {}
    }
    let mut out = json!({
        "model": v.get("model").and_then(|m| m.as_str()).unwrap_or(""),
        "messages": messages,
        "max_tokens": v.get("max_output_tokens").and_then(|m| m.as_u64()).unwrap_or(4096),
    });
    if let Some(tools) = v.get("tools").and_then(|t| t.as_array()) {
        let converted: Vec<Value> = tools.iter().filter_map(|t| {
            if t.get("type").and_then(|x| x.as_str()) != Some("function") { return None; }
            Some(json!({"type":"function","function":{
                "name": t.get("name").and_then(|x| x.as_str()).unwrap_or("tool"),
                "description": t.get("description").and_then(|x| x.as_str()).unwrap_or(""),
                "parameters": t.get("parameters").cloned().unwrap_or_else(|| json!({"type":"object"})),
            }}))
        }).collect();
        out["tools"] = Value::Array(converted);
    }
    out
}

/// 解析 content：返回(纯文本, 图片部分数组)。图片支持 data URL 与 http URL。
fn content_blocks(content: Option<&Value>) -> (String, Vec<Value>) {
    let mut text = String::new();
    let mut images = Vec::new();
    match content {
        Some(Value::String(s)) => text = s.clone(),
        Some(Value::Array(a)) => for b in a {
            let ty = b.get("type").and_then(|t| t.as_str()).unwrap_or("text");
            if ty == "text" { text.push_str(b.get("text").and_then(|t| t.as_str()).unwrap_or("")); }
            else if ty == "image" || ty == "image_url" {
                let url = b.get("source").and_then(|s| match s {
                    Value::Object(_) => s.get("data").and_then(|d| d.as_str()).map(|d| {
                        let media = s.get("media_type").and_then(|m| m.as_str()).unwrap_or("image/png");
                        format!("data:{};base64,{}", media, d)
                    }),
                    _ => s.as_str().map(|x| x.to_string()),
                }).or_else(|| b.get("url").and_then(|u| u.as_str()).map(|x| x.to_string()))
                  .or_else(|| b.get("image_url").and_then(|i| i.get("url")).and_then(|u| u.as_str()).map(|x| x.to_string()));
                if let Some(u) = url { images.push(json!({"type":"image_url","image_url":{"url":u}})); }
            }
        },
        _ => {}
    }
    (text, images)
}

/// 内容是否"实质为空"：null / 缺失 / 空串（含纯空白）/ 空数组 / 只有空 text 块的数组。
fn content_is_empty(c: Option<&Value>) -> bool {
    match c {
        None => true,
        Some(Value::Null) => true,
        Some(Value::String(s)) => s.trim().is_empty(),
        Some(Value::Array(a)) => {
            if a.is_empty() { return true; }
            // 全部是空 text 块也视为空
            a.iter().all(|b| {
                b.get("type").and_then(|t| t.as_str()).unwrap_or("text") == "text"
                    && b.get("text").and_then(|t| t.as_str()).map(|s| s.trim().is_empty()).unwrap_or(true)
            })
        }
        _ => false,
    }
}

/// 清洗对话历史，避免上游 11151 "a message has empty content"。
///
/// 上游（WorkBuddy/Copilot）要求每条 message 的 content 非空；而 OpenAI 客户端
/// （含 WorkBuddy 自身在多轮工具调用时）会发出 content 为空的 assistant 消息——
/// 典型是只有 tool_calls / reasoning_content 而正文 content="" 的消息。
/// 这些消息在 OpenAI 规范里合法，但上游 gate 直接 400 拒绝。
///
/// 处理策略（不伪造业务内容，只做协议层规范化）：
///  - 有 tool_calls / reasoning_content / tool_call_id 的消息：把空 content 补成一个空格，
///    保留调用链结构（上游只校验非空）。
///  - 完全空的普通消息（无工具链）：丢弃，不影响对话语义。
///  - 保留首条 system：即使为空也补占位，ensure_system_head 依赖它存在。
fn sanitize_messages(v: &mut Value) {
    let Some(obj) = v.as_object_mut() else { return };
    let Some(arr) = obj.get_mut("messages").and_then(|m| m.as_array_mut()) else { return };
    let original = arr.len();
    let mut kept: Vec<Value> = Vec::with_capacity(original);
    let mut padded = 0usize;
    let mut dropped = 0usize;
    for (idx, m) in arr.iter().enumerate() {
        let mut msg = m.clone();
        let empty = content_is_empty(msg.get("content"));
        if !empty { kept.push(msg); continue; }

        let has_tools = msg.get("tool_calls").and_then(|t| t.as_array()).map(|a| !a.is_empty()).unwrap_or(false)
            || msg.get("tool_call_id").and_then(|t| t.as_str()).map(|s| !s.is_empty()).unwrap_or(false)
            || msg.get("reasoning_content").and_then(|r| r.as_str()).map(|s| !s.trim().is_empty()).unwrap_or(false)
            || msg.get("function_call").is_some();
        // system 必须保留在首位；其余空消息可安全丢弃
        let is_system = idx == 0 && msg.get("role").and_then(|r| r.as_str())
            .map(|r| r.trim().eq_ignore_ascii_case("system")).unwrap_or(false);
        if has_tools || is_system {
            if let Some(o) = msg.as_object_mut() { o.insert("content".into(), Value::String(" ".into())); }
            padded += 1;
            kept.push(msg);
        } else {
            dropped += 1;
        }
    }
    if dropped > 0 || padded > 0 {
        crate::logging::info("protocol", &format!("sanitize messages: {} -> {} (padded {} empty tool/system, dropped {} empty)", original, kept.len(), padded, dropped));
    }
    *arr = kept;
}

/// 归一化：剥掉 workbuddy/ 前缀，清洗空 content 消息，强制 stream。
/// system 头注入由上游层 ensure_system_head 负责。
pub fn normalize(mut v: Value, proto: Protocol) -> Value {
    if proto == Protocol::Anthropic { v = anthropic_to_openai(&v); }
    else if proto == Protocol::Responses { v = responses_to_openai(&v); }
    if let Some(obj) = v.as_object_mut() {
        if let Some(m) = obj.get("model").and_then(|m| m.as_str()) {
            let bare = m.strip_prefix("workbuddy/").or_else(|| m.strip_prefix("buddy/")).unwrap_or(m);
            obj.insert("model".into(), Value::String(bare.into()));
        }
    }
    // 关键：转发前清洗空 content，避免上游 11151 拒绝整批请求
    sanitize_messages(&mut v);
    v
}

/// 从 OpenAI SSE 帧中提取所有 delta 文本与 tool_calls 增量。
struct Delta { text: String, tool_calls: Vec<Value>, finish: Option<String>, usage: Option<Value> }
fn parse_frame(data: &str) -> Option<Delta> {
    let j: Value = serde_json::from_str(data).ok()?;
    let choice = j.get("choices").and_then(|c| c.as_array()).and_then(|a| a.first());
    let text = choice.and_then(|c| c.get("delta")).and_then(|d| d.get("content")).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let mut tool_calls = Vec::new();
    if let Some(tcs) = choice.and_then(|c| c.get("delta")).and_then(|d| d.get("tool_calls")).and_then(|t| t.as_array()) {
        for tc in tcs { tool_calls.push(tc.clone()); }
    }
    let finish = choice.and_then(|c| c.get("finish_reason")).and_then(|f| f.as_str()).map(|s| s.to_string());
    let usage = j.get("usage").cloned();
    Some(Delta { text, tool_calls, finish, usage })
}

/// OpenAI SSE -> Anthropic SSE。
/// 支持 message_start / content_block_start / text_delta / tool_use / message_delta / message_stop。
pub fn openai_to_anthropic_sse(sse: &str) -> String {
    let mut out = String::new();
    let mut started = false;
    let mut block_index = 0usize;
    let mut usage_out: Option<Value> = None;
    for frame in sse.split("\n\n") {
        let data = frame.lines().find(|l| l.starts_with("data:")).map(|l| l[5..].trim()).unwrap_or("");
        if data == "[DONE]" {
            if started {
                out.push_str("event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n");
                let u = usage_out.clone().unwrap_or_else(|| json!({"input_tokens":0,"output_tokens":0}));
                out.push_str(&format!("event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{}}}\n\n", u));
                out.push_str("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n");
            }
            continue;
        }
        if data.is_empty() { continue; }
        let Some(d) = parse_frame(data) else { continue };
        if let Some(u) = d.usage { usage_out = Some(u); }
        if !started {
            started = true;
            out.push_str("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_whale\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"whale\",\"stop_reason\":null,\"usage\":{\"input_tokens\":0,\"output_tokens\":0}}}\n\n");
            out.push_str("event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n");
        }
        if !d.text.is_empty() {
            out.push_str(&format!("event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":{}}}}}\n\n", serde_json::to_string(&d.text).unwrap()));
        }
        for tc in &d.tool_calls {
            let idx = tc.get("index").and_then(|x| x.as_u64()).unwrap_or(0) as usize + 1;
            let id = tc.get("id").and_then(|x| x.as_str()).unwrap_or("");
            let name = tc.get("function").and_then(|f| f.get("name")).and_then(|n| n.as_str()).unwrap_or("");
            let args = tc.get("function").and_then(|f| f.get("arguments")).and_then(|a| a.as_str()).unwrap_or("");
            if !id.is_empty() && !name.is_empty() {
                out.push_str(&format!("event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":{},\"content_block\":{{\"type\":\"tool_use\",\"id\":\"{}\",\"name\":\"{}\",\"input\":{{}}}}}}\n\n", idx, id, name));
                block_index = idx;
            }
            if !args.is_empty() {
                out.push_str(&format!("event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":{},\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":{}}}}}\n\n", idx, serde_json::to_string(args).unwrap()));
            }
        }
    }
    if started && block_index > 0 {
        out.push_str(&format!("event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":{}}}\n\n", block_index));
    }
    out
}

/// OpenAI SSE -> Responses SSE。
pub fn openai_to_responses_sse(sse: &str) -> String {
    let mut out = String::new();
    let mut seq = 0u32;
    for frame in sse.split("\n\n") {
        let data = frame.lines().find(|l| l.starts_with("data:")).map(|l| l[5..].trim()).unwrap_or("");
        if data.is_empty() { continue; }
        if data == "[DONE]" {
            out.push_str(&format!("event: response.completed\ndata: {{\"type\":\"response.completed\",\"sequence_number\":{},\"response\":{{\"id\":\"resp_whale\",\"status\":\"completed\"}}}}\n\n", seq));
            seq += 1;
            continue;
        }
        let Some(d) = parse_frame(data) else { continue };
        if !d.text.is_empty() {
            out.push_str(&format!("event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"sequence_number\":{},\"item_id\":\"msg_whale\",\"delta\":{}}}\n\n", seq, serde_json::to_string(&d.text).unwrap()));
            seq += 1;
        }
        for tc in &d.tool_calls {
            out.push_str(&format!("event: response.output_item.added\ndata: {{\"type\":\"response.output_item.added\",\"sequence_number\":{},\"item\":{{\"type\":\"function_call\",\"name\":\"{}\"}}}}\n\n",
                seq, tc.get("function").and_then(|f| f.get("name")).and_then(|n| n.as_str()).unwrap_or("")));
            seq += 1;
        }
    }
    out
}

/// OpenAI SSE 全量 -> 非流式 Chat JSON（供 stream:false 的请求）。
pub fn sse_to_chat_json(sse: &str, model: &str) -> Value {
    let mut content = String::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    let mut finish = "stop".to_string();
    let mut usage = json!({"prompt_tokens":0,"completion_tokens":0,"total_tokens":0});
    for frame in sse.split("\n\n") {
        let data = frame.lines().find(|l| l.starts_with("data:")).map(|l| l[5..].trim()).unwrap_or("");
        if data.is_empty() || data == "[DONE]" { continue; }
        let Some(d) = parse_frame(data) else { continue };
        content.push_str(&d.text);
        if let Some(f) = d.finish { finish = f; }
        if let Some(u) = d.usage { usage = u; }
        for tc in d.tool_calls {
            let idx = tc.get("index").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
            while tool_calls.len() <= idx { tool_calls.push(json!({"id":"","type":"function","function":{"name":"","arguments":""}})); }
            let slot = &mut tool_calls[idx];
            if let Some(id) = tc.get("id").and_then(|x| x.as_str()) { if !id.is_empty() { slot["id"] = json!(id); } }
            if let Some(f) = tc.get("function") {
                if let Some(n) = f.get("name").and_then(|x| x.as_str()) { if !n.is_empty() { slot["function"]["name"] = json!(n); } }
                if let Some(a) = f.get("arguments").and_then(|x| x.as_str()) { slot["function"]["arguments"] = json!(format!("{}{}", slot["function"]["arguments"].as_str().unwrap_or(""), a)); }
            }
        }
    }
    let mut msg = json!({"role":"assistant","content":content});
    if !tool_calls.is_empty() { msg["tool_calls"] = Value::Array(tool_calls); }
    json!({
        "id":"chatcmpl-whale","object":"chat.completion","created":0,"model":model,
        "choices":[{"index":0,"message":msg,"finish_reason":finish}],
        "usage": usage,
    })
}

/// OpenAI SSE 全量 -> 非流式 Anthropic Messages JSON。
pub fn sse_to_anthropic_json(sse: &str, model: &str) -> Value {
    let chat = sse_to_chat_json(sse, model);
    let msg = &chat["choices"][0]["message"];
    let text = msg.get("content").and_then(|c| c.as_str()).unwrap_or("");
    json!({
        "id":"msg_whale","type":"message","role":"assistant","model":model,
        "content":[{"type":"text","text":text}],
        "stop_reason":"end_turn","stop_sequence":null,
        "usage":{"input_tokens":0,"output_tokens":0},
    })
}

/// OpenAI SSE 全量 -> 非流式 Responses JSON。
pub fn sse_to_responses_json(sse: &str, model: &str) -> Value {
    let chat = sse_to_chat_json(sse, model);
    let text = chat["choices"][0]["message"].get("content").and_then(|c| c.as_str()).unwrap_or("");
    json!({
        "id":"resp_whale","object":"response","created_at":0,"status":"completed","model":model,
        "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":text,"annotations":[]}]}],
    })
}

/// 标准 Anthropic 错误体。
pub fn anthropic_error(msg: &str) -> Value {
    json!({"type":"error","error":{"type":"api_error","message":msg}})
}

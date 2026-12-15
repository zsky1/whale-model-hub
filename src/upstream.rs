//! 上游调用引擎：直连 WorkBuddy，失败自动换号但保持同一模型。
//! 请求头契约移植自 dsh-connect-workbuddy（CLI UA / 会话三元组 / 设备头 / 风控头）。
use crate::accounts::{self, Account, AccountPool, Kind};
use crate::config::Settings;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CLIENT_UA: &str = "CLI/2.63.2 CodeBuddy/2.63.2";
const PRODUCT_UA: &str = "WorkBuddy/5.8.3 WorkBuddy/5.8.3 CLI/2.161.0";
const APP_VERSION: &str = "5.8.3";
const FALLBACK_SYSTEM: &str = "You are a helpful assistant.";

fn now_secs() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() }

/// 简易 v4 UUID（上游不校验来源，只需格式合法）。
fn uuid4() -> String {
    let b = rand::random::<[u8; 16]>();
    let mut buf = [0u8; 32];
    hex::encode_to_slice(b, &mut buf).unwrap();
    let s = std::str::from_utf8(&buf).unwrap();
    format!("{}-{}-4{}-a{}-{}", &s[0..8], &s[8..12], &s[13..16], &s[17..20], &s[20..32])
}

/// 从请求体不变前缀派生一个 v4 形状的 X-Conversation-ID（前缀亲和键，非密钥）。
fn stable_conversation_id(body: &str) -> String {
    let prefix: String = body.chars().take(256).collect();
    let h = hex::encode(Sha256::digest(prefix.as_bytes()));
    format!("{}-{}-4{}-a{}-{}", &h[0..8], &h[8..12], &h[13..16], &h[17..20], &h[20..32])
}

fn base_of<'a>(a: &Account, s: &'a Settings) -> &'a str {
    if a.region == "global" { &s.upstream.global_base } else { &s.upstream.cn_base }
}

fn origin_of(a: &Account) -> &'static str {
    if a.region == "global" { "https://www.workbuddy.ai" } else { "https://www.codebuddy.cn" }
}

/// 构造 chat 请求头（balanced 档）。
fn chat_headers(a: &Account, settings: &Settings, conv_id: &str) -> Vec<(String, String)> {
    let mut h = vec![
        ("Authorization".into(), format!("Bearer {}", a.access_token)),
        ("Content-Type".into(), "application/json".into()),
        ("Accept".into(), "application/json, text/plain, */*".into()),
        ("X-Requested-With".into(), "XMLHttpRequest".into()),
        ("User-Agent".into(), CLIENT_UA.into()),
        ("Origin".into(), origin_of(a).into()),
        ("Referer".into(), format!("{}/", origin_of(a))),
        // 风控闸门头：官方客户端每个请求都带，缺失是 11128 的常见诱因
        ("X-CodeBuddy-Request".into(), "1".into()),
        ("Accept-Language".into(), "zh-CN,zh;q=0.9,en;q=0.8".into()),
        ("X-Product".into(), "WorkBuddy".into()),
        ("X-Agent-Purpose".into(), "conversation".into()),
        ("X-IDE-Name".into(), "WorkBuddy".into()),
        ("X-IDE-Type".into(), "WorkBuddy".into()),
        ("X-IDE-Version".into(), APP_VERSION.into()),
        ("X-Private-Data".into(), "0".into()),
        // 会话身份三元组：国际网关强制要求，国内也发送保持一致性
        ("X-Conversation-ID".into(), conv_id.into()),
        ("X-Conversation-Request-ID".into(), uuid4()),
        ("X-Conversation-Message-ID".into(), uuid4()),
        ("X-Machine-ID".into(), uuid4()),
        ("X-Session-ID".into(), uuid4()),
        ("X-Root-Request-ID".into(), uuid4()),
    ];
    if settings.features.usage_identity {
        h.push(("User-Agent".into(), PRODUCT_UA.into()));
        h.push(("X-Request-ID".into(), uuid4()));
    }
    if !a.uid.is_empty() { h.push(("X-User-Id".into(), a.uid.clone())); }
    else { h.push(("X-No-User-Id".into(), "1".into())); }
    if !a.enterprise_id.is_empty() { h.push(("X-Enterprise-Id".into(), a.enterprise_id.clone())); }
    else { h.push(("X-No-Enterprise-Id".into(), "1".into())); }
    if !a.domain.is_empty() { h.push(("X-Domain".into(), a.domain.clone())); }
    else { h.push(("X-No-Department-Info".into(), "1".into())); }
    h
}

/// 确保 messages 首条是 system（上游 gate 的必要条件之一）。
/// 就地修改 JSON body 字符串返回。
fn ensure_system_head(v: &mut serde_json::Value) {
    let Some(obj) = v.as_object_mut() else { return };
    let Some(arr) = obj.get_mut("messages").and_then(|m| m.as_array_mut()) else { return };
    if arr.is_empty() { return; }
    let is_sys = arr.first().and_then(|x| x.get("role")).and_then(|r| r.as_str())
        .map(|r| r.trim().eq_ignore_ascii_case("system")).unwrap_or(false);
    if !is_sys {
        arr.insert(0, serde_json::json!({"role":"system","content":FALLBACK_SYSTEM}));
    }
}

pub struct ChatResult {
    pub body: String,
    pub events: Vec<String>,
    pub account: String,
    pub first_byte_ms: u64,
    pub status: u16,
    pub success: bool,
}

/// 流式回调：由网关传入，上游每读到一块 SSE 就推给客户端，实现真流式转发。
pub type ChunkSink<'a> = dyn FnMut(&[u8]) + Send + 'a;

/// 账号状态回写事件。IO 在锁外完成后，由调用方在短锁内应用，避免持锁做网络请求。
#[derive(Debug, Clone)]
pub enum AccountReport {
    Success(String),
    Failure(String, Kind, Option<u64>),
}

/// 从账号池挑出本次调用可用的候选账号快照（纯读，调用方持锁时间仅限本函数）。
pub fn pick_candidates(pool: &AccountPool) -> Vec<Account> {
    let now = now_secs();
    let mut candidates: Vec<Account> = pool.ranked().into_iter()
        .filter(|a| a.expires_at == 0 || a.expires_at >= now)
        .collect();
    if candidates.is_empty() {
        // 全池无可用账号时：若关闭池开关/或全部冷却，退回所有账号直接尝试一次（参考项目语义）
        candidates = pool.accounts.iter().filter(|a| a.expires_at == 0 || a.expires_at >= now).cloned().collect();
    }
    candidates
}

/// 无锁快照版流式调用：候选账号由调用方在短锁内 clone，本函数全程不碰账号池锁，
/// 网络 IO 完成后通过 report 回调把状态变更交还调用方（由其在短锁内落地）。
/// 这样多个请求的上游 IO 可以真正并行，管理接口也不再被长 IO 阻塞。
pub fn chat_with_failover_snapshot(
    candidates: Vec<Account>,
    body_json: &str,
    settings: &Settings,
    mut stream_out: Option<&mut ChunkSink<'_>>,
    report: &mut dyn FnMut(AccountReport),
) -> Result<ChatResult, String> {
    // system 头 + 稳定会话 id
    let mut v: serde_json::Value = serde_json::from_str(body_json).map_err(|_| "invalid json")?;
    ensure_system_head(&mut v);
    // 上游（WorkBuddy/DeepSeek）不支持非流式 chat（code 11101），
    // 因此无论客户端请求 stream=false 与否，对上游一律走流式，
    // 非流式由本网关缓冲 SSE 后转换成 JSON 响应。
    if let Some(obj) = v.as_object_mut() {
        obj.insert("stream".into(), serde_json::json!(true));
    }
    let prepared = v.to_string();
    let conv_id = stable_conversation_id(&prepared);

    if candidates.is_empty() { return Err("没有可用账号（全部过期或冷却中）".into()); }

    let mut events = Vec::new();
    let mut last_error = String::new();

    for (i, account) in candidates.iter().enumerate() {
        if i > 0 && settings.upstream.failover_gap_ms > 0 {
            std::thread::sleep(Duration::from_millis(settings.upstream.failover_gap_ms));
        }
        events.push(format!("尝试账号 {} ({}/{})", account.nickname, i + 1, candidates.len()));

        let url = format!("{}/v2/chat/completions", base_of(account, settings));
        let mut req = ureq::post(&url).timeout(Duration::from_millis(settings.upstream.request_timeout_ms));
        for (k, val) in chat_headers(account, settings, &conv_id) { req = req.set(&k, &val); }

        let started = Instant::now();
        match req.send_string(&prepared) {
            Ok(resp) => {
                let mut reader = resp.into_reader();
                let mut buf = [0u8; 8192];
                let mut all = Vec::new();
                let mut first_byte = 0u64;
                let mut read_err = None;
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if first_byte == 0 { first_byte = started.elapsed().as_millis() as u64; }
                            all.extend_from_slice(&buf[..n]);
                            if let Some(sink) = stream_out.as_deref_mut() { sink(&buf[..n]); }
                        }
                        Err(e) => { read_err = Some(e.to_string()); break; }
                    }
                }
                // 流中途断开不重试（字节已发出，重放会让客户端看到两段拼接的回答）
                if let Some(e) = read_err {
                    events.push(format!("账号 {} 流中断：{}（不换号，字节已发出）", account.nickname, e));
                    return Ok(ChatResult {
                        body: String::from_utf8_lossy(&all).to_string(), events,
                        account: account.nickname.clone(), first_byte_ms: first_byte, status: 200, success: true,
                    });
                }
                report(AccountReport::Success(account.id.clone()));
                events.push(format!("账号 {} 命中（首字 {}ms）", account.nickname, first_byte));
                return Ok(ChatResult {
                    body: String::from_utf8_lossy(&all).to_string(), events,
                    account: account.nickname.clone(), first_byte_ms: first_byte, status: 200, success: true,
                });
            }
            Err(ureq::Error::Status(status, resp)) => {
                let mut text = String::new();
                let _ = resp.into_reader().take(4096).read_to_string(&mut text);
                let kind = accounts::classify(status, &text);
                let reset = accounts::parse_reset_ms(&text);
                report(AccountReport::Failure(account.id.clone(), kind, reset));
                events.push(format!("账号 {} 失败：{} ({})", account.nickname, accounts::kind_name(kind), status));
                last_error = format!("{} ({}) {}", accounts::kind_name(kind), status, &text.chars().take(160).collect::<String>());
                // 诊断：4xx 时把实际转发给上游的 body 与响应落盘，便于精确定位协议兼容问题
                if status >= 400 && status < 500 {
                    let dump = format!("status={}\nresponse={}\n\nREQUEST_BODY:\n{}\n", status, text, prepared);
                    let _ = std::fs::write(crate::config::home().join("last-upstream-error.txt"), dump);
                }
                if !accounts::failover_worthy(kind) {
                    events.push(format!("{} 换号无意义，停止", accounts::kind_name(kind)));
                    return Err(last_error);
                }
            }
            Err(e) => {
                report(AccountReport::Failure(account.id.clone(), Kind::Server, None));
                events.push(format!("账号 {} 网络错误：{}", account.nickname, e));
                last_error = format!("server {}", e);
            }
        }
    }
    Err(format!("所有账号均不可用：{}", last_error))
}

/// 原签名包装：短锁内取账号快照，IO 全程不持锁，结束时在短锁内回写状态。
/// 供管理侧探测（临时单账号池）等不追求高并发的调用点使用，签名保持不变。
pub fn chat_with_failover(
    pool: &mut AccountPool,
    body_json: &str,
    settings: &Settings,
    stream_out: Option<&mut ChunkSink<'_>>,
) -> Result<ChatResult, String> {
    let candidates = pick_candidates(pool);
    let result = chat_with_failover_snapshot(candidates, body_json, settings, stream_out, &mut |ev| {
        match ev {
            AccountReport::Success(id) => pool.record_success(&id),
            AccountReport::Failure(id, kind, reset) => pool.record_failure(&id, kind, reset),
        }
    });
    result
}

// ---------------- 图片生成（POST /v2/images/generations | /edits） ----------------

pub fn image_generate(pool: &mut AccountPool, body: &str, settings: &Settings) -> Result<String, String> {
    let account = pool.ranked().into_iter().next()
        .ok_or_else(|| "没有可用账号".to_string())?;
    image_generate_snapshot(account, body, settings)
}

/// 无锁版生图：账号由调用方在短锁内取好，IO 全程不持锁。
pub fn image_generate_snapshot(account: Account, body: &str, settings: &Settings) -> Result<String, String> {
    let has_image = body.contains("\"image\"");
    let path = if has_image { "/v2/images/edits" } else { "/v2/images/generations" };
    let url = format!("{}{}", base_of(&account, settings), path);
    let mut req = ureq::post(&url).timeout(Duration::from_millis(settings.upstream.request_timeout_ms));
    for (k, v) in chat_headers(&account, settings, &uuid4()) { req = req.set(&k, &v); }
    match req.send_string(body) {
        Ok(resp) => resp.into_string().map_err(|e| e.to_string()),
        Err(ureq::Error::Status(s, r)) => {
            let mut t = String::new(); let _ = r.into_reader().take(2048).read_to_string(&mut t);
            Err(format!("image HTTP {}: {}", s, t.chars().take(200).collect::<String>()))
        }
        Err(e) => Err(e.to_string()),
    }
}

// ---------------- 视频生成（异步任务：提交 + 轮询） ----------------

pub fn video_submit(pool: &mut AccountPool, body: &str, settings: &Settings) -> Result<String, String> {
    let account = pool.ranked().into_iter().next().ok_or_else(|| "没有可用账号".to_string())?;
    video_submit_snapshot(account, body, settings)
}

/// 无锁版视频提交：账号由调用方在短锁内取好，IO 全程不持锁。
pub fn video_submit_snapshot(account: Account, body: &str, settings: &Settings) -> Result<String, String> {
    let url = format!("{}/v2/videos/generations", base_of(&account, settings));
    let mut req = ureq::post(&url).timeout(Duration::from_millis(60_000));
    for (k, v) in chat_headers(&account, settings, &uuid4()) { req = req.set(&k, &v); }
    match req.send_string(body) {
        Ok(resp) => resp.into_string().map_err(|e| e.to_string()),
        Err(ureq::Error::Status(s, r)) => {
            let mut t = String::new(); let _ = r.into_reader().take(2048).read_to_string(&mut t);
            Err(format!("video HTTP {}: {}", s, t.chars().take(200).collect::<String>()))
        }
        Err(e) => Err(e.to_string()),
    }
}

pub fn video_poll(pool: &mut AccountPool, task_id: &str, settings: &Settings) -> Result<String, String> {
    let account = pool.ranked().into_iter().next().ok_or_else(|| "没有可用账号".to_string())?;
    video_poll_snapshot(account, task_id, settings)
}

/// 无锁版视频轮询：账号由调用方在短锁内取好，IO 全程不持锁。
pub fn video_poll_snapshot(account: Account, task_id: &str, settings: &Settings) -> Result<String, String> {
    let url = format!("{}/v2/videos/tasks", base_of(&account, settings));
    let body = serde_json::json!({"task_id": task_id}).to_string();
    let mut req = ureq::post(&url).timeout(Duration::from_millis(60_000));
    for (k, v) in chat_headers(&account, settings, &uuid4()) { req = req.set(&k, &v); }
    match req.send_string(&body) {
        Ok(resp) => resp.into_string().map_err(|e| e.to_string()),
        Err(ureq::Error::Status(s, r)) => {
            let mut t = String::new(); let _ = r.into_reader().take(2048).read_to_string(&mut t);
            Err(format!("video poll HTTP {}: {}", s, t))
        }
        Err(e) => Err(e.to_string()),
    }
}

// ---------------- 余额查询（POST billing/meter，个人 + 企业双分支） ----------------

/// billing 域专用请求头：与 chat 不同，UA 用 WorkBuddy，带 uid/enterprise/domain 三连。
pub(crate) fn billing_headers(a: &Account, settings: &Settings) -> Vec<(String, String)> {
    let mut h = vec![
        ("Authorization".into(), format!("Bearer {}", a.access_token)),
        ("Accept".into(), "application/json".into()),
        ("Content-Type".into(), "application/json".into()),
        ("X-Requested-With".into(), "XMLHttpRequest".into()),
        ("User-Agent".into(), format!("WorkBuddy/{}", APP_VERSION)),
        ("X-CodeBuddy-Request".into(), "1".into()),
        ("Accept-Language".into(), "zh-CN,zh;q=0.9,en;q=0.8".into()),
        ("Origin".into(), origin_of(a).into()),
        ("Referer".into(), format!("{}/", origin_of(a))),
    ];
    if !a.uid.is_empty() { h.push(("X-User-Id".into(), a.uid.clone())); }
    if !a.enterprise_id.is_empty() {
        h.push(("X-Enterprise-Id".into(), a.enterprise_id.clone()));
        h.push(("X-Tenant-Id".into(), a.enterprise_id.clone()));
    }
    if !a.domain.is_empty() { h.push(("X-Domain".into(), a.domain.clone())); }
    if settings.features.usage_identity {
        h.push(("X-Product".into(), "WorkBuddy".into()));
        h.push(("X-IDE-Name".into(), "WorkBuddy".into()));
        h.push(("X-IDE-Type".into(), "WorkBuddy".into()));
        h.push(("X-IDE-Version".into(), APP_VERSION.into()));
    }
    h
}

pub(crate) fn billing_host(a: &Account, settings: &Settings) -> String {
    // 优先跟随账号 domain（官方口径），否则按 region 兜底
    if a.domain.contains("workbuddy") || a.region == "global" {
        if a.domain.is_empty() { "https://www.workbuddy.ai".into() } else { format!("https://{}", a.domain.trim_start_matches("https://").trim_start_matches("http://")) }
    } else if !a.domain.is_empty() {
        format!("https://{}", a.domain.trim_start_matches("https://").trim_start_matches("http://"))
    } else if a.region == "global" {
        settings.upstream.global_base.clone()
    } else {
        settings.upstream.cn_base.clone()
    }
}

fn json_num(v: &serde_json::Value, key: &str) -> Option<f64> {
    v.get(key).and_then(|x| x.as_f64())
}

/// 读取账号剩余积分。返回 (余额, 最近到期时间 ms)。
/// 契约来自 dsh-connect-workbuddy 实测：个人走 /v2 POST + ProductCode body，
/// 企业走无 /v2 的 get-enterprise-user-usage（limitNum - credit）。
pub fn fetch_credits(account: &Account, settings: &Settings) -> Option<(f64, u64)> {
    let host = billing_host(account, settings);
    let headers = billing_headers(account, settings);

    // 企业账号：/billing/meter/get-enterprise-user-usage（无 v2）
    if !account.enterprise_id.is_empty() {
        let url = format!("{}/billing/meter/get-enterprise-user-usage", host);
        let mut req = ureq::post(&url).timeout(Duration::from_millis(30_000));
        for (k, v) in &headers { req = req.set(k, v); }
        if let Ok(resp) = req.send_string("{}") {
            if let Ok(txt) = resp.into_string() {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                    if v.get("code").and_then(|x| x.as_i64()).unwrap_or(-1) == 0 {
                        let data = v.get("data").unwrap_or(&v);
                        let inner = data.get("Data").unwrap_or(data);
                        if let (Some(limit), Some(used)) = (json_num(inner, "limitNum"), json_num(inner, "credit")) {
                            let remain = (limit - used).max(0.0);
                            let expiry = inner.get("cycleResetTime").and_then(|x| x.as_str())
                                .and_then(|s| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").ok()
                                    .map(|d| d.and_utc().timestamp_millis() as u64))
                                .unwrap_or(0);
                            return Some((remain, expiry));
                        }
                    }
                }
            }
        }
    }

    // 个人账号：POST /v2/billing/meter/get-user-resource + 完整 body
    let url = format!("{}/v2/billing/meter/get-user-resource", host);
    let now = chrono::Utc::now();
    let fmt = |d: chrono::DateTime<chrono::Utc>| d.format("%Y-%m-%d %H:%M:%S").to_string();
    let body = serde_json::json!({
        "PageNumber": 1,
        "PageSize": 100,
        "ProductCode": "p_tcaca",
        "Status": [0, 3],
        "PackageEndTimeRangeBegin": fmt(now),
        "PackageEndTimeRangeEnd": fmt(now + chrono::Duration::days(365 * 101)),
    }).to_string();
    let mut req = ureq::post(&url).timeout(Duration::from_millis(30_000));
    for (k, v) in &headers { req = req.set(k, v); }
    let txt = match req.send_string(&body) {
        Ok(resp) => match resp.into_string() { Ok(t) => t, Err(_) => return None },
        Err(ureq::Error::Status(s, r)) => {
            let mut t = String::new();
            let _ = r.into_reader().take(1024).read_to_string(&mut t);
            crate::logging::warn("credits", &format!("HTTP {} on {}", s, url));
            let _ = t;
            return None;
        }
        Err(_) => return None,
    };
    let v: serde_json::Value = match serde_json::from_str(&txt) { Ok(x) => x, Err(_) => return None };
    if v.get("code").and_then(|x| x.as_i64()).unwrap_or(-1) != 0 { return None; }
    let accounts = v.pointer("/data/Response/Data/Accounts").and_then(|x| x.as_array())?;
    let now_ms = now.timestamp_millis();
    let mut total = 0.0f64;
    let mut expiry_ms = 0u64;
    for a in accounts {
        let cap_type = json_num(a, "CapacityType").unwrap_or(0.0);
        let monthly = cap_type == 4.0;
        // 优先 *Precise 字符串（含小数），回退整数字段
        let precise = |key: &str| -> f64 {
            let pk = format!("{}Precise", key);
            if let Some(s) = a.get(&pk).and_then(|x| x.as_str()) {
                if let Ok(n) = s.parse::<f64>() { return n; }
            }
            json_num(a, key).or_else(|| json_num(a, &pk)).unwrap_or(0.0)
        };
        let size = if precise("CycleCapacitySize") != 0.0 { precise("CycleCapacitySize") } else { precise("CapacitySize") };
        let has_cycle = a.get("CycleCapacityRemain").is_some() || a.get("CycleCapacityRemainPrecise").is_some();
        let remain = if has_cycle { precise("CycleCapacityRemain") } else { precise("CapacityRemain") };
        let remain = remain.max(0.0);
        // 过滤已耗尽/已过期的一次性赠包；月度包（CapacityType 4）始终保留
        let cycle_end = a.get("CycleEndTime").and_then(|x| x.as_str())
            .and_then(|s| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").ok()
                .map(|d| d.and_utc().timestamp_millis()));
        if !monthly && remain <= 0.0 { continue; }
        if !monthly {
            if let Some(ms) = cycle_end { if ms <= now_ms { continue; } }
        }
        total += remain;
        if size > 0.0 && monthly {
            if let Some(ms) = cycle_end { if ms as u64 > expiry_ms { expiry_ms = ms as u64; } }
        }
    }
    Some((total, expiry_ms))
}

/// 仅写 SSE HTTP 响应头（流式转发前由网关调用）
pub fn write_sse_headers(stream: &mut TcpStream) {
    let head = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nX-Accel-Buffering: no\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n";
    let _ = stream.write_all(head);
    let _ = stream.flush();
}

// ================= 运营接口：签到 / 成长 / 福利 / 点亮活跃 =================
// 契约来源：dsh-connect-workbuddy src/upstream.ts（实测 2026-11-20，CN/global 通用）

/// 通用 billing POST：返回 data 对象（code!=0 或 HTTP 非 200 返回 None）
fn billing_post(a: &Account, settings: &Settings, path: &str, body: &str) -> Option<serde_json::Value> {
    let url = format!("{}{}", billing_host(a, settings), path);
    let mut req = ureq::post(&url).timeout(Duration::from_millis(20_000));
    for (k, v) in billing_headers(a, settings) { req = req.set(&k, &v); }
    let txt = req.send_string(body).ok()?.into_string().ok()?;
    let v: serde_json::Value = serde_json::from_str(&txt).ok()?;
    if v.get("code").and_then(|x| x.as_i64()).unwrap_or(-1) != 0 { return None; }
    Some(v.get("data").cloned().unwrap_or(serde_json::json!({})))
}

/// 通用 growth GET：先试 /v2 前缀，404 退回无前缀
fn growth_get(a: &Account, settings: &Settings, path: &str) -> Option<serde_json::Value> {
    let host = billing_host(a, settings);
    for prefix in ["/v2", ""] {
        let url = format!("{}{}{}", host, prefix, path);
        let mut req = ureq::get(&url).timeout(Duration::from_millis(20_000));
        for (k, v) in billing_headers(a, settings) { req = req.set(&k, &v); }
        if let Ok(resp) = req.call() {
            if let Ok(txt) = resp.into_string() {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                    if v.get("code").and_then(|x| x.as_i64()).unwrap_or(-1) == 0 {
                        return Some(v.get("data").cloned().unwrap_or(serde_json::json!({})));
                    }
                }
            }
        }
    }
    None
}

fn jnum(v: &serde_json::Value, key: &str) -> f64 { v.get(key).and_then(|x| x.as_f64()).unwrap_or(0.0) }
fn jbool(v: &serde_json::Value, key: &str) -> bool { v.get(key).and_then(|x| x.as_bool()).unwrap_or(false) }

/// 签到状态（只读）
pub fn checkin_status(a: &Account, settings: &Settings) -> Option<serde_json::Value> {
    let d = billing_post(a, settings, "/v2/billing/meter/checkin-activity-status", "{}")?;
    Some(serde_json::json!({
        "active": jbool(&d, "active"),
        "todayCheckedIn": jbool(&d, "today_checked_in"),
        "streakDays": jnum(&d, "streak_days") as u32,
        "cumulativeDays": jnum(&d, "cumulative_days") as u32,
        "dailyCredit": jnum(&d, "daily_credit"),
        "todayCredit": jnum(&d, "today_credit"),
        "totalCredits": jnum(&d, "total_credits"),
        "isStreakDay": jbool(&d, "is_streak_day"),
        "tomorrowCredit": jnum(&d, "tomorrow_credit"),
        "claimButtonText": d.get("claim_button_text").and_then(|x| x.as_str()).unwrap_or(""),
    }))
}

/// 领取今日签到积分（写操作）
pub fn checkin_claim(a: &Account, settings: &Settings) -> Option<serde_json::Value> {
    let d = billing_post(a, settings, "/v2/billing/meter/daily-checkin", "{}")?;
    Some(serde_json::json!({
        "credit": jnum(&d, "credit"), "streakDays": jnum(&d, "streak_days") as u32,
        "isStreakDay": jbool(&d, "is_streak_day"),
    }))
}

/// 今日活跃（heatmap.today，只读）
pub fn growth_today(a: &Account, settings: &Settings) -> Option<serde_json::Value> {
    let d = growth_get(a, settings, "/activity/growth/heatmap")?;
    let t = d.get("today")?;
    Some(serde_json::json!({
        "date": t.get("date").and_then(|x| x.as_str()).unwrap_or(""),
        "isActive": jbool(t, "is_active"), "score": jnum(t, "score"),
        "statusText": t.get("status_text").and_then(|x| x.as_str()).unwrap_or(""),
    }))
}

/// 连签档位与可兑换状态（只读）
pub fn growth_streak(a: &Account, settings: &Settings) -> Option<serde_json::Value> {
    let d = growth_get(a, settings, "/activity/growth/streak")?;
    let streak = d.get("streak").cloned().unwrap_or(serde_json::json!({}));
    let red = d.get("redemption_status").cloned().unwrap_or(serde_json::json!({}));
    let makeup = d.get("makeup_cards").cloned().unwrap_or(serde_json::json!({}));
    let mut tiers = Vec::new();
    for tier in ["7d", "14d", "28d"] {
        if red.get(&format!("tier_{}_status", tier)).and_then(|x| x.as_str()) == Some("available") {
            tiers.push(tier);
        }
    }
    Some(serde_json::json!({
        "days": jnum(&streak, "days") as u32,
        "nextTier": streak.get("next_tier").and_then(|x| x.as_str()).unwrap_or(""),
        "nextTierRemaining": jnum(&streak, "next_tier_remaining") as u32,
        "makeupCards": jnum(&makeup, "balance") as u32,
        "availableTiers": tiers,
        "redemption": red,
    }))
}

/// 兑换连签奖励（写操作，tier: 7d/14d/28d）
pub fn growth_redeem(a: &Account, settings: &Settings, tier: &str) -> Option<serde_json::Value> {
    if !["7d", "14d", "28d"].contains(&tier) { return None; }
    let body = serde_json::json!({"tier": tier}).to_string();
    let d = billing_post(a, settings, "/activity/growth/redeem", &body)?;
    Some(serde_json::json!({
        "tier": d.get("tier").and_then(|x| x.as_str()).unwrap_or(tier),
        "credit": jnum(&d, "credit"),
        "alreadyClaimed": jbool(&d, "already_claimed"),
    }))
}

/// 可领福利（补偿 / 礼包），只读
pub fn benefits(a: &Account, settings: &Settings) -> serde_json::Value {
    let mut out = Vec::new();
    for (kind, path) in [("compensation", "/billing/meter/compensation-status"), ("gift", "/billing/meter/check-gift-claimed")] {
        if let Some(d) = billing_post(a, settings, path, "{}") {
            let active = jbool(&d, "active"); let claimed = jbool(&d, "claimed");
            out.push(serde_json::json!({
                "kind": kind, "active": active, "claimed": claimed, "claimable": active && !claimed,
                "creditNum": jnum(&d, "credit_num"),
                "endTime": d.get("end_time").and_then(|x| x.as_str()).unwrap_or(""),
            }));
        }
    }
    serde_json::json!(out)
}

/// 领取福利（写操作，kind: compensation/gift）
pub fn benefit_claim(a: &Account, settings: &Settings, kind: &str) -> Option<serde_json::Value> {
    let path = match kind { "compensation" => "/billing/meter/claim-compensation", "gift" => "/billing/meter/claim-gift", _ => return None };
    let d = billing_post(a, settings, path, "{}")?;
    Some(serde_json::json!({"ok": true, "creditNum": jnum(&d, "credit_num"), "raw": d}))
}

/// 点亮今日活跃：官方做法是通过控制台会话发一条简短对话（消耗少量积分）
pub fn light_up_today(a: &Account, settings: &Settings) -> Result<String, String> {
    let body = r#"{"model":"hy4flash-free","messages":[{"role":"user","content":"你好"}],"max_tokens":8,"stream":true}"#;
    let mut pool = crate::accounts::AccountPool::single_for_test(a.clone());
    let r = chat_with_failover(&mut pool, body, settings, None)?;
    Ok(format!("点亮完成 · {}ms", r.first_byte_ms))
}

// ================= 扫码登录（OAuth）：state → 轮询 token → 落 vault =================
// 契约来源：dsh-connect-workbuddy src/oauth.ts。登录页由上游签发 state，
// 轮询 /v2/plugin/auth/token?state= 换取凭据，再拉账号资料写入本机 vault。

use std::collections::HashMap;

/// 扫码登录基址：CN 固定 codebuddy.cn（与登录页同域），国际版 workbuddy.ai。
fn oauth_base(region: &str) -> &'static str {
    if region == "global" { "https://www.workbuddy.ai" } else { "https://www.codebuddy.cn" }
}

struct OAuthSession {
    state: String,
    base: String,
    region: String,
    expires_ms: u64,
}

static OAUTH_SESSIONS: std::sync::LazyLock<std::sync::Mutex<HashMap<String, OAuthSession>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

fn oauth_http(method_get: bool, url: &str, headers: &[(&str, String)], body: Option<&str>, timeout_ms: u64) -> Option<serde_json::Value> {
    let mut req = if method_get { ureq::get(url) } else { ureq::post(url) }
        .timeout(Duration::from_millis(timeout_ms));
    for (k, v) in headers { req = req.set(k, v); }
    let txt = match body {
        Some(b) => req.send_string(b).ok()?.into_string().ok()?,
        None => req.call().ok()?.into_string().ok()?,
    };
    serde_json::from_str(&txt).ok()
}

fn oauth_data(v: &serde_json::Value) -> serde_json::Value {
    v.get("data").cloned().unwrap_or(serde_json::json!({}))
}
fn oauth_code(v: &serde_json::Value) -> i64 {
    v.get("code").and_then(|x| x.as_i64()).unwrap_or(-1)
}
fn jstr(v: &serde_json::Value, keys: &[&str]) -> String {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(|x| x.as_str()) { if !s.is_empty() { return s.to_string(); } }
    }
    String::new()
}

/// 启动扫码登录：申请 state，返回登录页 URL 与登录会话 id。
pub fn oauth_start(region: &str) -> Result<(String, String, u64), String> {
    let base = oauth_base(region).to_string();
    let url = format!("{}/v2/plugin/auth/state?platform=workbuddy", base);
    let v = oauth_http(false, &url, &[("Content-Type", "application/json".into()), ("Accept", "application/json".into())], Some("{}"), 30_000)
        .ok_or_else(|| format!("无法连接登录服务 {}", base))?;
    let code = oauth_code(&v);
    if code != 0 && code != 200 { return Err(format!("登录服务拒绝 state 申请（code {}）", code)); }
    let data = oauth_data(&v);
    let state = jstr(&data, &["state", "State"]);
    if state.is_empty() { return Err("登录服务未签发 state".into()); }
    let auth_url = {
        let u = jstr(&data, &["authUrl", "auth_url", "url", "Url"]);
        if u.is_empty() { format!("{}/login?state={}", base, state) } else { u }
    };
    let login_id = format!("wbo_{}", hex::encode(rand::random::<[u8; 16]>()));
    let expires_ms = now_secs() * 1000 + 600 * 1000;
    OAUTH_SESSIONS.lock().unwrap().insert(login_id.clone(), OAuthSession {
        state, base, region: region.to_string(), expires_ms,
    });
    Ok((login_id, auth_url, 600))
}

/// 轮询结果：pending / 成功（账号信息）/ 失败。
pub enum OAuthPoll {
    Pending,
    Ok { nickname: String, account_id: String },
    Err(String),
}

fn jwt_claim(token: &str, key: &str) -> String {
    use base64::Engine;
    let part = token.split('.').nth(1).unwrap_or("");
    let dec = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(part).ok()
        .or_else(|| base64::engine::general_purpose::STANDARD_NO_PAD.decode(part).ok());
    if let Some(bytes) = dec {
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            return jstr(&v, &[key]);
        }
    }
    String::new()
}

fn expiry_ms(data: &serde_json::Value, abs: &[&str], ttl: &[&str]) -> u64 {
    for k in abs {
        if let Some(n) = data.get(*k).and_then(|x| x.as_i64()) {
            if n > 0 { return if n > 1_000_000_000_000 { n as u64 } else { n as u64 * 1000 }; }
        }
    }
    for k in ttl {
        if let Some(n) = data.get(*k).and_then(|x| x.as_i64()) {
            if n > 0 { return now_secs() * 1000 + n as u64 * 1000; }
        }
    }
    0
}

/// 轮询登录结果；成功后把凭据写入 vault（自动出现在账号池）。
pub fn oauth_poll(login_id: &str) -> OAuthPoll {
    let session = {
        let map = OAUTH_SESSIONS.lock().unwrap();
        match map.get(login_id) {
            Some(s) => OAuthSession { state: s.state.clone(), base: s.base.clone(), region: s.region.clone(), expires_ms: s.expires_ms },
            None => return OAuthPoll::Err("登录会话不存在，请重新发起扫码".into()),
        }
    };
    if now_secs() * 1000 > session.expires_ms {
        OAUTH_SESSIONS.lock().unwrap().remove(login_id);
        return OAuthPoll::Err("登录已超时（10 分钟），请重新发起扫码".into());
    }
    let url = format!("{}/v2/plugin/auth/token?state={}", session.base, session.state);
    let v = match oauth_http(true, &url, &[("Accept", "application/json".into())], None, 30_000) {
        Some(v) => v,
        None => return OAuthPoll::Pending, // 网络抖动不算失败，继续轮询
    };
    let code = oauth_code(&v);
    if code != 0 && code != 200 { return OAuthPoll::Pending; }
    let data = oauth_data(&v);
    let token = jstr(&data, &["accessToken", "access_token", "AccessToken"]);
    if token.is_empty() { return OAuthPoll::Pending; }

    // 拉账号资料：先 /v2/plugin/account，失败退回 JWT 身份
    let auth_header = format!("Bearer {}", token);
    let mut uid = String::new();
    let mut nickname = String::new();
    let mut uin = String::new();
    let mut enterprise_id = String::new();
    let mut domain = jstr(&data, &["domain", "Domain"]);
    for path in ["/v2/plugin/account", "/v2/plugin/login/account"] {
        let u = format!("{}{}", session.base, path);
        let mut hdrs: Vec<(&str, String)> = vec![("Authorization", auth_header.clone()), ("Accept", "application/json".into())];
        if !domain.is_empty() { hdrs.push(("X-Domain", domain.clone())); }
        if let Some(p) = oauth_http(true, &u, &hdrs, None, 30_000) {
            if oauth_code(&p) == 0 || oauth_code(&p) == 200 {
                let d = oauth_data(&p);
                uid = jstr(&d, &["uid", "Uid", "userId", "UserID"]);
                nickname = jstr(&d, &["nickname", "NickName", "ScreenName"]);
                uin = jstr(&d, &["uin", "Uin"]);
                enterprise_id = jstr(&d, &["enterpriseId", "EnterpriseId"]);
                if domain.is_empty() { domain = jstr(&d, &["domain", "Domain"]); }
                if !uid.is_empty() { break; }
            }
        }
    }
    if uid.is_empty() { uid = jwt_claim(&token, "sub"); }
    if nickname.is_empty() { nickname = jwt_claim(&token, "nickname"); }
    if nickname.is_empty() { nickname = jwt_claim(&token, "preferred_username"); }
    if uin.is_empty() { uin = jwt_claim(&token, "uin"); }
    if uid.is_empty() && uin.is_empty() {
        return OAuthPoll::Err("无法识别账号身份，请稍后重试登录".into());
    }
    let identity_seed = if !uin.is_empty() { &uin } else { &uid };
    let account_id = hex::encode(Sha256::digest(identity_seed.as_bytes()));
    let account_id = account_id[..24].to_string();
    if nickname.is_empty() { nickname = identity_seed.chars().take(12).collect(); }

    let refresh = jstr(&data, &["refreshToken", "refresh_token", "RefreshToken"]);
    let expires = expiry_ms(&data, &["expiresAt", "expires_at"], &["expiresIn", "expires_in"]);
    let doc = serde_json::json!({
        "version": 1,
        "accountId": account_id,
        "refreshedAtMs": now_secs() * 1000,
        "auth": {
            "accessToken": token,
            "refreshToken": refresh,
            "expiresAt": expires,
            "domain": domain,
        },
        "account": {
            "uid": uid,
            "nickname": nickname,
            "uin": uin,
            "enterpriseId": enterprise_id,
        }
    });
    // 写入本项目自持的凭据目录（与 DSH 完全独立，网关下次扫描即可读到）
    let dir = crate::config::credentials_dir(&session.region);
    let path = dir.join(format!("{}.json", account_id));
    if let Err(e) = std::fs::write(&path, serde_json::to_string_pretty(&doc).unwrap()) {
        return OAuthPoll::Err(format!("写入凭据失败: {}", e));
    }
    crate::logging::info("oauth", &format!("login ok: {} -> {:?}", nickname, path));
    OAUTH_SESSIONS.lock().unwrap().remove(login_id);
    OAuthPoll::Ok { nickname, account_id }
}

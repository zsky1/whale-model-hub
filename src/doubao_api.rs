//! 豆包上游读取：额度、账号信息、模型目录。
//!
//! 这里只读不写，且所有请求都必须带上登录时抓到的浏览器身份：
//! 豆包风控把「网页 cookie + 桌面端请求头」视为错配，会直接回 710022004。

use crate::doubao::DoubaoFingerprint;
use crate::doubao_auth::Session;
use serde::{Deserialize, Serialize};

const CHAT_ORIGIN: &str = "https://www.doubao.com";
const QUOTA_PATH: &str = "/alice/commerce/sale/subscription/quota/summary/";
const ACCOUNT_PATH: &str = "/passport/account/info/v2/";
const BRIEF_LIST_PATH: &str = "/alice/slot/action_bar_v3/brief_list";

/// 默认助手，模型由服务端按 model_item_key 路由。
pub const DEFAULT_BOT_ID: &str = "7338286299411103781";

/// 非密钥的客户端参数。登录抓到的指纹优先，缺失时用这套兜底。
const CLIENT_PARAMS: &[(&str, &str)] = &[
    ("aid", "582478"),
    ("real_aid", "582478"),
    ("version_code", "20800"),
    ("pc_version", "2.31.4"),
    ("chromium_version", "147.0.7727.149"),
    ("runtime_version", "3.39.0"),
    ("channel", "win"),
    ("language", "zh"),
    ("region", "CN"),
    ("sys_region", "CN"),
    ("tz_name", "Asia/Shanghai"),
    ("pkg_type", "release_version"),
    ("client_platform", "pc_client"),
    ("device_platform", "web"),
    ("doubao_device_platform", "desktop"),
    ("web_platform", "desktop"),
    ("samantha_web", "1"),
    ("use-olympus-account", "1"),
];

const DEFAULT_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/147.0.0.0 Safari/537.36 SamanthaDoubao/2.31.4";

fn fingerprint_of(session: &Session) -> &DoubaoFingerprint {
    &session.fingerprint
}

fn ua_of(session: &Session) -> &str {
    let fp = fingerprint_of(session);
    if fp.user_agent.is_empty() { DEFAULT_UA } else { &fp.user_agent }
}

fn referer_of(session: &Session) -> &str {
    let fp = fingerprint_of(session);
    if fp.referer.is_empty() { "chrome://doubao-chat/" } else { &fp.referer }
}

fn sec_ch_ua_of(session: &Session) -> &str {
    let fp = fingerprint_of(session);
    if fp.sec_ch_ua.is_empty() { "\"Chromium\";v=\"147\", \"Not.A/Brand\";v=\"8\"" } else { &fp.sec_ch_ua }
}

/// 拼接带完整查询参数的 URL。msToken 由 cookie 侧携带时可省略。
pub(crate) fn build_url(path: &str, session: &Session) -> String {
    let mut params: Vec<(String, String)> = Vec::new();
    let fp = fingerprint_of(session);
    if !fp.query.is_empty() {
        for (k, v) in &fp.query {
            params.push((k.clone(), v.clone()));
        }
    } else {
        for (k, v) in CLIENT_PARAMS {
            params.push(((*k).to_string(), (*v).to_string()));
        }
    }
    let query = params
        .iter()
        .map(|(k, v)| format!("{}={}", urlencode(k), urlencode(v)))
        .collect::<Vec<_>>()
        .join("&");
    if query.is_empty() { format!("{}{}", CHAT_ORIGIN, path) } else { format!("{}{}?{}", CHAT_ORIGIN, path, query) }
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

pub(crate) fn apply_headers(mut req: ureq::Request, session: &Session, json: bool) -> ureq::Request {    req = req
        .set("User-Agent", ua_of(session))
        .set("Referer", referer_of(session))
        .set("accept", "*/*")
        .set("accept-language", "zh-CN,zh;q=0.9")
        .set("sec-ch-ua", sec_ch_ua_of(session))
        .set("sec-ch-ua-mobile", "?0")
        .set("sec-ch-ua-platform", "\"Windows\"")
        .set("sec-fetch-dest", "empty")
        .set("sec-fetch-mode", "cors")
        .set("sec-fetch-site", "same-origin")
        .set("agw-js-conv", "str")
        .set("last-event-id", "undefined")
        .set("cookie", &session.cookie_header);
    if json {
        req = req.set("content-type", "application/json");
    }
    req
}

/// 一次额度读数。
#[derive(Debug, Clone, Default)]
pub struct QuotaSnapshot {
    pub plan: String,
    pub exhausted: bool,
    pub package_used: f64,
    pub package_total: f64,
    pub package_resets_at: u64,
    pub incentive_used: f64,
    pub incentive_total: f64,
    pub incentive_expires_at: u64,
}

fn num(v: &serde_json::Value) -> f64 {
    match v {
        serde_json::Value::Number(n) => n.as_f64().unwrap_or(0.0),
        serde_json::Value::String(s) => {
            let digits: String = s.chars().filter(|c| c.is_ascii_digit() || *c == '.').collect();
            digits.parse::<f64>().unwrap_or(0.0)
        }
        _ => 0.0,
    }
}

/// 解析额度响应。窗口类型：4=套餐积分（当前主额度）、3=活动赠送、1/2=已下线的滚动窗口。
fn parse_quota(v: &serde_json::Value) -> QuotaSnapshot {
    let mut snap = QuotaSnapshot::default();
    snap.plan = v
        .pointer("/current_subscription/display/short_name")
        .and_then(|x| x.as_str())
        .or_else(|| v.pointer("/current_subscription/display/product_name").and_then(|x| x.as_str()))
        .unwrap_or("")
        .to_string();

    let mut flags: Vec<bool> = Vec::new();
    for section in ["window_limit_section", "incentive_quota_section"] {
        let Some(sec) = v.get(section) else { continue };
        if let Some(b) = sec.get("usage_exhausted").and_then(|x| x.as_bool()) {
            flags.push(b);
        }
        let Some(groups) = sec.get("window_limit_groups").and_then(|x| x.as_array()) else { continue };
        for g in groups {
            let Some(windows) = g.get("window_limits").and_then(|x| x.as_array()) else { continue };
            for w in windows {
                let wt = w.get("window_type").and_then(|x| x.as_i64()).unwrap_or(-1);
                let used_pct = w.get("used_percent").and_then(|x| x.as_f64());
                let used_amount = w.get("used_amount").map(num).unwrap_or(0.0);
                let total_amount = w.get("total_amount").map(num).unwrap_or(0.0);
                let pct = used_pct.unwrap_or_else(|| {
                    if total_amount > 0.0 { (used_amount / total_amount * 100.0).clamp(0.0, 100.0) } else { 0.0 }
                });
                match wt {
                    4 => {
                        snap.package_used = used_pct.map(|p| p / 100.0 * total_amount).unwrap_or(used_amount);
                        snap.package_total = total_amount;
                        snap.package_resets_at = w.get("end_time").and_then(|x| x.as_u64()).unwrap_or(0);
                        if snap.package_total == 0.0 && used_pct.is_some() {
                            // 只报了百分比：用百分比反推一个可展示的占比，不伪造总额
                            snap.package_used = pct;
                            snap.package_total = 100.0;
                        }
                    }
                    3 => {
                        snap.incentive_used = used_amount;
                        snap.incentive_total = total_amount;
                        snap.incentive_expires_at = w.get("end_time").and_then(|x| x.as_u64()).unwrap_or(0);
                    }
                    1 | 2 => {
                        // 旧套餐仍可能返回滚动窗口，作为兜底展示
                        if snap.package_total == 0.0 {
                            snap.package_used = used_amount;
                            snap.package_total = total_amount;
                            snap.package_resets_at = w.get("end_time").and_then(|x| x.as_u64()).unwrap_or(0);
                            if snap.package_total == 0.0 && used_pct.is_some() {
                                snap.package_used = pct;
                                snap.package_total = 100.0;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    snap.exhausted = !flags.is_empty() && flags.iter().all(|b| *b);
    snap
}

/// 读取额度。失败返回 Err，由调用方决定是否展示为「暂时读不到」。
pub fn fetch_quota(session: &Session) -> Result<QuotaSnapshot, String> {
    if !session.has_session() {
        return Err("缺少 sessionid，请重新登录或重新粘贴 Cookie".into());
    }
    let url = build_url(QUOTA_PATH, session);
    let req = apply_headers(ureq::get(&url), session, false);
    let resp = req
        .timeout(std::time::Duration::from_secs(15))
        .call()
        .map_err(|e| format!("额度请求失败: {}", e))?;
    let v: serde_json::Value = resp.into_json().map_err(|e| format!("额度响应解析失败: {}", e))?;
    if v.get("code").and_then(|x| x.as_i64()).map(|c| c != 0).unwrap_or(false) {
        let msg = v.get("message").and_then(|x| x.as_str()).unwrap_or("unknown");
        return Err(format!("额度接口返回错误: {}", msg));
    }
    Ok(parse_quota(&v))
}

/// 读取账号昵称，仅用于管理页显示。失败不影响额度与对话。
pub fn fetch_account_name(session: &Session) -> Option<String> {
    let url = build_url(ACCOUNT_PATH, session);
    let req = apply_headers(ureq::get(&url), session, false);
    let resp = req.timeout(std::time::Duration::from_secs(10)).call().ok()?;
    let v: serde_json::Value = resp.into_json().ok()?;
    for path in ["/data/user_info/screen_name", "/data/screen_name", "/data/user_info/name", "/data/name"] {
        if let Some(s) = v.pointer(path).and_then(|x| x.as_str()) {
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

// ---------------- 模型目录 ----------------

/// 一个豆包模型条目。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoubaoModel {
    /// 上游 model_item_key，如 `3`、`seed-lite-7b`
    pub key: String,
    pub name: String,
    /// 是否需要「工作任务」运行时（本期不支持）
    #[serde(default)]
    pub task_only: bool,
    /// default_mode：1=对话，3=工作任务
    #[serde(default)]
    pub mode: String,
    /// 倍率标签原文，如「0.01x」
    #[serde(default)]
    pub rate: String,
    /// 目录来源：static / remote
    #[serde(default)]
    pub source: String,
}

/// 兜底目录。只在远程接口不可用时使用，条目均来自真实抓包。
pub fn static_catalog() -> Vec<DoubaoModel> {
    vec![
        DoubaoModel { key: "0".into(), name: "豆包 快速".into(), task_only: false, mode: "1".into(), rate: String::new(), source: "static".into() },
        DoubaoModel { key: "3".into(), name: "豆包 2.1 Turbo".into(), task_only: false, mode: "1".into(), rate: String::new(), source: "static".into() },
        DoubaoModel { key: "seed-lite-7b".into(), name: "豆包 2.1 Lite".into(), task_only: true, mode: "3".into(), rate: "0.01x".into(), source: "static".into() },
        DoubaoModel { key: "5".into(), name: "豆包 2.1 Pro".into(), task_only: true, mode: "3".into(), rate: "0.65x".into(), source: "static".into() },
        DoubaoModel { key: "9".into(), name: "自动".into(), task_only: true, mode: "3".into(), rate: String::new(), source: "static".into() },
    ]
}

fn looks_like_key(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn looks_like_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 60 && s.chars().any(|c| c.is_alphabetic())
}

fn rate_of(tags: &serde_json::Value) -> String {
    let Some(arr) = tags.as_array() else { return String::new() };
    for t in arr {
        let text = t.get("text").and_then(|x| x.as_str())
            .or_else(|| t.get("content").and_then(|x| x.as_str()))
            .unwrap_or("");
        if text.contains('x') || text.contains('倍') || text.contains("免费") {
            return text.to_string();
        }
    }
    String::new()
}

fn parse_menu_items(items: &serde_json::Value, out: &mut Vec<DoubaoModel>) {
    let Some(arr) = items.as_array() else { return };
    for it in arr {
        let key = it.get("model_item_key").and_then(|x| x.as_str()).unwrap_or("");
        let name = it.get("name").and_then(|x| x.as_str()).unwrap_or("");
        if !looks_like_key(key) || !looks_like_name(name) {
            continue;
        }
        if out.iter().any(|m| m.key == key) {
            continue;
        }
        let mode = it.get("default_mode").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let rate = it.get("tag_list").map(rate_of).unwrap_or_default();
        out.push(DoubaoModel {
            key: key.to_string(),
            name: name.to_string(),
            task_only: name.starts_with("工作任务") || mode == "3",
            mode,
            rate,
            source: "remote".into(),
        });
    }
}

/// 解析 `POST /alice/slot/action_bar_v3/brief_list` 的响应。
pub fn parse_brief_list(v: &serde_json::Value) -> Vec<DoubaoModel> {
    let mut out = Vec::new();
    let Some(entries) = v.pointer("/data/entry_list").and_then(|x| x.as_array()) else { return out };
    // coco_deep_thinking 的清单是主清单，先读它
    let ordered: Vec<&serde_json::Value> = entries
        .iter()
        .filter(|e| e.get("action_bar_key").and_then(|x| x.as_str()) == Some("coco_deep_thinking"))
        .chain(entries.iter().filter(|e| e.get("action_bar_key").and_then(|x| x.as_str()) != Some("coco_deep_thinking")))
        .collect();
    for e in ordered {
        if let Some(items) = e.pointer("/active_switch_conf/menu_conf_v2/model_list/item_list") {
            parse_menu_items(items, &mut out);
        }
        if let Some(items) = e.pointer("/active_switch_conf/menu_conf/item_list") {
            parse_menu_items(items, &mut out);
        }
    }
    out
}

/// 从上游拉模型目录。失败时退回静态目录并标注来源。
pub fn fetch_catalog(session: &Session) -> Vec<DoubaoModel> {
    if !session.has_session() {
        return static_catalog();
    }
    let url = build_url(BRIEF_LIST_PATH, session);
    let body = serde_json::json!({ "language_code": "zh", "bot_id": DEFAULT_BOT_ID }).to_string();
    let req = apply_headers(ureq::post(&url), session, true);
    match req.timeout(std::time::Duration::from_secs(15)).send_string(&body) {
        Ok(resp) => match resp.into_json::<serde_json::Value>() {
            Ok(v) => {
                let list = parse_brief_list(&v);
                if list.is_empty() { static_catalog() } else { list }
            }
            Err(_) => static_catalog(),
        },
        Err(_) => static_catalog(),
    }
}

/// 对外模型名：`doubao/<key>`。
pub fn public_model_id(key: &str) -> String {
    format!("{}{}", crate::doubao::MODEL_PREFIX, key)
}

/// 从对外模型名还原上游 key。非 doubao 前缀返回 None。
pub fn upstream_key(model_id: &str) -> Option<&str> {
    model_id.strip_prefix(crate::doubao::MODEL_PREFIX)
}

//! 豆包上游读取：额度、账号信息、模型目录。
//!
//! 这里只读不写，且所有请求都必须带上登录时抓到的浏览器身份：
//! 豆包风控把「网页 cookie + 桌面端请求头」视为错配，会直接回 710022004。

use crate::doubao::DoubaoFingerprint;
use crate::doubao_auth::Session;
use serde::{Deserialize, Serialize};

const CHAT_ORIGIN: &str = "https://www.doubao.com";
const QUOTA_PATH: &str = "/alice/commerce/sale/subscription/quota/summary/";
const OVERVIEW_PATH: &str = "/alice/commerce/sale/subscription/overview";
const ACCOUNT_PATH: &str = "/passport/account/info/v2/";
const BRIEF_LIST_PATH: &str = "/alice/slot/action_bar_v3/brief_list";

/// 签到活动组（网页端与桌面端通用的固定值）。
pub const CAMPAIGN_GROUP: &str = "pc_incentive_task_mvp_v3";
const CAMPAIGN_DETAIL_PATH: &str = "/alice/ug/campaign/v3/detail/";
const CHECKIN_PATH: &str = "/alice/ug/campaign/landing/checkin";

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
    /// 可直接消费的积分池：套餐积分(type=4) + 活动赠送(type=3) 的剩余量之和
    pub available: f64,
    /// 未来 7 天内到期的活动积分
    pub expiring_soon: f64,
    /// 最近一次读取失败原因（有额度数据时只作提示，不当作失败）
    pub error: Option<String>,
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
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    // 与官方页面一致：企业版窗口位于 enterprise_window_limit_section，漏读会把企业账号显示成 0 积分
    for section in ["window_limit_section", "enterprise_window_limit_section", "incentive_quota_section"] {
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
                // 只有带真实金额 type=3/4 的窗口才是可消费积分池；
                // type=1/2 是滚动窗口，表示的是同一批积分的使用节奏，不能重复相加。
                if matches!(wt, 3 | 4) && total_amount > 0.0 {
                    snap.available += (total_amount - used_amount).max(0.0);
                    if wt == 3 && section == "incentive_quota_section" {
                        let end = w.get("end_time").and_then(|x| x.as_u64()).unwrap_or(0);
                        let end_ms = if end > 0 && end < 1_000_000_000_000 { end * 1000 } else { end };
                        if end_ms > now_ms && end_ms <= now_ms + 7 * 24 * 3600 * 1000 {
                            snap.expiring_soon += (total_amount - used_amount).max(0.0);
                        }
                    }
                }
            }
        }
    }
    snap.exhausted = !flags.is_empty() && flags.iter().all(|b| *b);
    snap
}

/// 读取额度。失败返回 Err，由调用方决定是否展示为「暂时读不到」。
///
/// 两个关键坑（2026-12 抓包实测）：
/// 1. `quota/summary/` **只接受 POST**，GET 是 404 —— 旧代码一直用 GET，所以永远读不到额度；
/// 2. 免费账号没有订阅窗口，`window_limit_section` 是空的；真实可用额度在
///    `subscription/overview?aid=1044603` 的 `incentive_quota_entitlements[]` 里。
///    这里先读 summary，空或失败再回读 overview，两者合并成同一份快照。
pub fn fetch_quota(session: &Session) -> Result<QuotaSnapshot, String> {
    if !session.has_session() {
        return Err("缺少 sessionid，请重新登录或重新粘贴 Cookie".into());
    }

    let url = build_url(QUOTA_PATH, session);
    let req = apply_headers(ureq::post(&url), session, true);
    let summary: Result<serde_json::Value, String> = match req
        .timeout(std::time::Duration::from_secs(15))
        .send_string("{}")
    {
        Ok(resp) => resp.into_json().map_err(|e| format!("额度响应解析失败: {}", e)),
        Err(ureq::Error::Status(code, _)) => Err(format!("额度接口 HTTP {}", code)),
        Err(e) => Err(format!("额度请求失败: {}", e)),
    };

    let mut snap = match summary {
        Ok(v) if v.get("code").and_then(|x| x.as_i64()).map(|c| c != 0).unwrap_or(false) => {
            let msg = v.get("message").or_else(|| v.get("msg")).and_then(|x| x.as_str()).unwrap_or("unknown");
            QuotaSnapshot::default_with_error(format!("额度接口返回错误: {}", msg))
        }
        Ok(v) => parse_quota(&v),
        Err(e) => QuotaSnapshot::default_with_error(e),
    };

    // 订阅窗口为空（免费账号）或 summary 失败时，用 overview 的赠送额度补上
    if snap.package_total <= 0.0 && snap.incentive_total <= 0.0 {
        match fetch_overview(session) {
            Ok(ov) => {
                if snap.plan.is_empty() {
                    snap.plan = ov.plan;
                }
                if snap.package_total <= 0.0 {
                    snap.package_used = ov.package_used;
                    snap.package_total = ov.package_total;
                    snap.package_resets_at = ov.package_resets_at;
                }
                if snap.incentive_total <= 0.0 {
                    snap.incentive_used = ov.incentive_used;
                    snap.incentive_total = ov.incentive_total;
                    snap.incentive_expires_at = ov.incentive_expires_at;
                }
                snap.error = None;
            }
            Err(e) => {
                if snap.error.is_none() {
                    snap.error = Some(e);
                }
            }
        }
    }

    if snap.package_total <= 0.0 && snap.incentive_total <= 0.0 {
        return Err(snap.error.take().unwrap_or_else(|| "额度接口未返回可用数据".into()));
    }
    if snap.available <= 0.0 {
        snap.available = (snap.package_total - snap.package_used).max(0.0)
            + (snap.incentive_total - snap.incentive_used).max(0.0);
    }
    Ok(snap)
}

impl QuotaSnapshot {
    fn default_with_error(e: String) -> Self {
        Self { error: Some(e), ..Default::default() }
    }
}

/// 免费账号/赠送额度的真实来源：`subscription/overview?aid=1044603`（POST）。
/// 金额是带千分位的字符串，多项赠送额度合并成一个可用池（与豆包页面显示一致）。
fn fetch_overview(session: &Session) -> Result<QuotaSnapshot, String> {
    let url = format!("{}{}?aid=1044603", CHAT_ORIGIN, OVERVIEW_PATH);
    let resp = apply_headers(ureq::post(&url), session, true)
        .timeout(std::time::Duration::from_secs(15))
        .send_string("{\"product_line\":\"\"}")
        .map_err(|e| format!("赠送额度请求失败: {}", e))?;
    let v: serde_json::Value = resp.into_json().map_err(|e| format!("赠送额度响应解析失败: {}", e))?;
    if v.get("code").and_then(|x| x.as_i64()).map(|c| c != 0).unwrap_or(false) {
        let msg = v.get("message").or_else(|| v.get("msg")).and_then(|x| x.as_str()).unwrap_or("unknown");
        return Err(format!("赠送额度接口返回错误: {}", msg));
    }
    let mut out = QuotaSnapshot::default();
    let mut earliest: u64 = 0;
    if let Some(rows) = v.pointer("/data/incentive_quota_entitlements").and_then(|x| x.as_array()) {
        for row in rows {
            let total = num(row.get("total_amount").unwrap_or(&serde_json::Value::Null));
            let used = num(row.get("used_amount").unwrap_or(&serde_json::Value::Null));
            if total <= 0.0 {
                continue;
            }
            out.package_total += total;
            out.package_used += used;
            let end = row.get("end_time").and_then(|x| x.as_u64()).unwrap_or(0);
            if end > 0 && (earliest == 0 || end < earliest) {
                earliest = end;
            }
        }
    }
    out.package_resets_at = earliest;
    out.plan = v
        .pointer("/data/current_subscription/display/short_name")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    Ok(out)
}

// ---------------- 签到 ----------------

/// 活动页返回的每日签到任务。
#[derive(Debug, Clone, Default)]
pub struct DailyTask {
    /// 提交签到时使用的 scene（必须来自上游，不能自己编）
    pub scene: String,
    pub checked_in_today: bool,
    pub reward: f64,
    /// 已签到但奖励发放失败：不能重试，需要去官方页面核对
    pub reward_failed: bool,
}

/// 领取响应；只有上游明确确认 checked_in 才算成功。
#[derive(Debug, Clone, Default)]
pub struct ClaimResult {
    pub success: bool,
    pub reward: f64,
    pub reward_status: i64,
    pub idempotent: bool,
}

fn business_code(v: &serde_json::Value) -> i64 {
    v.get("code")
        .or_else(|| v.get("error_code"))
        .and_then(|x| x.as_i64())
        .unwrap_or(0)
}

/// 校验业务码；710022004=风控，710012001=会话失效，其余按错误处理。
pub fn assert_business(v: &serde_json::Value, phase: &str) -> Result<(), String> {
    let code = business_code(v);
    if code == 710012001 {
        return Err("会话已失效，请重新登录".into());
    }
    if code == 710022004 {
        return Err("豆包要求人机验证，请在官方页面完成后重试".into());
    }
    if ![0, 200].contains(&code) {
        let msg = v.get("message").or_else(|| v.get("msg")).and_then(|x| x.as_str()).unwrap_or("unknown");
        return Err(format!("{phase}失败（上游错误码 {code}：{msg}）"));
    }
    Ok(())
}

/// 解析 v3/detail 的签到活动状态。没有任务返回 Ok(None)，响应结构异常返回 Err。
/// 兼容两种上游形态：新版 `data.tasks[].daily_checkin.*` 与旧版 task 平铺字段。
pub fn parse_daily_task(v: &serde_json::Value) -> Result<Option<DailyTask>, String> {
    let data = v.get("data").ok_or("签到活动响应缺少 data")?;
    let group = data.get("campaign_group_code")
        .or_else(|| data.get("campaign_code"))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    if group != CAMPAIGN_GROUP {
        return Err(format!("签到活动组不匹配（{}）", if group.is_empty() { "缺少活动组" } else { group }));
    }
    let tasks = data.get("tasks").or_else(|| data.get("campaigns")).or_else(|| data.get("milestones"))
        .and_then(|x| x.as_array())
        .ok_or("签到活动响应缺少任务列表")?;
    let Some(task) = tasks.iter().find(|t| {
        let code = t.get("campaign_code").or_else(|| t.get("campaign_item_code")).and_then(|x| x.as_str()).unwrap_or("");
        let kind = t.get("task_kind").and_then(|x| x.as_str()).unwrap_or("");
        code == "daily_signin" || kind == "daily_signin"
    }) else {
        return Ok(None);
    };
    let scene = task.get("campaign_group_code").and_then(|x| x.as_str()).unwrap_or(group);
    if scene != group {
        return Err("签到任务的活动组与请求不一致".into());
    }
    let daily = task.get("daily_checkin").unwrap_or(task);
    let checked = daily.get("checked_in_today").and_then(|x| x.as_bool())
        .ok_or("签到活动未返回今日签到状态")?;
    let reward = daily.get("reward").map(|r| num(r)).unwrap_or_else(|| num(daily.get("reward_amount").unwrap_or(&serde_json::Value::Null)));
    let status = daily.get("reward_status").and_then(|x| x.as_i64()).unwrap_or(0);
    Ok(Some(DailyTask { scene: scene.to_string(), checked_in_today: checked, reward, reward_failed: status == 4 }))
}

/// 解析领取响应；`checked_in != true` 或 idempotent 不是布尔值都视为未确认。
pub fn parse_claim_result(v: &serde_json::Value) -> Result<ClaimResult, String> {
    let data = v.get("data").ok_or("签到响应缺少 data")?;
    let checked = data.get("checked_in").and_then(|x| x.as_bool()).unwrap_or(false);
    let idempotent = data.get("idempotent").and_then(|x| x.as_bool()).ok_or("签到响应未确认幂等状态")?;
    let reward_status = data.get("reward_status").and_then(|x| x.as_i64()).unwrap_or(0);
    if reward_status == 4 {
        return Err("已记录签到，但签到奖励发放失败，请在官方页面查看".into());
    }
    Ok(ClaimResult {
        success: checked && reward_status == 3,
        reward: num(data.get("reward_amount").unwrap_or(&serde_json::Value::Null)),
        reward_status,
        idempotent,
    })
}

/// 签到状态（只读，绝不触发领取）。
pub fn checkin_status(session: &Session) -> Result<serde_json::Value, String> {
    if !session.has_session() {
        return Err("缺少 sessionid，请重新登录".into());
    }
    let url = build_url(CAMPAIGN_DETAIL_PATH, session);
    let resp = apply_headers(ureq::post(&url), session, true)
        .timeout(std::time::Duration::from_secs(15))
        .send_string(&serde_json::json!({"campaign_group_code": CAMPAIGN_GROUP}).to_string())
        .map_err(|e| format!("签到状态请求失败: {}", e))?;
    let v: serde_json::Value = resp.into_json().map_err(|e| format!("签到状态解析失败: {}", e))?;
    assert_business(&v, "签到状态查询")?;
    match parse_daily_task(&v)? {
        None => Ok(serde_json::json!({"supported": false, "reason": "该账号没有每日签到活动（工作版/企业版无此玩法）"})),
        Some(task) => Ok(serde_json::json!({
            "supported": true,
            "checkedIn": task.checked_in_today,
            "reward": task.reward,
            "rewardFailed": task.reward_failed,
            "scene": task.scene,
            "campaignCode": CAMPAIGN_GROUP,
        })),
    }
}

/// 纯 HTTP 签到兜底：仅在用户显式点击、且已确认未签到时尝试一次。
/// 官方活动页的 SDK 签名缺失时上游会返回 710010702，调用方应提示改用浏览器签到，
/// 绝不循环重试（实测失败可能吃掉当天领取机会）。
pub fn checkin_claim(session: &Session) -> Result<serde_json::Value, String> {
    if !session.has_session() {
        return Err("缺少 sessionid，请重新登录".into());
    }
    let url = build_url(CHECKIN_PATH, session);
    let resp = apply_headers(ureq::post(&url), session, true)
        .timeout(std::time::Duration::from_secs(15))
        .send_string(&serde_json::json!({"scene": CAMPAIGN_GROUP}).to_string())
        .map_err(|e| format!("签到请求失败: {}", e))?;
    let v: serde_json::Value = resp.into_json().map_err(|e| format!("签到响应解析失败: {}", e))?;
    let code = business_code(&v);
    if code == 710010702 {
        return Ok(serde_json::json!({
            "ok": false, "needBrowser": true,
            "message": "签到需要活动页签名，请使用「立即签到」由官方页面提交",
        }));
    }
    assert_business(&v, "签到")?;
    let claimed = parse_claim_result(&v)?;
    Ok(serde_json::json!({
        "ok": claimed.success,
        "needBrowser": !claimed.success,
        "reward": claimed.reward,
        "idempotent": claimed.idempotent,
    }))
}

/// 账号稳定身份。导入备份时要靠它按用户 ID 合并，而不是相信备份里的昵称。
#[derive(Debug, Clone, Default)]
pub struct IdentitySnapshot {
    pub user_id: String,
    pub nickname: String,
}

fn pick_str(v: &serde_json::Value, paths: &[&str]) -> String {
    for p in paths {
        if let Some(s) = v.pointer(p).and_then(|x| x.as_str()) {
            if !s.is_empty() {
                return s.to_string();
            }
        }
    }
    String::new()
}

/// 读取上游确认的账号身份。user_id 不存在时返回 Err（游客态不会通过）。
pub fn fetch_identity(session: &Session) -> Result<IdentitySnapshot, String> {
    if !session.has_session() {
        return Err("缺少 sessionid，请重新登录".into());
    }
    let url = build_url(ACCOUNT_PATH, session);
    let resp = apply_headers(ureq::get(&url), session, false)
        .timeout(std::time::Duration::from_secs(10))
        .call()
        .map_err(|e| format!("账号身份请求失败: {}", e))?;
    let v: serde_json::Value = resp.into_json().map_err(|e| format!("账号身份解析失败: {}", e))?;
    assert_business(&v, "账号身份查询")?;
    let user_id = pick_str(&v, &[
        "/data/user_id_str", "/data/user_id", "/data/uid",
        "/data/user_info/user_id_str", "/data/user_info/user_id", "/data/user_info/uid",
    ]);
    if user_id.is_empty() || user_id.len() > 200 || user_id.chars().any(|c| c.is_control()) {
        return Err("豆包未确认该会话的稳定用户身份，请重新登录".into());
    }
    Ok(IdentitySnapshot {
        user_id,
        nickname: pick_str(&v, &[
            "/data/name", "/data/nickname", "/data/screen_name",
            "/data/user_info/name", "/data/user_info/nickname", "/data/user_info/screen_name",
        ]),
    })
}

/// 读取账号昵称，仅用于管理页显示。失败不影响额度与对话。
pub fn fetch_account_name(session: &Session) -> Option<String> {
    fetch_identity(session).ok().map(|i| i.nickname).filter(|s| !s.is_empty())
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

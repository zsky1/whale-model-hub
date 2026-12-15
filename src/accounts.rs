//! 账号池：从 DSH vault 加载账号、错误分类、限流自动换号（同模型）
//! 错误分类与出池/回池语义移植自 dsh-connect-workbuddy。
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn now_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64 }

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VaultAuth {
    access_token: String,
    #[serde(default)] refresh_token: String,
    #[serde(default)] expires_at: u64,
    #[serde(default)] domain: String,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VaultAccount {
    #[serde(default)] uid: String,
    #[serde(default)] nickname: String,
    #[serde(default)] uin: String,
    #[serde(default)] enterprise_id: String,
    #[serde(default)] enterprise_user_name: String,
    #[serde(default)] display_name: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VaultDoc {
    #[serde(default)] account_id: String,
    auth: VaultAuth,
    #[serde(default)] account: VaultAccount,
}

#[derive(Debug, Clone)]
pub struct Account {
    pub id: String,
    /// 所属通道：workbuddy / doubao。旧数据默认 workbuddy。
    pub provider: String,
    pub region: String,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: u64,
    pub domain: String,
    pub uid: String,
    pub enterprise_id: String,
    pub nickname: String,
    /// 剩余积分（只读余额），None=未读
    pub credits: Option<f64>,
    /// 积分最近到期时间 ms
    pub credit_expiry: u64,
    /// 凭据新鲜度：上游最后签发时间
    pub last_refresh_at: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountView {
    pub id: String,
    pub nickname: String,
    /// 通道标识，管理页据此分组
    pub provider: String,
    pub region: String,
    pub usable: bool,
    pub cooldown_until: Option<String>,
    pub last_error: Option<String>,
    #[serde(default)]
    pub credits: Option<f64>,
    #[serde(default)]
    pub credit_expiry: Option<String>,
    #[serde(default)]
    pub in_pool: bool,
    /// 是否网关当前优先使用的账号（ranked 第一）
    pub current_use: bool,
    /// 是否自动排序入池（池按积分/凭据新鲜度自动排序）
    pub auto_sort: bool,
    /// 最近一次测试/成功时间（RFC3339）；前端显示"测得 · N 分钟前"
    pub last_tested: Option<String>,
    /// 余额/积分最近一次真实更新时间（RFC3339），由 5 分钟定时任务落盘
    pub last_updated: Option<String>,
    /// 限流还剩多少小时（向上取整，仅 cooldown 中有效）
    pub limited_hours: Option<u32>,
    /// 限流恢复的本地时间文本（如 "12/13 00:00"）
    pub recover_at: Option<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
struct State {
    cooldown_until: u64,
    last_error: Option<String>,
    last_success: u64,
    /// 最近一次探测时间（成功或失败都记），用于前端显示"测得 · N 分钟前"
    last_checked: u64,
    /// 停权：只能手动测试回池（凭据被拒/模型不存在/账号受限）
    bench_manual: bool,
    /// 积分耗尽：需正余额证据才回池
    exhausted: bool,
    /// 剩余积分/余额（落盘，重启后不再丢失）
    credits: Option<f64>,
    /// 积分最近到期时间 ms
    credit_expiry: u64,
    /// 余额/状态最近一次真实更新时间 ms（定时刷新写入）
    last_updated: u64,
}

/// 持久化账号运行时状态（限流/停权/测试时间），使重启后仍能看到限流。
fn load_states() -> HashMap<String, State> {
    let path = crate::config::account_states_path();
    match fs::read_to_string(&path) {
        Ok(t) => serde_json::from_str::<HashMap<String, State>>(&t).unwrap_or_default(),
        Err(_) => HashMap::new(),
    }
}
fn save_states(states: &HashMap<String, State>) {
    let path = crate::config::account_states_path();
    if let Some(parent) = path.parent() { let _ = fs::create_dir_all(parent); }
    if let Ok(t) = serde_json::to_string_pretty(states) { let _ = fs::write(path, t); }
}

/// 上游错误分类。是否换号的语义见 failover_worthy。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    HardCredit, SoftRate, ModelBusy, SessionDead, PolicyReject, AccountRestricted,
    ChannelReject, ModelNotFound, ModelQueue, NotFound, GatewayAuth, Server, Client,
    /// 模型级频率限制（如 6004「切换其他模型继续使用」）：账号本身有效，
    /// 仅当前模型此刻超限。换账号/换模型即可用，不应把账号整体拉黑到重置时间。
    ModelRate,
    /// 上游通道不支持当前输入形态（如 11133 unsupported_image_format）：
    /// 同一请求在别的账号/通道可用，必须换号重试，不能当作 Client 直接失败。
    UnsupportedFormat,
}
use Kind::*;

fn states_code(body: &str, code: &str) -> bool {
    body.contains(&format!("\"code\":{}", code)) || body.contains(&format!("\"code\": {}", code))
        || body.contains(&format!("code\":{}", code)) || body.contains(code)
}

/// 移植参考项目的 classifyUpstreamError 核心判定，顺序有意义，勿随意调换。
pub fn classify(status: u16, text: &str) -> Kind {
    let lower = text.to_lowercase();
    if status == 402 { return HardCredit; }
    if states_code(text, "14018") || lower.contains("credits exhausted") || lower.contains("insufficient credit") {
        return HardCredit;
    }
    if lower.contains("session revoked") || lower.contains("12153") || lower.contains("login expired") {
        return SessionDead;
    }
    // 11140 家族：账号受限 vs 内容策略，靠 displayMsg/displayTips 区分
    if states_code(text, "11140") || lower.contains("unusual activity") {
        if lower.contains("restricted") || text.contains("异常行为") || text.contains("限制使用") {
            return AccountRestricted;
        }
        return PolicyReject;
    }
    if lower.contains("content policy") || text.contains("内容安全") || text.contains("违规") {
        return PolicyReject;
    }
    if states_code(text, "11128") || lower.contains("unapproved channel") || text.contains("渠道校验") {
        return ChannelReject;
    }
    if states_code(text, "14003") || lower.contains("switch to a less busy") {
        return ModelBusy;
    }
    if states_code(text, "11102") || lower.contains("model not found") {
        return ModelNotFound;
    }
    if states_code(text, "6020") || states_code(text, "6021") || states_code(text, "6022") || lower.contains("queue") {
        return ModelQueue;
    }
    // 6004「使用量超出频率限制 / 切换其他模型继续使用」是模型级软限制：
    // 账号凭据有效、其它模型仍可用，绝不能当作账号级限流拉黑到重置时间。
    // 没有明确账号级限流信号（账号受限/积分耗尽/会话失效）时一律归为 ModelRate。
    if states_code(text, "6004") || lower.contains("frequency limit") || lower.contains("rate limit")
        || lower.contains("切换其他模型") || lower.contains("switch to another model") {
        return ModelRate;
    }
    // 11133 unsupported_image_format：部分上游通道不接受 base64 图片，
    // 但同一请求换个账号通道就能识别（实测 Xuhuichao/奋斗 可用）。必须换号重试。
    if states_code(text, "11133") || lower.contains("unsupported_image_format")
        || lower.contains("unsupported image format") {
        return UnsupportedFormat;
    }
    match status {
        429 => SoftRate,
        404 => NotFound,
        401 | 403 => if lower.contains("<html") { GatewayAuth } else { SessionDead },
        s if s >= 500 || s == 0 => Server,
        _ => Client,
    }
}

/// 是否值得换号。模型/请求本身的问题换号无意义。
pub fn failover_worthy(k: Kind) -> bool {
    // 模型级限流换号有意义：别的账号此刻可能还有该模型额度。
    // UnsupportedFormat 也必须换号：部分通道不支持图片输入，换个通道即可识别。
    !matches!(k, Client | ModelBusy | PolicyReject | ModelNotFound | ModelQueue | NotFound | ChannelReject)
}

pub fn kind_name(k: Kind) -> &'static str {
    match k {
        HardCredit => "hard_credit", SoftRate => "soft_rate", ModelBusy => "model_busy",
        SessionDead => "session_dead", PolicyReject => "policy_reject",
        AccountRestricted => "account_restricted", ChannelReject => "channel_reject",
        ModelNotFound => "model_not_found", ModelQueue => "model_queue", NotFound => "not_found",
        GatewayAuth => "gateway_auth", Server => "server", Client => "client",
        ModelRate => "model_rate", UnsupportedFormat => "unsupported_format",
    }
}

/// 从错误体解析重置时间（支持 "YYYY-MM-DD HH:MM:SS"，按 UTC+8）。
pub fn parse_reset_ms(text: &str) -> Option<u64> {
    let b = text.as_bytes();
    for i in 0..b.len().saturating_sub(19) {
        // get() 在非字符边界返回 None，避免中文等 UTF-8 多字节字符导致切片 panic
        let s = match text.get(i..i + 19) { Some(v) => v, None => continue };
        let bs = s.as_bytes();
        if bs.get(4) == Some(&b'-') && bs.get(7) == Some(&b'-') && bs.get(10) == Some(&b' ')
            && bs.get(13) == Some(&b':') && bs.get(16) == Some(&b':') {
            if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S") {
                return Some((dt.and_utc().timestamp_millis() - 8 * 3600 * 1000) as u64);
            }
        }
    }
    None
}

pub struct AccountPool {
    pub accounts: Vec<Account>,
    states: HashMap<String, State>,
    /// 勾选进池的账号 id；空集表示全部账号（兼容旧行为），但显式勾选优先
    pub pool_members: Vec<String>,
    /// 池开关：关闭则不自动换号
    pub pool_enabled: bool,
    /// 积分安全线：余额低于此值跳过
    pub safety_line: f64,
}

impl AccountPool {
    /// 构造只含一个账号的临时池，用于单账号连通性测试（绕过冷却强制测）
    pub fn single_for_test(a: Account) -> Self {
        Self {
            accounts: vec![a], states: std::collections::HashMap::new(),
            pool_members: vec![], pool_enabled: true, safety_line: 0.0,
        }
    }

    /// 删除账号：把凭据文件移入回收站（可恢复），并从内存池移除、清运行状态。
    /// 返回被移动的凭据文件名（便于提示与恢复）。
    pub fn delete_account(&mut self, id: &str) -> Result<String, String> {
        let acct = self.accounts.iter().find(|a| a.id == id)
            .cloned().ok_or_else(|| "账号不存在".to_string())?;
        let dir = crate::config::credentials_dir(&acct.region);
        let trash = crate::config::credentials_trash_dir(&acct.region);

        // 找到该 id 对应的凭据文件：优先用文件名匹配，其次解析 account_id
        let mut matched: Option<std::path::PathBuf> = None;
        let direct = dir.join(format!("{}.json", id));
        if direct.is_file() {
            matched = Some(direct);
        } else {
            if let Ok(rd) = fs::read_dir(&dir) {
                for e in rd.flatten() {
                    let p = e.path();
                    if !p.is_file() { continue; }
                    let name = p.file_name().unwrap_or_default().to_string_lossy().to_string();
                    if !name.ends_with(".json") { continue; }
                    let doc: Option<VaultDoc> = fs::read_to_string(&p).ok()
                        .and_then(|t| serde_json::from_str(&t).ok());
                    let fid = doc.as_ref().and_then(|d| {
                        if d.account_id.is_empty() {
                            Some(name.trim_end_matches(".json").to_string())
                        } else { Some(d.account_id.clone()) }
                    }).unwrap_or_default();
                    if fid == id { matched = Some(p.clone()); break; }
                }
            }
        }
        let src = matched.ok_or_else(|| "未找到该账号的凭据文件".to_string())?;
        let name = src.file_name().unwrap_or_default().to_string_lossy().to_string();
        let dest = trash.join(&name);
        if dest.exists() { let _ = fs::remove_file(&dest); }
        fs::rename(&src, &dest).map_err(|e| format!("移动凭据到回收站失败: {}", e))?;

        // 从内存池移除 + 更新入池成员 + 清运行状态
        self.accounts.retain(|a| a.id != id);
        self.pool_members.retain(|m| m != id);
        self.states.remove(id);
        save_states(&self.states);
        crate::logging::info("accounts", &format!("delete_account id={} moved {:?} -> {:?}", id, name, dest.display()));
        Ok(name)
    }

    pub fn load(regions: &[String]) -> Self {
        let cred_root = crate::config::workbuddy_dir().join("credentials");
        crate::logging::info("accounts", &format!("load start, credentials={}, regions={:?}", cred_root.display(), regions));
        let mut accounts = Vec::new();
        for region in regions {
            let dir = crate::config::credentials_dir(region);
            let entries = match fs::read_dir(&dir) {
                Ok(en) => en,
                Err(e) => { crate::logging::error("accounts", &format!("read_dir failed: {} => {}", dir.display(), e)); continue; }
            };
            let mut json_seen = 0;
            let mut parse_failed = 0;
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if !name.ends_with(".json") || name.starts_with('.') { continue; }
                json_seen += 1;
                let text = match fs::read_to_string(e.path()) {
                    Ok(t) => t,
                    Err(err) => { crate::logging::error("accounts", &format!("read file failed: {} => {}", name, err)); continue; }
                };
                let doc = match serde_json::from_str::<VaultDoc>(&text) {
                    Ok(d) => d,
                    Err(err) => {
                        parse_failed += 1;
                        // 绝不打印 token 内容（新版凭据可能是加密信封）
                        crate::logging::error("accounts", &format!("parse json failed: {} => {}", name, err));
                        continue;
                    }
                };
                if doc.auth.access_token.is_empty() { crate::logging::warn("accounts", &format!("skip empty token: {}", name)); continue; }
                let uid = if doc.account.uid.is_empty() { doc.account.uin.clone() } else { doc.account.uid.clone() };
                let nickname = if !doc.account.display_name.is_empty() { doc.account.display_name.clone() }
                    else if !doc.account.nickname.is_empty() { doc.account.nickname.clone() }
                    else if !doc.account.enterprise_user_name.is_empty() { doc.account.enterprise_user_name.clone() }
                    else { doc.account.uin.clone() };
                accounts.push(Account {
                    id: if doc.account_id.is_empty() { name.trim_end_matches(".json").into() } else { doc.account_id },
                    provider: "workbuddy".into(),
                    region: region.clone(),
                    access_token: doc.auth.access_token,
                    refresh_token: doc.auth.refresh_token,
                    expires_at: doc.auth.expires_at,
                    domain: doc.auth.domain,
                    uid,
                    enterprise_id: doc.account.enterprise_id,
                    nickname,
                    credits: None, credit_expiry: 0, last_refresh_at: 0,
                });
            }
            crate::logging::info("accounts", &format!("region={} json_seen={} parse_failed={} loaded={}", region, json_seen, parse_failed, accounts.len()));
        }
        crate::logging::info("accounts", &format!("load done, total={}", accounts.len()));
        let states = load_states();
        if !states.is_empty() { crate::logging::info("accounts", &format!("restored {} runtime states", states.len())); }
        // 把落盘的余额/积分/到期时间回填到账号，重启后不再回到"未读取"状态。
        for a in &mut accounts {
            if let Some(s) = states.get(&a.id) {
                if s.credits.is_some() { a.credits = s.credits; }
                if s.credit_expiry > 0 { a.credit_expiry = s.credit_expiry; }
                if s.last_updated > 0 { a.last_refresh_at = s.last_updated; }
            }
        }
        Self { accounts, states, pool_members: vec![], pool_enabled: true, safety_line: 0.0 }
    }

    /// 增量重扫凭据目录：移除已删除账号、加入新账号，但保留现有账号的内存运行时数据
    /// （积分/到期时间/凭据新鲜度）与当前池配置。返回新发现的账号 id。
    ///
    /// 注意：不要用 `*pool = AccountPool::load(..)` 整体替换，那会丢掉积分等
    /// 只存在于内存里的真实数据，导致重新扫描后页面积分/状态显示回退。
    pub fn rescan(&mut self, regions: &[String]) -> Vec<String> {
        let fresh = Self::load(regions);
        let fresh_ids: Vec<String> = fresh.accounts.iter().map(|a| a.id.clone()).collect();
        let mut runtime: HashMap<String, (Option<f64>, u64, u64)> = HashMap::new();
        for a in &self.accounts {
            runtime.insert(a.id.clone(), (a.credits, a.credit_expiry, a.last_refresh_at));
        }
        let mut merged = Vec::new();
        let mut new_ids = Vec::new();
        for mut a in fresh.accounts {
            if let Some((credits, expiry, refreshed)) = runtime.remove(&a.id) {
                a.credits = credits;
                a.credit_expiry = expiry;
                a.last_refresh_at = refreshed;
            } else {
                new_ids.push(a.id.clone());
            }
            merged.push(a);
        }
        self.accounts = merged;
        // 状态以磁盘为准：所有变更都已同步持久化
        self.states = fresh.states;
        self.pool_members.retain(|id| fresh_ids.contains(id));
        // 新发现账号（扫码登录 / 导入凭据）默认自动入池。
        // 否则当 pool_members 非空（用户曾勾选过账号）时，新账号 in_pool=false，
        // 既不参与自动换号，页面也看不到它入池 —— 表现为"扫码后没进池 / 导入没成功"。
        if !self.pool_members.is_empty() {
            for id in &new_ids {
                if !self.pool_members.contains(id) { self.pool_members.push(id.clone()); }
            }
        }
        // pool_members 为空表示"全部入池"，无需改动；非空时新账号已加入。
        crate::logging::info("accounts", &format!("rescan: {} accounts, {} new", fresh_ids.len(), new_ids.len()));
        new_ids
    }

    /// 从未做过真实探测的账号：新扫码入池的账号默认 usable=true 只是"还没查过"，
    /// 必须实际请求一次上游才能知道是否限流。
    pub fn needs_probe(&self, id: &str) -> bool {
        match self.states.get(id) {
            None => true,
            Some(s) => s.last_success == 0 && s.last_checked == 0,
        }
    }

    /// 已知不可用（冷却中/停权/积分耗尽）。定时探测跳过这些账号，
    /// 等冷却到期后再真实请求，避免无谓消耗上游额度。
    pub fn is_unavailable_known(&self, id: &str) -> bool {
        let now = now_ms();
        match self.states.get(id) {
            None => false,
            Some(s) => s.cooldown_until > now || s.bench_manual || s.exhausted,
        }
    }

    /// 排序：可用优先 → 有余额且低于安全线的跳过 → 积分高 → 凭据新。
    /// 返回参与轮换的候选（池内成员）。
    pub fn ranked(&self) -> Vec<Account> {
        let now = now_ms();
        let mut list: Vec<Account> = self.accounts.iter().filter(|a| {
            // 池成员约束：显式勾选时只保留成员；pool_enabled=false 时用全部账号（手动模式）
            if self.pool_enabled && !self.pool_members.is_empty() && !self.pool_members.contains(&a.id) { return false; }
            let s = match self.states.get(&a.id) { Some(x) => x, None => return true };
            if s.bench_manual || s.cooldown_until > now || s.exhausted { return false; }
            if self.safety_line > 0.0 {
                if let Some(c) = a.credits { if c < self.safety_line { return false; } }
            }
            true
        }).cloned().collect();

        list.sort_by(|a, b| {
            let now = now_ms();
            let sa = self.states.get(&a.id); let sb = self.states.get(&b.id);
            let ca = sa.map_or(0, |s| if s.cooldown_until > now { 1 } else { 0 });
            let cb = sb.map_or(0, |s| if s.cooldown_until > now { 1 } else { 0 });
            ca.cmp(&cb)
                // 积分高者优先
                .then_with(|| b.credits.unwrap_or(0.0).partial_cmp(&a.credits.unwrap_or(0.0)).unwrap_or(std::cmp::Ordering::Equal))
                // 凭据更新鲜优先
                .then_with(|| b.last_refresh_at.cmp(&a.last_refresh_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        list
    }

    pub fn record_failure(&mut self, id: &str, kind: Kind, reset_ms: Option<u64>) {
        let s = self.states.entry(id.to_string()).or_default();
        s.last_error = Some(kind_name(kind).to_string());
        match kind {
            // 限流/频率限制：一律尊重上游 resetAt。带明确恢复时间的（如
            // 6004「次日 00:05 重置」）按真实时间冷却；没有 resetAt 才用默认 30 分钟。
            // 误判的短冷却靠「重新探测」纠正 —— 见 probe_all_accounts / accounts/refresh。
            SoftRate | HardCredit | ModelRate => {
                s.cooldown_until = reset_ms.unwrap_or_else(|| now_ms() + 30 * 60 * 1000);
                if kind == HardCredit { s.exhausted = true; }
            }
            AccountRestricted | SessionDead => {
                s.bench_manual = true;
                s.cooldown_until = now_ms() + 30 * 60 * 1000;
            }
            Server => { s.cooldown_until = now_ms() + 30 * 60 * 1000; }
            GatewayAuth => { s.cooldown_until = now_ms() + 5 * 60 * 1000; }
            _ => {}
        }
        self.persist();
    }

    fn persist(&self) { save_states(&self.states); }

    /// 把另一个池（单账号探测池）里指定账号的状态合并回本池，
    /// 保留探测时解析出的正确错误分类与恢复时间（reset_ms）。
    pub fn merge_state_from(&mut self, id: &str, other: &AccountPool) {
        if let Some(s) = other.states.get(id) {
            let mut s = s.clone();
            s.last_checked = now_ms();
            self.states.insert(id.to_string(), s);
            self.persist();
        }
    }

    pub fn record_success(&mut self, id: &str) {
        let s = self.states.entry(id.to_string()).or_default();
        let now = now_ms();
        s.last_success = now;
        s.last_checked = now;
        s.last_error = None;
        s.cooldown_until = 0;
        s.bench_manual = false;
        s.exhausted = false;
        self.persist();
    }

    /// 余额到账：清除积分耗尽标记（回池），不伪造测试成功。
    pub fn record_credit_recovery(&mut self, id: &str, credits: f64) {
        self.update_credits(id, credits, 0);
    }

    /// 更新余额与到期时间，并重置"积分耗尽"标记（余额 > 0 时）。
    /// 余额/到期时间/更新时间一并写入运行时状态落盘，重启后不丢。
    pub fn update_credits(&mut self, id: &str, credits: f64, expiry_ms: u64) {
        let now = now_ms();
        if let Some(a) = self.accounts.iter_mut().find(|a| a.id == id) {
            a.credits = Some(credits);
            if expiry_ms > 0 { a.credit_expiry = expiry_ms; }
            a.last_refresh_at = now;
        }
        let s = self.states.entry(id.to_string()).or_default();
        s.credits = Some(credits);
        if expiry_ms > 0 { s.credit_expiry = expiry_ms; }
        s.last_updated = now;
        if credits > 0.0 {
            s.exhausted = false;
            s.last_error = None;
        }
        self.persist();
    }

    pub fn all_accounts_unavailable(&self) -> bool { self.ranked().is_empty() }

    pub fn view(&self) -> Vec<AccountView> {
        let now = now_ms();
        // 网关实际优先使用的账号 = ranked() 第一（与 upstream.rs 选号一致）
        let current_id = self.ranked().first().map(|a| a.id.clone());
        self.accounts.iter().map(|a| {
            let s = self.states.get(&a.id);
            let cool = s.map_or(0, |x| x.cooldown_until);
            let bench = s.map_or(false, |x| x.bench_manual || x.exhausted);
            let in_pool = self.pool_members.is_empty() || self.pool_members.contains(&a.id);
            let limiting = cool > now;
            let hours = if limiting {
                Some(((cool - now + 3_599_999) / 3_600_000) as u32)
            } else { None };
            let recover = if limiting {
                chrono::DateTime::from_timestamp_millis(cool as i64)
                    .map(|d| d.with_timezone(&chrono::Local).format("%m/%d %H:%M").to_string())
            } else { None };
            let last_ok = s.map_or(0, |x| x.last_success.max(x.last_checked));
            AccountView {
                id: a.id.clone(), nickname: a.nickname.clone(), provider: a.provider.clone(), region: a.region.clone(),
                usable: cool <= now && !bench,
                cooldown_until: if limiting {
                    Some(chrono::DateTime::from_timestamp_millis(cool as i64).map(|d| d.to_rfc3339()).unwrap_or_default())
                } else { None },
                last_error: s.and_then(|x| x.last_error.clone()),
                credits: a.credits,
                credit_expiry: if a.credit_expiry > 0 {
                    chrono::DateTime::from_timestamp_millis(a.credit_expiry as i64).map(|d| d.to_rfc3339())
                } else { None },
                in_pool,
                current_use: current_id.as_deref() == Some(a.id.as_str()),
                auto_sort: in_pool,
                last_tested: if last_ok > 0 {
                    chrono::DateTime::from_timestamp_millis(last_ok as i64).map(|d| d.to_rfc3339())
                } else { None },
                last_updated: s.and_then(|x| if x.last_updated > 0 {
                    chrono::DateTime::from_timestamp_millis(x.last_updated as i64).map(|d| d.to_rfc3339())
                } else { None }),
                limited_hours: hours,
                recover_at: recover,
            }
        }).collect()
    }
}

//! 豆包（Doubao）通道 —— 与 WorkBuddy 完全独立的第二套账号体系。
//!
//! 独立性体现在三处，任何一处都不能复用 WorkBuddy 的实现：
//!   1. 凭据：WorkBuddy 是 OAuth access_token，豆包是浏览器 Cookie 会话；
//!   2. 上游：WorkBuddy 走 OpenAI 形 `/v2/chat/completions`，
//!      豆包走私有 `/chat/completion`（非标准三行块 SSE）；
//!   3. 失败语义：豆包把「风控验证 / 会话失效 / 额度窗口耗尽」分开计算，
//!      不能套用 WorkBuddy 的 16 种分类。
//!
//! 对外仍然只有一个入口和一套 API 密钥：路由层按模型名把请求分到本模块。
//!
//! 本文件在 M1 阶段只提供账号池骨架与持久化，登录 / 额度 / 对话在后续里程碑补全。

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

/// 通道标识，写进模型路由与用量记录。
pub const PROVIDER: &str = "doubao";

/// 对外模型名前缀：`doubao/seed-lite-7b`。
pub const MODEL_PREFIX: &str = "doubao/";

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

/// 浏览器请求身份。
///
/// 豆包风控把「Cookie 来自网页登录」和「请求头长着桌面客户端」视为错配，
/// 这正是 710022004 的典型成因。所以登录时抓到的身份必须原样随请求发出。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoubaoFingerprint {
    #[serde(default)]
    pub user_agent: String,
    #[serde(default)]
    pub referer: String,
    #[serde(default)]
    pub sec_ch_ua: String,
    /// 登录页 URL 上的非敏感查询参数（aid / device_id / web_id 等）。
    #[serde(default)]
    pub query: HashMap<String, String>,
}

/// 签到快照。按北京时间记日，"待核对" 的账号自动签到会跳过，避免重复提交。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DoubaoCheckin {
    pub date: String,
    /// success / already / unavailable / pending / error
    pub status: String,
    pub reward: f64,
    pub attempts: u32,
    pub checked_at: u64,
    pub code: String,
    pub message: String,
    pub needs_review: bool,
}

/// 北京时间当天日期（YYYY-MM-DD）。签到自动任务、重试上限都按这个日期计算。
pub fn beijing_today() -> String {
    let tz = chrono::FixedOffset::east_opt(8 * 3600).unwrap_or_else(|| chrono::FixedOffset::east_opt(0).unwrap());
    chrono::Utc::now().with_timezone(&tz).format("%Y-%m-%d").to_string()
}

/// 豆包账号。凭据本体不在这里，落盘时单独密封。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoubaoAccount {
    pub id: String,
    #[serde(default)]
    pub nickname: String,
    /// 上游确认过的稳定用户 ID；导入备份按它合并，签到按它核对浏览器身份
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub logged_in: bool,
    #[serde(default)]
    pub fingerprint: DoubaoFingerprint,
    #[serde(default)]
    pub checkin: DoubaoCheckin,
    /// 套餐名，如「标准套餐」
    #[serde(default)]
    pub plan: String,
    /// 套餐积分（window_type = 4）
    #[serde(default)]
    pub package_used: f64,
    #[serde(default)]
    pub package_total: f64,
    #[serde(default)]
    pub package_resets_at: u64,
    /// 活动赠送额度（window_type = 3）
    #[serde(default)]
    pub incentive_used: f64,
    #[serde(default)]
    pub incentive_total: f64,
    #[serde(default)]
    pub incentive_expires_at: u64,
    /// 上游回报所有额度窗口均已耗尽
    #[serde(default)]
    pub exhausted: bool,
    /// 套餐 + 活动赠送的可用积分
    #[serde(default)]
    pub available: f64,
    /// 7 天内将过期的活动积分
    #[serde(default)]
    pub expiring_soon: f64,
    #[serde(default)]
    pub last_checked: u64,
    #[serde(default)]
    pub created_at: u64,
}

/// 账号运行时状态（冷却 / 最近错误）。与 WorkBuddy 的 account-states 分开存放。
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DoubaoAccountState {
    cooldown_until: u64,
    last_error: Option<String>,
    last_success: u64,
    last_checked: u64,
}

/// 豆包账号池。
pub struct DoubaoPool {
    pub accounts: Vec<DoubaoAccount>,
    states: HashMap<String, DoubaoAccountState>,
    /// 勾选入池的账号 id；空集表示全部
    pub pool_members: Vec<String>,
    pub pool_enabled: bool,
}

impl Default for DoubaoPool {
    fn default() -> Self {
        Self { accounts: Vec::new(), states: HashMap::new(), pool_members: Vec::new(), pool_enabled: true }
    }
}

impl DoubaoPool {
    /// 从数据目录加载。凭据文件损坏时保留其余账号，绝不整体清空。
    pub fn load() -> Self {
        let mut pool = Self::default();
        let path = crate::config::doubao_accounts_path();
        if let Ok(text) = fs::read_to_string(&path) {
            if let Ok(accounts) = serde_json::from_str::<Vec<DoubaoAccount>>(&text) {
                pool.accounts = accounts;
            } else {
                crate::logging::warn("doubao", "accounts.json 解析失败，保留空池");
            }
        }
        if let Ok(text) = fs::read_to_string(crate::config::doubao_states_path()) {
            pool.states = serde_json::from_str(&text).unwrap_or_default();
        }
        pool
    }

    /// 原子落盘（写临时文件再 rename），避免崩溃写坏账号列表。
    pub fn save(&self) {
        let path = crate::config::doubao_accounts_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string_pretty(&self.accounts) {
            let tmp = path.with_extension("tmp");
            if fs::write(&tmp, text).is_ok() {
                let _ = fs::rename(&tmp, &path);
            }
        }
        let _ = fs::write(
            crate::config::doubao_states_path(),
            serde_json::to_string_pretty(&self.states).unwrap_or_else(|_| "{}".into()),
        );
    }

    /// 面向管理页的只读视图。不含任何凭据字段。
    pub fn view(&self) -> Vec<serde_json::Value> {
        let now = now_ms();
        self.accounts
            .iter()
            .map(|a| {
                let st = self.states.get(&a.id);
                let cooldown = st.map(|s| s.cooldown_until).unwrap_or(0);
                let cooling = cooldown > now;
                serde_json::json!({
                    "id": a.id,
                    "nickname": a.nickname,
                    "userId": a.user_id,
                    "provider": PROVIDER,
                    "loggedIn": a.logged_in,
                    "usable": a.logged_in && !cooling && !a.exhausted,
                    "plan": a.plan,
                    "packageUsed": a.package_used,
                    "packageTotal": a.package_total,
                    "packageResetsAt": a.package_resets_at,
                    "incentiveUsed": a.incentive_used,
                    "incentiveTotal": a.incentive_total,
                    "incentiveExpiresAt": a.incentive_expires_at,
                    "available": a.available,
                    "expiringSoon": a.expiring_soon,
                    "exhausted": a.exhausted,
                    "cooldownUntil": if cooling { Some(cooldown) } else { None },
                    "lastError": st.and_then(|s| s.last_error.clone()),
                    "lastChecked": a.last_checked,
                    "checkin": {
                        "date": &a.checkin.date,
                        "status": &a.checkin.status,
                        "reward": a.checkin.reward,
                        "attempts": a.checkin.attempts,
                        "checkedAt": a.checkin.checked_at,
                        "code": &a.checkin.code,
                        "message": &a.checkin.message,
                        "needsReview": a.checkin.needs_review,
                    },
                    "inPool": self.pool_members.is_empty() || self.pool_members.contains(&a.id),
                    "createdAt": a.created_at,
                })
            })
            .collect()
    }

    pub fn len(&self) -> usize {
        self.accounts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty()
    }

    /// 新增或按 id 更新账号（登录成功后调用）。
    pub fn upsert(&mut self, account: DoubaoAccount) {
        match self.accounts.iter_mut().find(|a| a.id == account.id) {
            Some(slot) => {
                let created = slot.created_at;
                *slot = account;
                slot.created_at = created;
            }
            None => {
                let mut a = account;
                if a.created_at == 0 {
                    a.created_at = now_ms();
                }
                // 新账号默认入池，避免用户还要手动勾一次
                if !self.pool_members.is_empty() {
                    self.pool_members.push(a.id.clone());
                }
                self.accounts.push(a);
            }
        }
        self.save();
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.accounts.len();
        self.accounts.retain(|a| a.id != id);
        self.pool_members.retain(|m| m != id);
        self.states.remove(id);
        self.save();
        before != self.accounts.len()
    }

    /// 用一次额度读数刷新账号字段（不触碰凭据）。
    pub fn update_quota(&mut self, id: &str, q: &crate::doubao_api::QuotaSnapshot) {
        if let Some(a) = self.accounts.iter_mut().find(|a| a.id == id) {
            a.plan = q.plan.clone();
            a.package_used = q.package_used;
            a.package_total = q.package_total;
            a.package_resets_at = q.package_resets_at;
            a.incentive_used = q.incentive_used;
            a.incentive_total = q.incentive_total;
            a.incentive_expires_at = q.incentive_expires_at;
            a.exhausted = q.exhausted;
            a.available = q.available;
            a.expiring_soon = q.expiring_soon;
            a.logged_in = true;
            a.last_checked = now_ms();
        }
        self.save();
    }

    /// 写入签到结果。跨天自动重置尝试次数；"待核对" 会一直保留到用户手动检查。
    pub fn update_checkin(&mut self, id: &str, outcome: &crate::doubao_checkin::CheckinOutcome) {
        let Some(a) = self.accounts.iter_mut().find(|a| a.id == id) else { return };
        let today = beijing_today();
        let same_day = a.checkin.date == today;
        let mut next = outcome.to_record(today.as_str());
        if same_day {
            next.attempts = a.checkin.attempts.saturating_add(if outcome.counts_as_attempt() { 1 } else { 0 });
            // "今日已签" 与成功领取都保留首次奖励值，避免二次签到把奖励显示成 0
            if (outcome.status == "already" || outcome.status == "success") && a.checkin.reward > 0.0 && next.reward <= 0.0 {
                next.reward = a.checkin.reward;
            }
        }
        a.checkin = next;
        self.save();
    }

    /// 标记账号需要重新登录（会话失效）。
    pub fn mark_session_dead(&mut self, id: &str, reason: &str) {
        if let Some(a) = self.accounts.iter_mut().find(|a| a.id == id) {
            a.logged_in = false;
            a.last_checked = now_ms();
        }
        self.record_failure(id, reason, 0);
    }

    /// 记录一次成功：清除冷却并刷新成功时间。
    pub fn record_success(&mut self, id: &str) {
        let st = self.states.entry(id.to_string()).or_default();
        st.cooldown_until = 0;
        st.last_error = None;
        st.last_success = now_ms();
        st.last_checked = now_ms();
        self.save();
    }

    /// 记录一次失败并设置冷却。
    pub fn record_failure(&mut self, id: &str, message: &str, cooldown_ms: u64) {
        let st = self.states.entry(id.to_string()).or_default();
        st.last_error = Some(message.chars().take(200).collect());
        st.last_checked = now_ms();
        if cooldown_ms > 0 {
            st.cooldown_until = now_ms() + cooldown_ms;
        }
        self.save();
    }

    /// 按可用性排序：已登录、未冷却、未耗尽优先，其次看套餐余量比例。
    pub fn ranked(&self) -> Vec<DoubaoAccount> {
        let now = now_ms();
        let mut list: Vec<DoubaoAccount> = self
            .accounts
            .iter()
            .filter(|a| a.logged_in && !a.exhausted)
            .filter(|a| self.states.get(&a.id).map(|s| s.cooldown_until <= now).unwrap_or(true))
            .cloned()
            .collect();
        list.sort_by(|a, b| {
            let ratio = |x: &DoubaoAccount| {
                if x.package_total > 0.0 {
                    1.0 - (x.package_used / x.package_total).clamp(0.0, 1.0)
                } else {
                    1.0
                }
            };
            ratio(b)
                .partial_cmp(&ratio(a))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        list
    }
}

//! 结构化存储层：API Key（含状态/配额/归属）、用量记录、模型目录、模型可选项。
//! 所有写入都走这里，原子落盘（写临时文件再 rename），避免崩溃写坏。
use crate::config;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{OnceLock, RwLock};
use subtle::ConstantTimeEq;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

fn atomic_write(path: &Path, data: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    {
        let mut f = fs::File::create(&tmp).map_err(|e| e.to_string())?;
        f.write_all(data).map_err(|e| e.to_string())?;
        f.flush().map_err(|e| e.to_string())?;
    }
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}

// ---------------- API Key ----------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiKey {
    pub id: String,
    pub name: String,
    /// SHA-256(presented key)，明文绝不落盘
    pub hash: String,
    /// 前缀（如 sk-1a2b3c…）+ 后4位，仅用于管理页展示，非密钥
    pub fingerprint: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 每分钟请求配额，0=不限
    #[serde(default)]
    pub rpm_limit: u64,
    /// 总 token 配额，0=不限
    #[serde(default)]
    pub token_quota: u64,
    /// 累计消耗 token
    #[serde(default)]
    pub tokens_used: u64,
    /// 累计请求数
    #[serde(default)]
    pub requests: u64,
    pub created_at: u64,
    #[serde(default)]
    pub last_used_at: u64,
    /// 过期时间戳(ms)，0=永不过期
    #[serde(default)]
    pub expires_at: u64,
    /// 受保护密钥：禁止删除，界面单独标识（防止误删重要密钥）
    #[serde(default)]
    pub protected: bool,
}

fn default_true() -> bool { true }

fn default_provider() -> String { "workbuddy".into() }

fn parse_legacy_keys(text: &str) -> Vec<ApiKey> {
    let vals: Vec<serde_json::Value> = serde_json::from_str(text).unwrap_or_default();
    vals.into_iter().filter_map(|v| {
        let hash = v.get("hash")?.as_str()?.to_string();
        let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let fingerprint = if hash.len() >= 8 { format!("…{}", &hash[hash.len()-8..]) } else { hash.clone() };
        Some(ApiKey {
            id: if id.is_empty() { hash.chars().take(12).collect() } else { id },
            name: v.get("name").and_then(|x| x.as_str()).unwrap_or("default").to_string(),
            hash,
            fingerprint,
            enabled: true, rpm_limit: 0, token_quota: 0, tokens_used: 0, requests: 0,
            created_at: v.get("created_at").and_then(|x| x.as_u64()).unwrap_or_else(now_ms),
            last_used_at: 0, expires_at: 0,
            protected: v.get("protected").and_then(|x| x.as_bool()).unwrap_or(false),
        })
    }).collect()
}

pub fn load_keys() -> Vec<ApiKey> {
    // 走内存缓存；热路径无文件 IO。TTL 过期时由 check_key 负责重载。
    keys_cache().read().unwrap().keys.clone()
}

pub fn save_keys(keys: &[ApiKey]) -> Result<(), String> {
    atomic_write(&config::keys_path(), serde_json::to_string_pretty(keys).unwrap().as_bytes())?;
    // 外部（管理接口）改写文件后，让内存缓存失效，下次读自动重载
    invalidate_keys_cache();
    Ok(())
}

pub fn hash_key(raw: &str) -> String { hex::encode(Sha256::digest(raw.as_bytes())) }

pub fn constant_eq(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

// ---------------- API Key 内存缓存 ----------------
// 热路径（每个请求）不再全量读写 api-keys.json：鉴权走内存读，
// 用量在内存累加，按「次数 + 时间」双阈值批量落盘。管理接口改动通过
// invalidate_keys_cache() 主动失效，保证一致性。

struct KeyCache {
    keys: Vec<ApiKey>,
    /// 自上次落盘以来累加的用量变更次数
    dirty: u32,
    /// 上次落盘时间
    flushed_at: Instant,
}

static KEYS_CACHE: OnceLock<RwLock<KeyCache>> = OnceLock::new();
const KEY_FLUSH_DIRTY: u32 = 16;
const KEY_FLUSH_INTERVAL: Duration = Duration::from_secs(5);

fn keys_cache() -> &'static RwLock<KeyCache> {
    KEYS_CACHE.get_or_init(|| RwLock::new(KeyCache {
        keys: load_keys_from_disk(), dirty: 0, flushed_at: Instant::now(),
    }))
}

/// 从磁盘读原始 keys（不经缓存），兼容旧格式。
fn load_keys_from_disk() -> Vec<ApiKey> {
    let text = match fs::read_to_string(config::keys_path()) { Ok(t) => t, Err(_) => return vec![] };
    if let Ok(keys) = serde_json::from_str::<Vec<ApiKey>>(&text) { return keys; }
    parse_legacy_keys(&text)
}

/// 让内存缓存失效并从磁盘重载。管理接口 CRUD 后调用（save_keys 已写过文件，
/// 这里只重载；用量累加路径的脏数据由各自落盘保证不丢）。
pub fn invalidate_keys_cache() {
    let mut c = keys_cache().write().unwrap();
    c.keys = load_keys_from_disk();
    c.dirty = 0;
    c.flushed_at = Instant::now();
}

/// 校验 presented 密钥（内存读，微秒级）。命中且启用且未过期则返回该 key。
pub fn check_key(presented: &str) -> Option<ApiKey> {
    let hash = hash_key(presented);
    let now = now_ms();
    keys_cache().read().unwrap().keys.iter().find(|k| {
        constant_eq(&k.hash, &hash) && k.enabled && (k.expires_at == 0 || k.expires_at > now)
    }).cloned()
}

/// 从 HTTP 头提取密钥：支持 Authorization: Bearer / x-api-key。
pub fn extract_key(headers: &str) -> Option<String> {
    let lower = headers.to_lowercase();
    if let Some(pos) = lower.find("authorization:") {
        let v = headers[pos + 14..].lines().next().unwrap_or("").trim();
        if let Some(k) = v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer ")) {
            return Some(k.trim().to_string());
        }
    }
    if let Some(pos) = lower.find("x-api-key:") {
        let v = headers[pos + 10..].lines().next().unwrap_or("").trim();
        if !v.is_empty() { return Some(v.to_string()); }
    }
    None
}

/// 累计一个 key 的使用（请求数/token/最后使用时间）。
/// 热路径只改内存；达到脏计数/时间阈值时批量落盘，避免每请求全量读写文件。
pub fn bump_key_usage(id: &str, tokens: u64) {
    let cache = keys_cache();
    let mut dirty = 0u32;
    let mut snapshot: Option<Vec<ApiKey>> = None;
    {
        let mut c = cache.write().unwrap();
        if let Some(k) = c.keys.iter_mut().find(|k| k.id == id) {
            k.requests += 1;
            k.tokens_used += tokens;
            k.last_used_at = now_ms();
            c.dirty += 1;
            dirty = c.dirty;
        }
        if dirty >= KEY_FLUSH_DIRTY || c.flushed_at.elapsed() >= KEY_FLUSH_INTERVAL {
            snapshot = Some(c.keys.clone());
            c.dirty = 0;
            c.flushed_at = Instant::now();
        }
    }
    // 落盘放在锁外，避免 IO 持锁阻塞其他请求
    if let Some(keys) = snapshot {
        let _ = atomic_write(&config::keys_path(), serde_json::to_string_pretty(&keys).unwrap().as_bytes());
    }
}

// ---------------- 用量记录 ----------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageEvent {
    pub at: u64,
    /// chat | messages | responses | image | video | search
    pub path: String,
    pub model: String,
    /// 归属 api key 的 id（内部调用为空）
    #[serde(default)]
    pub key_id: String,
    #[serde(default)]
    pub key_name: String,
    /// 本次实际服务的账号昵称
    #[serde(default)]
    pub account: String,
    /// 账号切换/失败过程
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default)]
    pub tokens_in: u64,
    #[serde(default)]
    pub tokens_out: u64,
    #[serde(default)]
    pub success: bool,
    /// 首字节延迟 ms
    #[serde(default)]
    pub first_byte_ms: u64,
    #[serde(default)]
    pub status: u16,
}

/// 兼容旧 usage.jsonl（字段可能缺失），宽容解析。
pub fn load_usage() -> Vec<UsageEvent> {
    let text = fs::read_to_string(config::usage_path()).unwrap_or_default();
    text.lines().filter(|l| !l.is_empty())
        .filter_map(|l| serde_json::from_str::<UsageEvent>(l).ok())
        .collect()
}

pub fn append_usage(ev: &UsageEvent) {
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(config::usage_path()) {
        let _ = writeln!(f, "{}", serde_json::to_string(ev).unwrap());
        let _ = f.flush();
    }
}

pub fn trim_usage(keep: usize) {
    let mut events = load_usage();
    if events.len() <= keep { return; }
    let rest = events.split_off(events.len() - keep);
    let text = rest.iter().map(|e| serde_json::to_string(e).unwrap()).collect::<Vec<_>>().join("\n");
    let _ = atomic_write(&config::usage_path(), format!("{}\n", text).as_bytes());
}

// ---------------- 模型目录与可选项 ----------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogModel {
    pub id: String,
    /// 所属通道：workbuddy / doubao。旧 catalog.json 缺字段时默认 workbuddy。
    #[serde(default = "default_provider")]
    pub provider: String,
    /// 积分倍率（0=免费）
    #[serde(default)]
    pub credit_multiplier: f64,
    #[serde(default)]
    pub supports_images: bool,
    /// 推理档位列表
    #[serde(default)]
    pub tiers: Vec<String>,
    /// 活动徽标
    #[serde(default)]
    pub promos: Vec<serde_json::Value>,
    #[serde(default)]
    pub region: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Catalog {
    #[serde(default)]
    pub models: Vec<CatalogModel>,
    #[serde(default)]
    pub fetched_at: u64,
}

pub fn load_catalog() -> Catalog {
    fs::read_to_string(config::catalog_path()).ok()
        .and_then(|t| serde_json::from_str::<Catalog>(&t).ok())
        .unwrap_or_else(|| Catalog { models: vec![], fetched_at: 0 })
}

pub fn save_catalog(c: &Catalog) -> Result<(), String> {
    atomic_write(&config::catalog_path(), serde_json::to_string_pretty(c).unwrap().as_bytes())
}

/// 模型可选状态（逐模型启用/默认推理档/图片输入/关闭思考），草稿保存后落盘。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelOption {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub default_tier: String,
    #[serde(default)]
    pub image_input: bool,
    #[serde(default)]
    pub off_thinking: bool,
    /// DSH 上下文预算：0=原生窗口
    #[serde(default)]
    pub context_budget: u64,
}
impl Default for ModelOption {
    fn default() -> Self { Self { enabled: true, default_tier: String::new(), image_input: false, off_thinking: false, context_budget: 0 } }
}

pub type ModelOptions = HashMap<String, ModelOption>;

pub fn load_model_options() -> ModelOptions {
    fs::read_to_string(config::models_state_path()).ok()
        .and_then(|t| serde_json::from_str::<ModelOptions>(&t).ok())
        .unwrap_or_default()
}

pub fn save_model_options(m: &ModelOptions) -> Result<(), String> {
    atomic_write(&config::models_state_path(), serde_json::to_string_pretty(m).unwrap().as_bytes())
}

// ---------------- 通用令牌桶（对外 API 主动限流） ----------------

use std::sync::Mutex;
use std::time::Instant;

pub struct RateLimiter {
    inner: Mutex<LimiterInner>,
}
struct LimiterInner {
    rpm_limit: u64,
    tpm_limit: u64,
    concurrency: usize,
    window_start: Instant,
    window_reqs: u64,
    window_tokens: u64,
    in_flight: usize,
}

impl RateLimiter {
    pub fn new(rpm: u64, tpm: u64, concurrency: usize) -> Self {
        Self { inner: Mutex::new(LimiterInner {
            rpm_limit: rpm, tpm_limit: tpm, concurrency,
            window_start: Instant::now(), window_reqs: 0, window_tokens: 0, in_flight: 0,
        }) }
    }
    pub fn update(&self, rpm: u64, tpm: u64, concurrency: usize) {
        let mut s = self.inner.lock().unwrap();
        s.rpm_limit = rpm; s.tpm_limit = tpm; s.concurrency = concurrency;
    }
    /// 尝试获取一个请求槽位。返回 (是否放行, 估算tokens占位seq)。
    pub fn acquire(&self, est_tokens: u64) -> Result<(), &'static str> {
        let mut s = self.inner.lock().unwrap();
        let now = Instant::now();
        if now.duration_since(s.window_start).as_millis() >= 60_000 {
            s.window_start = now; s.window_reqs = 0; s.window_tokens = 0;
        }
        if s.concurrency > 0 && s.in_flight >= s.concurrency { return Err("concurrency"); }
        if s.rpm_limit > 0 && s.window_reqs >= s.rpm_limit { return Err("rpm"); }
        if s.tpm_limit > 0 && s.window_tokens.saturating_add(est_tokens) > s.tpm_limit { return Err("tpm"); }
        s.in_flight += 1; s.window_reqs += 1; s.window_tokens += est_tokens;
        Ok(())
    }
    pub fn release(&self, est_tokens: u64, actual_tokens: u64) {
        let mut s = self.inner.lock().unwrap();
        s.in_flight = s.in_flight.saturating_sub(1);
        // 用实际 token 修正预占
        if actual_tokens > est_tokens {
            s.window_tokens = s.window_tokens.saturating_add(actual_tokens - est_tokens);
        } else {
            s.window_tokens = s.window_tokens.saturating_sub(est_tokens - actual_tokens);
        }
    }
    pub fn snapshot(&self) -> serde_json::Value {
        let s = self.inner.lock().unwrap();
        serde_json::json!({
            "rpm_limit": s.rpm_limit, "tpm_limit": s.tpm_limit, "concurrency": s.concurrency,
            "window_requests": s.window_reqs, "window_tokens": s.window_tokens, "in_flight": s.in_flight,
        })
    }
}

// ================= 活动记录（时间 · 账号 · 动作 · 结果） =================

/// 追加一条活动记录（jsonl，保留最近 500 条）
pub fn log_activity(account: &str, action: &str, ok: bool, detail: &str) {
    let at = now_ms();
    let line = serde_json::json!({"at":at,"account":account,"action":action,"ok":ok,"detail":detail}).to_string();
    let p = config::activity_path();
    let mut lines: Vec<String> = fs::read_to_string(&p).ok()
        .map(|t| t.lines().filter(|l| !l.trim().is_empty()).map(|s| s.to_string()).collect())
        .unwrap_or_default();
    lines.push(line);
    if lines.len() > 500 { lines = lines.split_off(lines.len() - 500); }
    let _ = atomic_write(&p, format!("{}\n", lines.join("\n")).as_bytes());
}

/// 读取最近 n 条活动（新→旧）
pub fn load_activity(n: usize) -> Vec<serde_json::Value> {
    let p = config::activity_path();
    let text = fs::read_to_string(&p).unwrap_or_default();
    let mut out: Vec<serde_json::Value> = text.lines().rev()
        .filter_map(|l| serde_json::from_str(l).ok()).collect();
    if out.len() > n { out.truncate(n); }
    out
}

/// 清空活动记录
pub fn clear_activity() { let _ = atomic_write(&config::activity_path(), b""); }

// ================= 自动运营任务运行状态 =================
// 结构：{"last_run_at":ms,"last_day":"YYYY-MM-DD","last_result":{...},"settings_hash":"..."}

pub fn load_auto_ops() -> serde_json::Value {
    fs::read_to_string(config::auto_ops_path()).ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| serde_json::json!({}))
}

pub fn save_auto_ops(v: &serde_json::Value) {
    let _ = atomic_write(&config::auto_ops_path(), v.to_string().as_bytes());
}

/// 本地日期字符串 YYYY-MM-DD（用于按天去重）
pub fn today_str() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

//! 配置与路径：数据目录可移植（优先 exe 同级 data/，可用 WHALE_DATA_DIR 覆盖）
//! 打包成 exe/dmg 后不依赖任何开发机硬编码路径。
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::sync::OnceLock;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerCfg {
    pub host: String,
    /// 对外统一 API 端口；默认 18900，被占用时自动向后探测
    pub port: u16,
    /// 浏览器管理页端口；默认 18901，与 API 端口分离，绝不共用
    #[serde(default = "default_admin_port")]
    pub admin_port: u16,
    /// 是否允许局域网访问（false=仅 127.0.0.1，安全默认）
    #[serde(default)]
    pub allow_lan: bool,
    #[serde(default = "default_true")]
    pub admin_no_auth: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpstreamCfg {
    pub cn_base: String,
    pub global_base: String,
    pub request_timeout_ms: u64,
    pub failover_gap_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountsCfg {
    pub regions: Vec<String>,
    /// 账号池开关：开启后自动换号；关闭则只用手动选定账号、不自动路由
    #[serde(default = "default_true")]
    pub pool_enabled: bool,
    /// 积分安全线：低于此值的账号不参与路由
    #[serde(default)]
    pub safety_line: f64,
    /// 每天自动签到（后台为入池账号领取每日积分）
    #[serde(default)]
    pub auto_checkin: bool,
    /// 自动兑换成长奖励（可领档位自动兑换）
    #[serde(default)]
    pub auto_redeem: bool,
    /// 自动点亮「今日活跃」（每天发一条简短对话）
    #[serde(default)]
    pub auto_lightup: bool,
    /// 测试请求体积档位：small / default / large
    #[serde(default = "default_test_size")]
    pub test_size: String,
    /// 入池账号 id 列表（持久化）。空集表示全部账号入池。
    #[serde(default)]
    pub pool_members: Vec<String>,
}

fn default_test_size() -> String { "default".into() }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelsCfg {
    pub default_model: String,
    pub allow_paid: bool,
}

/// 主动限流配置（对外 API 层），功能等价参考项目的内部节流 + 令牌桶思路
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LimitsCfg {
    /// 每分钟请求数上限，0=不限
    #[serde(default)]
    pub rpm: u64,
    /// 每分钟输入+输出 token 估算上限，0=不限
    #[serde(default)]
    pub tpm: u64,
    /// 并发请求上限，0=不限
    #[serde(default)]
    pub concurrency: usize,
    /// 触发限流后排队等待的最长毫秒数，超时返回 429
    #[serde(default = "default_queue_wait")]
    pub queue_wait_ms: u64,
}

/// 可选能力开关（对应参考项目里默认关闭的生图/生视频/搜索/CLI）
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FeaturesCfg {
    #[serde(default)]
    pub image_gen: bool,
    #[serde(default)]
    pub video_gen: bool,
    #[serde(default)]
    pub web_search: bool,
    #[serde(default)]
    pub cli_bridge: bool,
    /// chat 请求带官方客户端身份头（usageIdentity）
    #[serde(default)]
    pub usage_identity: bool,
}

/// 豆包通道配置。与 WorkBuddy 的 upstream / accounts 完全分开，
/// 改豆包的请求间隔、超时不会影响 WorkBuddy 的换号节奏。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoubaoCfg {
    /// 通道开关：关闭后模型目录不出现 doubao/*，请求直接 404
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 单次请求超时
    #[serde(default = "default_doubao_timeout")]
    pub request_timeout_ms: u64,
    /// 两次上游请求之间的最小间隔（豆包对自动化很敏感，串行 + 间隔是硬要求）
    #[serde(default = "default_doubao_gap")]
    pub gap_ms: u64,
    /// 触发风控（710022004）后的账号冷却时长
    #[serde(default = "default_doubao_risk_cooldown")]
    pub risk_cooldown_ms: u64,
    /// 额度查询缓存时长
    #[serde(default = "default_doubao_quota_ttl")]
    pub quota_ttl_ms: u64,
    /// 无入池勾选时是否默认全部账号可用
    #[serde(default)]
    pub pool_enabled: bool,
    /// 每天自动签到（先查状态，未签才尝试一次；需要活动页签名的账号会记为待手动签到）
    #[serde(default)]
    pub auto_checkin: bool,
}

fn default_doubao_timeout() -> u64 { 300_000 }
fn default_doubao_gap() -> u64 { 2_000 }
fn default_doubao_risk_cooldown() -> u64 { 3_600_000 }
fn default_doubao_quota_ttl() -> u64 { 300_000 }

impl Default for DoubaoCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            request_timeout_ms: default_doubao_timeout(),
            gap_ms: default_doubao_gap(),
            risk_cooldown_ms: default_doubao_risk_cooldown(),
            quota_ttl_ms: default_doubao_quota_ttl(),
            pool_enabled: true,
            auto_checkin: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub version: u32,
    pub server: ServerCfg,
    pub upstream: UpstreamCfg,
    pub accounts: AccountsCfg,
    pub models: ModelsCfg,
    #[serde(default)]
    pub limits: LimitsCfg,
    #[serde(default)]
    pub features: FeaturesCfg,
    /// 豆包通道（第二套账号体系）。旧 settings.json 缺这段时用默认值。
    #[serde(default)]
    pub doubao: DoubaoCfg,
}

fn default_true() -> bool { true }
fn default_queue_wait() -> u64 { 10_000 }
fn default_admin_port() -> u16 { 18901 }

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: 2,
            server: ServerCfg { host: "127.0.0.1".into(), port: 18900, admin_port: 18901, allow_lan: false, admin_no_auth: true },
            upstream: UpstreamCfg {
                cn_base: "https://copilot.tencent.com".into(),
                global_base: "https://www.workbuddy.ai".into(),
                request_timeout_ms: 300_000,
                failover_gap_ms: 500,
            },
            accounts: AccountsCfg {
                regions: vec!["cn".into()], pool_enabled: true, safety_line: 0.0,
                auto_checkin: false, auto_redeem: false, auto_lightup: false,
                test_size: "default".into(), pool_members: vec![],
            },
            models: ModelsCfg { default_model: "hy4flash-free".into(), allow_paid: false },
            limits: LimitsCfg { rpm: 0, tpm: 0, concurrency: 0, queue_wait_ms: 10_000 },
            features: FeaturesCfg {
                image_gen: false, video_gen: false, web_search: false,
                cli_bridge: false, usage_identity: false,
            },
            doubao: DoubaoCfg::default(),
        }
    }
}

/// DSH 凭据库所在的用户主目录。Linux 服务部署可用 WHALE_DSH_HOME 指向用户 home。
pub fn user_home() -> PathBuf {
    if let Ok(d) = std::env::var("WHALE_DSH_HOME") {
        let p = PathBuf::from(d);
        if p.is_dir() { return p; }
    }
    let base = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_else(|_| ".".into());
    PathBuf::from(base)
}

/// 可移植数据目录。优先级：
///   1) 环境变量 WHALE_DATA_DIR（部署/测试可覆盖）
///   2) macOS `.app` 包：~/Library/Application Support/WhaleModelHub/data
///      （包内可能只读：直接从 .dmg 运行会被 Gatekeeper 做只读重定位）
///   3) exe 同级 data/（便携版核心：数据永远跟着程序走，与启动方式/工作目录无关）
///   4) USERPROFILE/.whale（最后的兜底）
///
/// 注意：**绝不使用当前工作目录(CWD)**。曾用相对路径 "data"（基于 CWD）作为高优先级，
/// 导致从双击/快捷方式/不同目录启动时数据落到不同位置，表现为「重开后数据全丢」。
/// 现在以 exe 所在目录为锚点，换台电脑只要把 exe 旁的数据目录一起带走即可持久保存。
static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

pub fn home() -> PathBuf {
    if let Some(p) = DATA_DIR.get() { return p.clone(); }
    let mut chosen: Option<PathBuf> = None;

    if let Ok(d) = std::env::var("WHALE_DATA_DIR") {
        let p = PathBuf::from(d);
        if p.is_dir() || fs::create_dir_all(&p).is_ok() { chosen = Some(p); }
    }
    // macOS .app：写入包内可能失败（只读挂载 / 签名校验），改用用户数据目录。
    #[cfg(target_os = "macos")]
    {
        if chosen.is_none() {
            if let Ok(exe) = std::env::current_exe() {
                if exe.to_string_lossy().contains(".app/Contents/MacOS/") {
                    if let Ok(home) = std::env::var("HOME") {
                        let p = PathBuf::from(home)
                            .join("Library")
                            .join("Application Support")
                            .join("WhaleModelHub")
                            .join("data");
                        if p.is_dir() || fs::create_dir_all(&p).is_ok() { chosen = Some(p); }
                    }
                }
            }
        }
    }
    // exe 同级 data/：唯一固定锚点，不依赖 CWD。
    if chosen.is_none() {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let p = dir.join("data");
                if p.is_dir() || fs::create_dir_all(&p).is_ok() { chosen = Some(p); }
            }
        }
    }
    let p = chosen.unwrap_or_else(|| {
        let base = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .unwrap_or_else(|_| ".".into());
        PathBuf::from(base).join(".whale")
    });
    let _ = fs::create_dir_all(&p);
    DATA_DIR.set(p.clone()).ok();
    // 首次解析数据目录时，把历史上平铺在根目录的 WorkBuddy 账号数据
    // 迁移到 workbuddy/ 子目录；Doubao 早已在 doubao/ 下，无需处理。
    migrate_legacy_layout(&p);
    p
}

/// 旧版本把 WorkBuddy 账号状态/运营状态平铺在 data/ 根目录。
/// 新版本改为 data/workbuddy/ 与 data/doubao/ 分目录。这里做一次性迁移：
/// 仅当目标不存在时才搬（绝不覆盖新数据），失败静默，不阻塞启动。
fn migrate_legacy_layout(home: &std::path::Path) {
    let wb = home.join("workbuddy");
    for name in ["account-states.json", "auto-ops.json", "activity.jsonl"] {
        let old = home.join(name);
        let new = wb.join(name);
        if old.is_file() && !new.exists() {
            if fs::create_dir_all(&wb).is_ok() && fs::rename(&old, &new).is_ok() {
                let _ = fs::write(home.join("MIGRATED.txt"), format!("moved {} -> workbuddy/{}\n", name, name));
            }
        }
    }
    // 凭据目录（账号信息本体）历史平铺在 data/credentials/，一并归位。
    let old_cred = home.join("credentials");
    let new_cred = wb.join("credentials");
    if old_cred.is_dir() && !new_cred.exists() {
        if fs::create_dir_all(&wb).is_ok() && fs::rename(&old_cred, &new_cred).is_ok() {
            let _ = fs::write(home.join("MIGRATED.txt"), "moved credentials/ -> workbuddy/credentials/\n");
        }
    }
}

/// WorkBuddy 通道数据目录：data/workbuddy/。
/// 与 Doubao 的 data/doubao/ 平级：账号信息（凭据）、账号状态、余额/积分、
/// 最近更新时间、定时任务状态全部归到本目录，两个通道彻底分开。
pub fn workbuddy_dir() -> PathBuf {
    let p = home().join("workbuddy");
    let _ = fs::create_dir_all(&p);
    p
}

// 全局共享数据（API 密钥 / 用量 / 模型目录 / 设置）仍留在 data/ 根目录。
pub fn settings_path() -> PathBuf { home().join("settings.json") }
pub fn keys_path() -> PathBuf { home().join("api-keys.json") }
pub fn usage_path() -> PathBuf { home().join("usage.jsonl") }
pub fn catalog_path() -> PathBuf { home().join("catalog.json") }
pub fn models_state_path() -> PathBuf { home().join("models-state.json") }
/// 日志目录（按日期拆分的 whale-YYYY-MM-DD.log 位于此，见 logging.rs）。
pub fn log_path() -> PathBuf { home().join("logs") }
// WorkBuddy 账号维度数据归入 workbuddy/。
pub fn activity_path() -> PathBuf { workbuddy_dir().join("activity.jsonl") }
pub fn auto_ops_path() -> PathBuf { workbuddy_dir().join("auto-ops.json") }
pub fn account_states_path() -> PathBuf { workbuddy_dir().join("account-states.json") }
/// 账号凭据目录（项目自持，完全独立，不再读取 ~/.dsh）。
/// 每个区域一个子目录：data/workbuddy/credentials/{region}/*.json
pub fn credentials_dir(region: &str) -> PathBuf {
    let safe: String = region.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    let p = workbuddy_dir().join("credentials").join(if safe.is_empty() { "default" } else { &safe });
    let _ = fs::create_dir_all(&p);
    p
}
/// 凭据回收站：删除账号时把凭据文件移动到这里，可随时恢复。
pub fn credentials_trash_dir(region: &str) ->PathBuf {
    let safe: String = region.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    let p = workbuddy_dir().join("credentials").join("_trash").join(if safe.is_empty() { "default" } else { &safe });
    let _ = fs::create_dir_all(&p);
    p
}
// ---------------- 豆包通道独立目录 ----------------
// 与 WorkBuddy 的 credentials/ 完全分开：换通道、删通道互不影响。

/// 豆包通道数据目录：data/doubao/
pub fn doubao_dir() -> PathBuf {
    let p = home().join("doubao");
    let _ = fs::create_dir_all(&p);
    p
}

/// 豆包账号列表（不含凭据本体）
pub fn doubao_accounts_path() -> PathBuf { doubao_dir().join("accounts.json") }

/// 豆包账号运行时状态（冷却 / 最近错误）
pub fn doubao_states_path() -> PathBuf { doubao_dir().join("states.json") }

/// 单个账号的密封凭据（Windows DPAPI；macOS / Linux 为 AES-256-GCM 密文）
pub fn doubao_session_path(id: &str) -> PathBuf {
    let safe: String = id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    doubao_dir().join("sessions").join(format!("{}.bin", if safe.is_empty() { "default" } else { &safe }))
}

/// 豆包模型目录缓存
pub fn doubao_catalog_path() -> PathBuf { doubao_dir().join("catalog.json") }

/// 单实例 pid 文件：放在 exe 同级目录，与 data-dir 无关，供新 exe 关停旧实例。
pub fn pid_path() -> PathBuf {    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(".whale.pid")))
        .unwrap_or_else(|| PathBuf::from(".whale.pid"))
}

/// 读取设置。缺字段用默认值补齐（前向兼容旧 settings.json）。
pub fn load_settings() -> Settings {
    let p = settings_path();
    if let Ok(text) = fs::read_to_string(&p) {
        // 先尝试严格解析；旧文件缺新字段时 serde(default) 会补
        if let Ok(s) = serde_json::from_str::<Settings>(&text) { return s; }
        // 兼容 v1 老结构：补默认后再合并已知字段
        if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&text) {
            let mut s = Settings::default();
            if let Some(srv) = v.get_mut("server") {
                if let Some(o) = srv.as_object_mut() {
                    if let Some(h) = o.get("host").and_then(|x| x.as_str()) { s.server.host = h.into(); }
                    if let Some(p) = o.get("port").and_then(|x| x.as_u64()) { s.server.port = p as u16; }
                }
            }
            let _ = fs::write(&p, serde_json::to_string_pretty(&s).unwrap());
            return s;
        }
    }
    let s = Settings::default();
    let _ = fs::create_dir_all(home());
    let _ = fs::write(&p, serde_json::to_string_pretty(&s).unwrap());
    s
}

pub fn save_settings(s: &Settings) -> Result<(), String> {
    fs::write(settings_path(), serde_json::to_string_pretty(s).unwrap()).map_err(|e| e.to_string())
}

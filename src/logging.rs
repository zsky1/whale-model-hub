//! 轻量错误日志：追加写 ~/.whale/whale.log
//! 原则：日志写入失败绝不 panic、绝不影响主流程
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn now() -> String {
    // 用秒级时间戳 + 本地时间的可读形式（不依赖 chrono，避免时区依赖）
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    format!("{}", secs)
}

fn log_path() -> PathBuf {
    // 与配置同目录（已验证可写）；同时兼容旧的诊断开关
    if std::env::var("WHALE_LOG_FALLBACK").is_ok() {
        return PathBuf::from(r"D:\DSH\whale-tauri\debug.log");
    }
    crate::config::home().join("whale.log")
}

/// 写一行日志。任何失败都静默忽略。
pub fn log(level: &str, module: &str, msg: &str) {
    let line = format!("[{}] [{}] [{}] {}\n", now(), level, module, msg);
    let path = log_path();
    // 确保目录存在（失败也忽略）
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = f.write_all(line.as_bytes());
        let _ = f.flush();
    }
}

#[allow(dead_code)]
pub fn info(module: &str, msg: &str) { log("INFO", module, msg); }
#[allow(dead_code)]
pub fn warn(module: &str, msg: &str) { log("WARN", module, msg); }
#[allow(dead_code)]
pub fn error(module: &str, msg: &str) { log("ERROR", module, msg); }

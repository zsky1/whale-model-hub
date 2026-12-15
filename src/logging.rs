//! 轻量日志：按日期拆分到 data/logs/whale-YYYY-MM-DD.log（本地时区）。
//! 只保留最近 2 天：每次写入时顺带清理过期日志，失败静默、绝不影响主流程。
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// 清理节流：每天首次写日志时才扫描目录，避免每条日志都遍历。
static CLEANED_TODAY: AtomicBool = AtomicBool::new(false);
const KEEP_DAYS: i64 = 2;

fn epoch_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// 本地时区的 YYYY-MM-DD（用 chrono，与项目其余代码一致）。
fn local_date() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

fn logs_dir() -> PathBuf {
    crate::config::home().join("logs")
}

fn log_path(date: &str) -> PathBuf {
    // 兼容旧诊断开关
    if std::env::var("WHALE_LOG_FALLBACK").is_ok() {
        return PathBuf::from(r"D:\DSH\whale-tauri\debug.log");
    }
    logs_dir().join(format!("whale-{}.log", date))
}

/// 删除 mtime 早于「今天 - KEEP_DAYS 天」的 whale-*.log。
/// 按文件修改时间判断，简单可靠，不依赖文件名解析。
fn cleanup_old_logs(dir: &Path) {
    let cutoff_secs = epoch_secs().saturating_sub((KEEP_DAYS as u64) * 24 * 3600);
    let Ok(entries) = fs::read_dir(dir) else { return; };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("whale-") || !name.ends_with(".log") { continue; }
        let Ok(meta) = entry.metadata() else { continue; };
        let Ok(modified) = meta.modified() else { continue; };
        let secs = modified.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        if secs < cutoff_secs {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// 写一行日志。任何失败都静默忽略。
pub fn log(level: &str, module: &str, msg: &str) {
    let date = local_date();
    let dir = logs_dir();
    if let Some(parent) = dir.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::create_dir_all(&dir);

    // 每天首次写入时清理一次过期日志（进程内每日一次）。
    if !CLEANED_TODAY.swap(true, Ordering::Relaxed) {
        cleanup_old_logs(&dir);
    }

    let line = format!("[{}] [{}] [{}] [{}] {}\n", epoch_secs(), date, level, module, msg);
    let path = log_path(&date);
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

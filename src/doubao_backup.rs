//! 豆包账号备份与迁移。
//!
//! 备份只包含账号会话（Cookie / 浏览器指纹），不含额度与签到记录。
//! 导出文件含明文登录凭据，必须像密码一样保管；导入时用上游身份接口验证
//! 每一份会话的真实用户 ID，按用户 ID 合并，绝不相信备份里的昵称。

use crate::doubao_auth::Session;
use serde_json::{json, Value};
use std::collections::HashMap;

const FORMAT: &str = "whale-model-hub.doubao.accounts";
const LEGACY_FORMAT: &str = "dsh-doubao-dock.accounts";
const VERSION: u32 = 1;
const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_ACCOUNTS: usize = 50;

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn clean(s: &str, max: usize) -> String {
    s.trim().chars().filter(|c| !c.is_control()).take(max).collect()
}

/// 导出账号备份。`only` 为 Some(id) 时只导出单个账号。
pub fn export_backup(pool: &crate::doubao::DoubaoPool, only: Option<&str>) -> Result<Value, String> {
    let ids: Vec<(String, String)> = pool.accounts.iter()
        .filter(|a| only.map(|id| id == a.id).unwrap_or(true))
        .map(|a| (a.id.clone(), if a.nickname.is_empty() { "豆包账号".into() } else { a.nickname.clone() }))
        .collect();
    if ids.is_empty() {
        return Err("没有可导出的豆包账号".into());
    }
    if ids.len() > MAX_ACCOUNTS {
        return Err(format!("账号数量超过 {MAX_ACCOUNTS} 个，请逐个导出"));
    }
    let mut entries = Vec::new();
    for (id, label) in ids {
        let session = crate::doubao_auth::load_session(&id)
            .ok_or_else(|| format!("账号 {label} 的会话缺失或无法解密，请重新登录"))?;
        let fp = &session.fingerprint;
        entries.push(json!({
            "label": clean(&label, 80),
            "cookie": session.cookie_header.clone(),
            "userAgent": clean(&fp.user_agent, 1024),
            "referer": clean(&fp.referer, 2048),
            "secChUa": clean(&fp.sec_ch_ua, 1024),
            "query": fp.query,
        }));
    }
    let backup = json!({
        "format": FORMAT,
        "version": VERSION,
        "exportedAt": now_iso(),
        "accounts": entries,
    });
    if backup.to_string().len() > MAX_BYTES {
        return Err("备份超过 2 MiB 上限，请逐个账号导出".into());
    }
    Ok(backup)
}

#[derive(Debug, Clone)]
pub struct ImportResult {
    pub index: usize,
    pub label: String,
    pub ok: bool,
    pub error: String,
    pub user_id: String,
    pub nickname: String,
    pub session: Option<Session>,
}

impl ImportResult {
    fn failed(index: usize, label: String, error: String) -> Self {
        Self { index, label, ok: false, error, user_id: String::new(), nickname: String::new(), session: None }
    }
}

fn str_field(v: &Value, keys: &[&str]) -> String {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(|x| x.as_str()) {
            return s.to_string();
        }
    }
    String::new()
}

fn query_of(v: Option<&Value>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Some(map) = v.and_then(|x| x.as_object()) else { return out };
    for (k, value) in map {
        if out.len() >= 30 { break; }
        let key = clean(k, 200);
        let val = clean(value.as_str().unwrap_or(""), 200);
        if !key.is_empty() && !val.is_empty() {
            out.insert(key, val);
        }
    }
    out
}

/// 校验备份文件并逐账号验证身份；失败的条目也会出现在结果里，便于界面逐项显示。
pub fn verify_backup(value: &Value) -> Result<Vec<ImportResult>, String> {
    let format = value.get("format").and_then(|x| x.as_str()).unwrap_or("");
    if format != FORMAT && format != LEGACY_FORMAT {
        return Err("账号备份格式不受支持".into());
    }
    if value.get("version").and_then(|x| x.as_u64()) != Some(VERSION as u64) {
        return Err("账号备份版本不受支持".into());
    }
    let Some(rows) = value.get("accounts").and_then(|x| x.as_array()) else {
        return Err("账号备份缺少账号列表".into());
    };
    if rows.is_empty() || rows.len() > MAX_ACCOUNTS {
        return Err(format!("账号备份必须包含 1–{MAX_ACCOUNTS} 个账号").into());
    }
    if value.to_string().len() > MAX_BYTES {
        return Err("账号备份超过 2 MiB 上限".into());
    }

    let mut results = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let label = clean(&str_field(row, &["label", "name"]), 80);
        if label.is_empty() {
            results.push(ImportResult::failed(index, format!("账号 {}", index + 1), "账号名称不能为空".into()));
            continue;
        }
        let raw_cookie = str_field(row, &["cookie", "cookies", "sessionid"]);
        if raw_cookie.is_empty() {
            results.push(ImportResult::failed(index, label, "缺少 Cookie".into()));
            continue;
        }
        let mut session = Session::from_cookie_string(&raw_cookie);
        if !session.has_session() {
            results.push(ImportResult::failed(index, label, "Cookie 中没有 sessionid".into()));
            continue;
        }
        session.fingerprint.user_agent = clean(&str_field(row, &["userAgent", "user_agent"]), 1024);
        session.fingerprint.referer = clean(&str_field(row, &["referer", "Referer"]), 2048);
        session.fingerprint.sec_ch_ua = clean(&str_field(row, &["secChUa", "sec_ch_ua", "sec-ch-ua"]), 1024);
        session.fingerprint.query = query_of(row.get("query"));

        let identity = match crate::doubao_api::fetch_identity(&session) {
            Ok(v) => v,
            Err(e) => {
                results.push(ImportResult::failed(index, label, format!("上游验证失败：{e}")));
                continue;
            }
        };
        results.push(ImportResult {
            index,
            label,
            user_id: identity.user_id,
            nickname: identity.nickname,
            session: Some(session),
            ok: true,
            error: String::new(),
        });
    }
    Ok(results)
}

//! Provider 命名规范：每个账号池/模型池用固定前缀区分，互不撞名。
//!
//! 现在：workbuddy/、doubao/。未来接入千问、华为等，只需在这里加一行，
//! 网关路由与 /v1/models 会自动按前缀分流，不需要改前端协议层。

/// 已启用的 Provider 标识。
pub const WORKBUDDY: &str = "workbuddy";
pub const DOUBAO: &str = "doubao";

/// 预留 Provider（模型目录尚未接入，先占位避免命名冲突）。
pub const QWEN: &str = "qwen";
pub const HUAWEI: &str = "huawei";

/// 所有已知前缀（小写形式，用于不区分大小写地识别），供诊断与前端展示。
pub const ALL: &[(&str, &str)] = &[
    (WORKBUDDY, "workbuddy/"),
    (DOUBAO, "doubao/"),
    (QWEN, "qwen/"),
    (HUAWEI, "huawei/"),
];

/// 对外展示的标准前缀。WorkBuddy 按产品命名写成 `WorkBuddy/`，
/// 识别时仍兼容历史的小写 `workbuddy/`。
pub fn display_prefix(provider: &str) -> &'static str {
    match provider {
        WORKBUDDY => "WorkBuddy/",
        DOUBAO => "doubao/",
        QWEN => "qwen/",
        HUAWEI => "huawei/",
        _ => "",
    }
}

/// 对外模型名：`provider/key`，重复加前缀时保持幂等。
pub fn public_model_id(provider: &str, key: &str) -> String {
    let lower = key.to_ascii_lowercase();
    if ALL.iter().any(|(_, prefix)| lower.starts_with(*prefix)) {
        return key.to_string();
    }
    format!("{}{}", display_prefix(provider), key)
}

/// 从对外模型名解析 Provider；没有前缀的历史名称默认 WorkBuddy（向后兼容）。
pub fn provider_of(model: &str) -> &'static str {
    let lower = model.to_ascii_lowercase();
    for (provider, prefix) in ALL {
        if lower.starts_with(*prefix) {
            return *provider;
        }
    }
    WORKBUDDY
}

/// 剥掉 Provider 前缀，得到上游真正的模型 ID。
pub fn bare_id(model: &str) -> &str {
    for (_, prefix) in ALL {
        let p = *prefix;
        if model.len() >= p.len() && model[..p.len()].eq_ignore_ascii_case(p) {
            return &model[p.len()..];
        }
    }
    model
}

/// `/v1/models` 的 owned_by 字段。
pub fn owned_by(model: &str) -> &'static str {
    provider_of(model)
}

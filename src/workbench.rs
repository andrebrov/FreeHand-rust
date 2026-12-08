use anyhow::{bail, Result};
use serde_json::Value;
use std::collections::BTreeMap;
use url::Url;

pub struct WorkbenchError {
    pub message: String,
    pub status: u16,
    pub code: String,
}

impl WorkbenchError {
    pub fn new(message: impl Into<String>, status: u16, code: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status,
            code: code.into(),
        }
    }
}

impl std::fmt::Display for WorkbenchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::fmt::Debug for WorkbenchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkbenchError")
            .field("message", &self.message)
            .field("status", &self.status)
            .field("code", &self.code)
            .finish()
    }
}

impl std::error::Error for WorkbenchError {}

pub fn require(condition: bool, message: impl Into<String>, status: u16) -> Result<()> {
    if !condition {
        bail!(WorkbenchError::new(message, status, "workbench"));
    }
    Ok(())
}

pub fn endpoint(value: &Value) -> Result<String> {
    if !value.is_string() {
        bail!(WorkbenchError::new("An endpoint must be a URL.", 400, "workbench"));
    }
    let s = value.as_str().unwrap();
    let parsed = match Url::parse(s) {
        Ok(u) => u,
        Err(_) => bail!(WorkbenchError::new("Invalid endpoint URL.", 400, "workbench")),
    };
    require(
        matches!(parsed.scheme(), "http" | "https")
            && parsed.host_str().is_some()
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.query().is_none()
            && parsed.fragment().is_none(),
        "Use an http(s) endpoint without credentials, query parameters or fragments.",
        400,
    )?;
    require(
        parsed.scheme() == "https"
            || matches!(
                parsed.host_str().unwrap_or(""),
                "127.0.0.1" | "localhost" | "::1"
            ),
        "Remote endpoints must use HTTPS. HTTP is allowed only on loopback.",
        400,
    )?;
    Ok(s.trim_end_matches('/').to_string())
}

pub const ADVANCED: &[&str] = &[
    "provider", "model", "api_base", "api_key_env", "auth", "reasoning_effort", "gateway",
    "request_extra", "bash_timeout_s", "retry_budget_s", "shell_environment_policy", "request_max_retries",
    "stream_max_retries", "unbounded_connection_retries", "stream_idle_timeout_ms", "compaction",
    "context_window", "max_output_tokens", "model_options", "service_tier",
];

pub fn validate_advanced(values: &BTreeMap<String, Value>) -> Result<()> {
    for (key, value) in values {
        if value.is_null() {
            continue;
        }
        match key.as_str() {
            "compaction" => {
                // TODO: compaction validation
            }
            "api_base" => {
                endpoint(value)?;
            }
            "gateway" => {
                if !value.is_object() {
                    bail!(WorkbenchError::new(
                        "Gateway uses api_base, api_key_env, accounts and optional anthropic_api_base.",
                        400,
                        "workbench",
                    ));
                }
                let obj = value.as_object().unwrap();
                let allowed: &[&str] = &["api_base", "api_key_env", "accounts", "anthropic_api_base"];
                for k in obj.keys() {
                    if !allowed.contains(&k.as_str()) {
                        bail!(WorkbenchError::new(
                            "Gateway uses api_base, api_key_env, accounts and optional anthropic_api_base.",
                            400,
                            "workbench",
                        ));
                    }
                }
                if let Some(api_base) = obj.get("api_base") {
                    endpoint(api_base)?;
                }
                if let Some(anthropic_api_base) = obj.get("anthropic_api_base") {
                    endpoint(anthropic_api_base)?;
                }
                if let Some(accounts) = obj.get("accounts") {
                    if !accounts.is_object() {
                        bail!(WorkbenchError::new(
                            "Gateway accounts must map model prefixes to account names.",
                            400,
                            "workbench",
                        ));
                    }
                    let accounts_obj = accounts.as_object().unwrap();
                    require(
                        accounts_obj.len() <= 100
                            && accounts_obj
                                .iter()
                                .all(|(k, v)| !k.is_empty() && v.is_string()),
                        "Gateway accounts must map model prefixes to account names.",
                        400,
                    )?;
                }
                let key_env = obj
                    .get("api_key_env")
                    .and_then(Value::as_str)
                    .unwrap_or("OPENAI_API_KEY");
                require(
                    crate::util::is_valid_env_name(key_env),
                    "Choose the environment variable containing the gateway key.",
                    400,
                )?;
            }
            "provider" => {
                let prov = value.as_str().unwrap_or("");
                crate::provider::get(prov);
            }
            "auth" => {
                let auth = value.as_str().unwrap_or("");
                require(
                    matches!(auth, "auto" | "chatgpt" | "api_key" | "google" | "none"),
                    "Unknown authentication method.",
                    400,
                )?;
            }
            "api_key_env" => {
                let env = value.as_str().unwrap_or("");
                require(
                    crate::util::is_valid_env_name(env),
                    "Choose the environment variable containing the API key.",
                    400,
                )?;
            }
            "service_tier" => {
                let tier = value.as_str().unwrap_or("");
                require(
                    !tier.is_empty() && tier.len() <= 100 && !tier.chars().any(|c| c.is_whitespace()),
                    "Service tier must be a nonempty name, or null to leave it unspecified.",
                    400,
                )?;
            }
            "context_window" | "max_output_tokens" => {
                require(
                    value.is_number()
                        && value.as_u64().unwrap_or(0) >= 1
                        && value.as_u64().unwrap_or(0) <= 100_000_000,
                    format!("Invalid {key} token limit."),
                    400,
                )?;
            }
            "model_options" => {
                if !value.is_object() {
                    bail!(WorkbenchError::new("Model options must be an object of model IDs.", 400, "workbench"));
                }
                let obj = value.as_object().unwrap();
                require(
                    obj.len() <= 200,
                    "Model options must be an object of model IDs.",
                    400,
                )?;
                let allowed: &[&str] = &[
                    "context_window", "max_output_tokens", "reasoning_effort", "request_extra", "service_tier",
                ];
                for (model, options) in obj {
                    require(
                        !model.is_empty() && model.len() <= 1000 && options.is_object()
                            && options.as_object().unwrap().iter().all(|(k, v)| {
                                allowed.contains(&k.as_str()) && !v.is_null()
                            }),
                        "Invalid model options.",
                        400,
                    )?;
                }
            }
            "request_extra" | "shell_environment_policy" => {
                require(
                    value.is_object(),
                    format!("{key} must be a JSON object."),
                    400,
                )?;
            }
            "bash_timeout_s" | "retry_budget_s" => {
                require(
                    value.is_number()
                        && value.as_f64().unwrap_or(0.0) >= 1.0
                        && value.as_f64().unwrap_or(0.0) <= 86400.0,
                    format!("{key} must be 1–86400 seconds."),
                    400,
                )?;
            }
            "request_max_retries" | "stream_max_retries" => {
                require(
                    value.is_number()
                        && value.as_u64().unwrap_or(0) <= 100,
                    format!("{key} must be 0–100 retries."),
                    400,
                )?;
            }
            "stream_idle_timeout_ms" => {
                require(
                    value.is_number()
                        && value.as_u64().unwrap_or(0) >= 1
                        && value.as_u64().unwrap_or(0) <= 86400000,
                    format!("{key} must be 1–86400000 milliseconds."),
                    400,
                )?;
            }
            "unbounded_connection_retries" => {
                require(
                    value.is_boolean(),
                    format!("{key} must be true or false."),
                    400,
                )?;
            }
            _ => {
                require(
                    value.is_string() && value.as_str().unwrap_or("").len() <= 1000,
                    format!("Invalid {key}."),
                    400,
                )?;
            }
        }
    }
    Ok(())
}

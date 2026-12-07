use crate::config::{self, Config};
use crate::util;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SessionInfo {
    pub cwd: Option<String>,
    pub created: Option<String>,
    pub mode: Option<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

pub fn sessions_dir() -> PathBuf {
    config::home().join("sessions")
}

pub fn settings_path() -> PathBuf {
    config::home().join("config.json")
}

pub fn read_settings() -> Result<Value> {
    match fs::read(settings_path()) {
        Ok(raw) => {
            let value: Value = serde_json::from_slice(&raw)
                .with_context(|| format!("{} is not valid JSON", settings_path().display()))?;
            if !value.is_object() {
                anyhow::bail!("{} must hold a JSON object", settings_path().display());
            }
            Ok(value)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(e.into()),
    }
}

pub fn write_settings(data: &Value) -> Result<()> {
    util::write_json(&settings_path(), data)?;
    Ok(())
}

pub fn save_setting(key: &str, value: Value) -> Result<()> {
    let mut data = read_settings()?;
    data[key] = value;
    write_settings(&data)
}

pub fn new_session(cwd: &Path) -> Result<PathBuf> {
    let id = uuid::Uuid::new_v4().simple().to_string();
    let root = sessions_dir().join(id);
    fs::create_dir_all(root.join("log/outputs"))?;
    fs::create_dir_all(root.join(".state"))?;
    fs::write(root.join("prompt.md"), crate::PROMPT)?;
    let mut cfg = Config::default();
    let user = read_settings()?;
    if let Some(model) = user.get("model").and_then(Value::as_str) {
        cfg.model = model.to_string();
    }
    for key in [
        "api_base", "provider", "api_key_env", "auth", "reasoning_effort", "bash_timeout_s",
        "shell_environment_policy", "request_extra", "context_window", "max_output_tokens", "service_tier",
        "stream", "prompt_cache_key", "reasoning_summary", "stream_idle_timeout_ms",
        "request_max_retries", "stream_max_retries", "unbounded_connection_retries",
    ] {
        if let Some(value) = user.get(key) {
            if let Ok(merged) = serde_json::from_value::<Config>(merge(cfg.merged_value(), key, value.clone())) {
                cfg = merged;
            }
        }
    }
    cfg.workdir = cwd.display().to_string();
    util::write_json(&root.join("config.json"), &cfg.merged_value())?;
    let info = SessionInfo {
        cwd: Some(cwd.display().to_string()),
        created: Some(chrono::Utc::now().to_rfc3339()),
        mode: Some("terminal".into()),
        extra: Default::default(),
    };
    util::write_json(&root.join("session.json"), &serde_json::to_value(info)?)?;
    Ok(root)
}

fn merge(mut base: Value, key: &str, value: Value) -> Value {
    base[key] = value;
    base
}

pub fn session_id(root: &Path) -> String {
    root.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string()
}

pub fn title(root: &Path) -> String {
    let info: SessionInfo = fs::read(root.join("session.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    info.extra
        .get("title")
        .and_then(Value::as_str)
        .or_else(|| info.cwd.as_deref().and_then(|p| Path::new(p).file_name()).and_then(|s| s.to_str()))
        .unwrap_or("session")
        .to_string()
}

pub fn list_sessions(cwd: Option<&Path>) -> Result<Vec<PathBuf>> {
    let mut out = vec![];
    let entries = match fs::read_dir(sessions_dir()) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e.into()),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() || path.join(".trashed-at").exists() {
            continue;
        }
        if let Some(cwd) = cwd {
            let info: Option<SessionInfo> = fs::read(path.join("session.json"))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok());
            if info.and_then(|i| i.cwd).as_deref() != Some(cwd.to_string_lossy().as_ref()) {
                continue;
            }
        }
        out.push(path);
    }
    out.sort_by_key(|p| fs::metadata(p.join("transcript.json")).and_then(|m| m.modified()).ok());
    out.reverse();
    Ok(out)
}

pub fn latest_for_cwd(cwd: &Path) -> Result<Option<PathBuf>> {
    Ok(list_sessions(Some(cwd))?.into_iter().next())
}

pub fn resolve(id_or_path: &str) -> Result<PathBuf> {
    let path = PathBuf::from(id_or_path);
    if path.is_dir() {
        return Ok(path);
    }
    let direct = sessions_dir().join(id_or_path);
    if direct.is_dir() {
        return Ok(direct);
    }
    let matches: Vec<_> = list_sessions(None)?
        .into_iter()
        .filter(|p| p.file_name().and_then(|s| s.to_str()).map(|s| s.starts_with(id_or_path)).unwrap_or(false))
        .collect();
    match matches.as_slice() {
        [one] => Ok(one.clone()),
        [] => anyhow::bail!("session not found: {id_or_path}"),
        _ => anyhow::bail!("session prefix is ambiguous: {id_or_path}"),
    }
}

/// Named, human-managed model connections. Flat settings remain the active connection for CLI compatibility.
use crate::auth;
use crate::provider;
use crate::session;
use anyhow::{bail, Result};
use serde_json::{json, Value};
use uuid::Uuid;

/// Extract the connection-profile fields from flat settings.
pub fn config_of(settings: &Value) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(obj) = settings.as_object() {
        for key in session::CONNECTION_SETTINGS {
            if let Some(v) = obj.get(key) {
                out.insert(key.to_string(), v.clone());
            }
        }
    }
    Value::Object(out)
}

/// Human-readable label for a connection config.
pub fn label(config: &Value) -> String {
    if config.get("provider").and_then(Value::as_str) == Some(provider::COPILOT) {
        return "GitHub Copilot".to_string();
    }
    if config.get("gateway").is_some() {
        return "Gateway".to_string();
    }
    let name = config.get("provider").and_then(Value::as_str).unwrap_or(provider::RESPONSES);
    let base = config.get("api_base").and_then(Value::as_str).unwrap_or("");
    let env = config.get("api_key_env").and_then(Value::as_str).unwrap_or("");
    if let Some(found) = session::service_of(name, base) {
        if let Some(spec) = session::services().get(found) {
            let found_env = spec.get("api_key_env").and_then(Value::as_str).unwrap_or("");
            if env == found_env {
                if let Some(l) = spec.get("label").and_then(Value::as_str) {
                    return l.to_string();
                }
            }
        }
    }
    "Current connection".to_string()
}

/// Connection identity: (provider, api_base, api_key_env, auth_mode, gateway).
pub fn identity(config: &Value) -> (String, String, String, String, Option<Value>) {
    let name = config.get("provider").and_then(Value::as_str).unwrap_or(provider::RESPONSES).to_string();
    let prov = provider::get(&name);
    let base = config.get("api_base").and_then(Value::as_str).unwrap_or(prov.api_base).trim_end_matches('/').to_string();
    let mode = config.get("auth").and_then(Value::as_str).unwrap_or("auto");
    let mode = if mode == "auto" && (name != provider::RESPONSES || base != prov.api_base.trim_end_matches('/')) {
        "api_key"
    } else {
        mode
    };
    let env = config.get("api_key_env").and_then(Value::as_str).unwrap_or(prov.api_key_env).to_string();
    let gateway = config.get("gateway").cloned();
    (name, base, env, mode.to_string(), gateway)
}

/// Migration happens only on an explicit write; merely opening Settings changes no files.
pub fn materialize(settings: &mut Value) -> Result<()> {
    let has_connections = settings.get("connections").is_some();
    if !has_connections {
        if let Some(root) = settings.as_object_mut() {
            root.insert("connections".to_string(), Value::Object(serde_json::Map::new()));
        }
    }
    // Compute everything needed from settings before the mutable borrow of connections
    let active_cid = settings.get("active_connection").and_then(Value::as_str).map(String::from);
    let cfg_snapshot = config_of(settings);
    let lbl = label(&cfg_snapshot);
    let Some(profiles) = settings.get_mut("connections").and_then(Value::as_object_mut) else {
        bail!("settings is not a JSON object")
    };
    if profiles.len() > 100 {
        bail!("Invalid connection profiles.");
    }
    for (cid, p) in profiles.iter() {
        if !cid.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            bail!("Invalid connection ID: {cid}");
        }
        let cfg = p.get("config").and_then(Value::as_object);
        let name = p.get("name").and_then(Value::as_str);
        if cfg.is_none() || name.is_none() {
            bail!("Each saved connection needs an ID, a name and a configuration object.");
        }
    }
    if active_cid.map(|c| !profiles.contains_key(&c)).unwrap_or(true) {
        if profiles.len() >= 100 {
            bail!("Choose an active connection in config.json before adding another.");
        }
        let new_cid = if !profiles.contains_key("current") {
            "current".to_string()
        } else {
            Uuid::new_v4().simple().to_string()[..12].to_string()
        };
        profiles.insert(new_cid.clone(), json!({"name": lbl, "config": cfg_snapshot}));
        if let Some(root) = settings.as_object_mut() {
            root.insert("active_connection".to_string(), json!(new_cid));
        }
    }
    session::sync_connection(settings);
    Ok(())
}

/// Activate connection *cid* in *data*: bring its config into the flat settings.
pub fn activate(data: &mut Value, cid: &str) -> Result<()> {
    let profile_exists = data.get("connections")
        .and_then(Value::as_object)
        .map(|p| p.contains_key(cid))
        .unwrap_or(false);
    if !profile_exists {
        bail!("Connection not found.");
    }
    if data.get("active_connection").and_then(Value::as_str) != Some(cid) {
        session::sync_connection(data);
    }
    let config_to_apply = data.get("connections")
        .and_then(Value::as_object)
        .and_then(|p| p.get(cid))
        .and_then(|p| p.get("config"))
        .and_then(Value::as_object)
        .cloned();
    if let Some(root) = data.as_object_mut() {
        for key in session::CONNECTION_SETTINGS {
            root.remove(key);
        }
        if let Some(config) = config_to_apply {
            for (k, v) in config {
                root.insert(k.clone(), v.clone());
            }
        }
        root.entry("provider".to_string()).or_insert_with(|| json!(provider::RESPONSES));
        root.insert("active_connection".to_string(), json!(cid));
    }
    Ok(())
}

/// Change the provider of *settings* to *name* with optional *extra* keys.
pub fn switch_provider(settings: &mut Value, name: &str, extra: &Value) -> Result<(Value, Vec<String>)> {
    materialize(settings)?;
    let mut config = serde_json::Map::new();
    config.insert("provider".to_string(), json!(name));
    if let Some(extra_obj) = extra.as_object() {
        for (k, v) in extra_obj {
            if !v.is_null() {
                config.insert(k.clone(), v.clone());
            }
        }
    }
    let config = Value::Object(config);
    let changed = identity(&config) != identity(&config_of(settings));
    let mut dropped = Vec::new();
    if changed {
        if let Some(obj) = settings.as_object() {
            for key in session::PROVIDER_SETTINGS {
                if obj.get(key).is_some() && extra.get(key).is_none() {
                    dropped.push(key.to_string());
                }
            }
        }
    }
    let found = settings.get("connections").and_then(Value::as_object).and_then(|profiles| {
        profiles.iter().find_map(|(cid, p)| {
            let pc = p.get("config").and_then(Value::as_object)?;
            if identity(&Value::Object(pc.clone())) == identity(&config) {
                Some(cid.clone())
            } else {
                None
            }
        })
    });
    match found {
        Some(cid) => {
            activate(settings, &cid)?;
            Ok((settings.clone(), dropped))
        }
        None => {
            let cid = Uuid::new_v4().simple().to_string()[..12].to_string();
            if let Some(root) = settings.as_object_mut() {
                let profiles = root.entry("connections").or_insert_with(|| json!({}));
                if let Some(profiles_obj) = profiles.as_object_mut() {
                    profiles_obj.insert(cid.clone(), json!({"name": label(&config), "config": config}));
                }
            }
            activate(settings, &cid)?;
            Ok((settings.clone(), dropped))
        }
    }
}

/// Credential status for a config.
pub fn credential(config: &Value) -> Value {
    let name = config.get("provider").and_then(Value::as_str).unwrap_or(provider::RESPONSES);
    let prov = provider::get(name);
    if name == provider::COPILOT {
        return json!({"source": "", "variable": "COPILOT_GITHUB_TOKEN", "ready": false, "saved": false});
    }
    let mode = config.get("auth").and_then(Value::as_str).unwrap_or("auto");
    if mode == "google" {
        let ready = auth::google_problem().is_none();
        return json!({"source": if ready { "sign-in" } else { "" }, "variable": "", "ready": ready, "saved": false});
    }
    let env = config.get("gateway")
        .and_then(|g| g.get("api_key_env").and_then(Value::as_str))
        .or_else(|| config.get("api_key_env").and_then(Value::as_str))
        .unwrap_or(prov.api_key_env)
        .to_string();
    let mut source = String::new();
    if mode != "none" {
        let store = auth::read_store();
        if std::env::var(&env).is_ok() {
            source = "environment".to_string();
        } else if store.api_keys().get(&env).is_some() {
            source = "saved".to_string();
        }
    } else {
        source = "none".to_string();
    }
    let saved = auth::read_store().api_keys().get(&env).is_some();
    json!({"source": source, "variable": env, "ready": !source.is_empty(), "saved": saved})
}

/// The model list saved for the connection a config names.
pub fn saved_models(cfg: &Value) -> Option<Vec<String>> {
    let data = session::load_settings();
    let profiles = data.get("connections").and_then(Value::as_object)?;
    let cid = cfg.get("connection_id").and_then(Value::as_str)?;
    let profile = profiles.get(cid)?;
    let models = profile.get("models").and_then(Value::as_array)?;
    if !models.iter().all(|m| m.is_string() && !m.as_str().unwrap_or("").is_empty()) {
        return None;
    }
    let config = profile.get("config").and_then(Value::as_object)?;
    if cfg.get("gateway") != config.get("gateway") {
        return None;
    }
    if !cfg.get("gateway").is_some() && identity(cfg) != identity(&Value::Object(config.clone())) {
        return None;
    }
    Some(models.iter().filter_map(|m| m.as_str().map(String::from)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_get_returns_info() {
        let p = provider::get(provider::ANTHROPIC);
        assert_eq!(p.name, provider::ANTHROPIC);
        assert_eq!(p.api_base, "https://api.anthropic.com");
        assert_eq!(p.api_key_env, "ANTHROPIC_API_KEY");

        let p = provider::get(provider::COPILOT);
        assert_eq!(p.name, provider::COPILOT);
        assert_eq!(p.api_key_env, "COPILOT_GITHUB_TOKEN");

        let p = provider::get("unknown");
        assert_eq!(p.name, provider::RESPONSES);
    }

    #[test]
    fn identity_extracts_fields() {
        let config = json!({
            "provider": "anthropic",
            "api_base": "https://api.anthropic.com/",
            "api_key_env": "ANTHROPIC_API_KEY",
            "auth": "api_key"
        });
        let (name, base, env, mode, gw) = identity(&config);
        assert_eq!(name, provider::ANTHROPIC);
        assert_eq!(base, "https://api.anthropic.com");
        assert_eq!(env, "ANTHROPIC_API_KEY");
        assert_eq!(mode, "api_key");
        assert!(gw.is_none());
    }

    #[test]
    fn identity_auto_mode() {
        let config = json!({
            "provider": "openai-responses",
            "api_base": "https://custom.example.com/v1",
            "auth": "auto"
        });
        let (_name, _base, _env, mode, _gw) = identity(&config);
        assert_eq!(mode, "api_key");
    }

    #[test]
    fn config_of_extracts_connection_settings() {
        let settings = json!({
            "provider": "anthropic",
            "api_base": "https://api.anthropic.com",
            "model": "claude-opus-5-5",
            "unrelated": "should_not_appear"
        });
        let cfg = config_of(&settings);
        assert_eq!(cfg.get("provider").and_then(Value::as_str), Some("anthropic"));
        assert_eq!(cfg.get("api_base").and_then(Value::as_str), Some("https://api.anthropic.com"));
        assert_eq!(cfg.get("model").and_then(Value::as_str), Some("claude-opus-5-5"));
        assert!(cfg.get("unrelated").is_none());
    }

    #[test]
    fn label_copilot() {
        let config = json!({"provider": "github-copilot"});
        assert_eq!(label(&config), "GitHub Copilot");
    }

    #[test]
    fn label_gateway() {
        let config = json!({"provider": "anthropic", "gateway": {"api_base": "http://gw"}});
        assert_eq!(label(&config), "Gateway");
    }

    #[test]
    fn materialize_creates_connections() {
        let mut settings = json!({"provider": "anthropic", "api_base": "https://api.anthropic.com"});
        assert!(materialize(&mut settings).is_ok());
        assert!(settings.get("connections").is_some());
        assert!(settings.get("active_connection").is_some());
    }

    #[test]
    fn switch_provider_changes_provider() {
        let mut settings = json!({
            "provider": "openai-responses",
            "api_base": "https://api.openai.com/v1"
        });
        let (result, dropped) = switch_provider(&mut settings, provider::ANTHROPIC, &json!({})).unwrap();
        assert_eq!(result.get("provider").and_then(Value::as_str), Some(provider::ANTHROPIC));
        assert!(dropped.is_empty() || dropped.contains(&"api_base".to_string()));
    }

    #[test]
    fn saved_models_returns_none_without_connection() {
        let cfg = json!({"connection_id": "nonexistent"});
        assert!(saved_models(&cfg).is_none());
    }
}

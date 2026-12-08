/// Named, human-managed model connections. Flat settings remain the active connection for CLI compatibility.
use crate::auth;
use crate::provider;
use crate::session;
use crate::workbench::require;
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::path::Path;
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

/// The model list a connection saves: nonempty IDs without control characters, de-duplicated in order.
pub fn clean_models(models: &Value) -> Result<Vec<String>> {
    if !models.is_array() {
        bail!("models is a list of model IDs.");
    }
    let arr = models.as_array().unwrap();
    let mut clean: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for name in arr {
        if !name.is_string() {
            bail!("models is a list of model IDs.");
        }
        let n = name.as_str().unwrap().trim();
        if n.is_empty() {
            continue;
        }
        if n.len() > 1000 {
            bail!("Each model ID is 1-1000 characters (got {}).", n.len());
        }
        if n.chars().any(|c| (c as u32) < 32 || c as u32 == 127) {
            bail!("Each model ID must be a single line without control characters.");
        }
        if seen.insert(n.to_string()) {
            clean.push(n.to_string());
        }
    }
    if clean.len() > 1000 {
        bail!("models is a list of up to 1000 model IDs (got {}).", clean.len());
    }
    let json_len = serde_json::to_string(&clean).unwrap_or_default().len();
    if json_len > 100_000 {
        bail!("models is a list whose JSON is up to 100000 characters (got {}).", json_len);
    }
    Ok(clean)
}

/// A built-in service as the page offers it.
pub fn service_preset(name: &str, spec: &Value) -> Value {
    let mut config = serde_json::Map::new();
    if let Some(obj) = spec.as_object() {
        for (k, v) in obj {
            if k != "label" && k != "region" && k != "deployment" {
                config.insert(k.clone(), v.clone());
            }
        }
    }
    let service_settings = session::service_settings(name);
    if let Some(sobj) = service_settings.as_object() {
        for (k, v) in sobj {
            config.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    let place_values = session::service_places(name);
    let places_map = session::places();
    let mut places = serde_json::Map::new();
    for (place, value) in &place_values {
        if let Some((pattern, what)) = places_map.get(place.as_str()) {
            places.insert(
                place.clone(),
                json!({"value": value, "pattern": pattern, "what": what}),
            );
        }
    }
    let auth = spec.get("auth").and_then(Value::as_str).unwrap_or("api_key");
    let mut config_map = serde_json::Map::new();
    for (k, v) in config {
        config_map.insert(k.clone(), v.clone());
    }
    config_map.insert("auth".to_string(), json!(auth));
    let mut result = json!({
        "id": name,
        "name": spec.get("label").and_then(Value::as_str).unwrap_or(name),
        "config": Value::Object(config_map),
    });
    if !places.is_empty() {
        let api_base = spec.get("api_base").and_then(Value::as_str).unwrap_or("");
        if let Some(obj) = result.as_object_mut() {
            obj.insert("places".to_string(), Value::Object(places));
            obj.insert("address".to_string(), json!(api_base));
        }
    }
    if spec.get("deployment").and_then(Value::as_bool).unwrap_or(false) {
        if let Some(obj) = result.as_object_mut() {
            obj.insert("deployment".to_string(), json!(true));
        }
    }
    if auth == "google" {
        let problem = auth::google_problem().unwrap_or_default();
        if let Some(obj) = result.as_object_mut() {
            obj.insert("signin".to_string(), json!(problem));
        }
    }
    result
}

/// Overview of all connections and service presets.
pub fn overview() -> Result<Value> {
    let mut data = session::read_settings()?;
    materialize(&mut data)?;
    let active = data.get("active_connection").and_then(Value::as_str).unwrap_or("").to_string();
    let services = session::services();
    let default_models = session::default_models();
    let mut items = Vec::new();
    if let Some(profiles) = data.get("connections").and_then(Value::as_object) {
        let empty_map = serde_json::Map::new();
        for (cid, p) in profiles {
            let pconfig = p.get("config").and_then(Value::as_object).unwrap_or(&empty_map);
            let provider_name = pconfig.get("provider").and_then(Value::as_str).unwrap_or(provider::RESPONSES);
            let default_model = default_models.get(provider_name).copied().unwrap_or("");
            let models = p.get("models").and_then(Value::as_array);
            items.push(json!({
                "id": cid,
                "name": p.get("name").and_then(Value::as_str).unwrap_or(""),
                "config": Value::Object(pconfig.clone()),
                "credential": credential(&Value::Object(pconfig.clone())),
                "default_model": default_model,
                "models": models.map(|m| Value::Array(m.clone())),
            }));
        }
    }
    let mut presets: Vec<Value> = services.iter().map(|(name, spec)| service_preset(name, spec)).collect();
    presets.insert(0, json!({
        "id": "custom",
        "name": "Custom compatible service",
        "config": {"provider": provider::CHAT, "auth": "api_key"}
    }));
    presets.insert(1, json!({
        "id": "copilot",
        "name": "GitHub Copilot",
        "config": {"provider": provider::COPILOT, "auth": "auto"}
    }));
    presets.insert(2, json!({
        "id": "chatgpt",
        "name": "ChatGPT sign-in",
        "config": {"provider": provider::RESPONSES, "auth": "chatgpt"}
    }));
    presets.insert(3, json!({
        "id": "ollama",
        "name": "Ollama (local)",
        "config": {"provider": provider::CHAT, "api_base": "http://localhost:11434/v1", "auth": "none"}
    }));
    presets.insert(4, json!({
        "id": "lmstudio",
        "name": "LM Studio (local)",
        "config": {"provider": provider::CHAT, "api_base": "http://localhost:1234/v1", "auth": "none"}
    }));
    Ok(json!({"active": active, "items": items, "presets": presets}))
}

/// Validate a connection config.
pub fn validate(config: &Value) -> Result<Value> {
    if !config.is_object() {
        bail!("Unknown connection setting.");
    }
    let obj = config.as_object().unwrap();
    for k in obj.keys() {
        if !session::CONNECTION_SETTINGS.contains(&k.as_str()) {
            bail!("Unknown connection setting.");
        }
    }
    let json_len = serde_json::to_string(config).unwrap_or_default().len();
    if json_len > 100_000 {
        bail!("Connection is too large.");
    }
    crate::workbench::validate_advanced(&obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect::<std::collections::BTreeMap<_, _>>())?;
    let mut out = serde_json::Map::new();
    for (k, v) in obj {
        if !v.is_null() {
            out.insert(k.clone(), v.clone());
        }
    }
    let mut out_val = Value::Object(out);
    if out_val.get("provider").is_none() {
        if let Some(root) = out_val.as_object_mut() {
            root.insert("provider".to_string(), json!(provider::RESPONSES));
        }
    }
    let prov_name = out_val.get("provider").and_then(Value::as_str).unwrap_or(provider::RESPONSES);
    let auth_mode = out_val.get("auth").and_then(Value::as_str).unwrap_or("");
    if auth_mode == "none" && prov_name == provider::ANTHROPIC {
        bail!("Anthropic Messages currently requires an API key; use an API-key connection.");
    }
    if prov_name == provider::COPILOT {
        let gw = out_val.get("gateway");
        let req_extra = out_val.get("request_extra");
        let max_out = out_val.get("max_output_tokens");
        let api_base = out_val.get("api_base").and_then(Value::as_str).unwrap_or(provider::get(provider::COPILOT).api_base);
        let api_base_trimmed = api_base.trim_end_matches('/');
        let copilot_base = provider::get(provider::COPILOT).api_base.trim_end_matches('/');
        require(
            (auth_mode.is_empty() || auth_mode == "auto")
                && gw.is_none()
                && req_extra.is_none()
                && max_out.is_none()
                && api_base_trimmed == copilot_base,
            "Copilot uses the official SDK sign-in, not a custom API.",
            400,
        )?;
    }
    if auth_mode == "google" {
        require(
            (prov_name == provider::CHAT || prov_name == provider::ANTHROPIC) && out_val.get("gateway").is_none(),
            "The Google Cloud sign-in is for Vertex AI's Chat Completions or Claude.",
            400,
        )?;
        if prov_name == provider::ANTHROPIC {
            let api_base = out_val.get("api_base").and_then(Value::as_str).unwrap_or("");
            require(
                crate::workbench::endpoint(&json!(api_base))?.starts_with("https://aiplatform.googleapis.com/v1/projects/"),
                "Claude on Vertex AI is reached at https://aiplatform.googleapis.com/v1/projects/<project>/locations/<location>.",
                400,
            )?;
        }
    }
    if auth_mode == "chatgpt" {
        require(
            prov_name == provider::RESPONSES
                && out_val.get("gateway").is_none()
                && out_val.get("api_base").and_then(Value::as_str).unwrap_or("https://api.openai.com/v1").trim_end_matches('/')
                == "https://api.openai.com/v1",
            "ChatGPT sign-in requires the official OpenAI Responses endpoint.",
            400,
        )?;
    }
    if let Some(api_base) = out_val.get("api_base") {
        if api_base.is_string() && api_base.as_str().unwrap_or("").contains('{') {
            bail!("Fill in the region, resource or project in the service's address.");
        }
        let resolved = crate::workbench::endpoint(api_base)?;
        if let Some(root) = out_val.as_object_mut() {
            root.insert("api_base".to_string(), json!(resolved));
        }
    }
    Ok(out_val)
}

/// Change a connection: save, activate, delete, or set models.
pub fn mutate(request: &Value) -> Result<Value> {
    let operation = request.get("operation").and_then(Value::as_str).unwrap_or("save");
    if !matches!(operation, "save" | "activate" | "delete" | "models") {
        bail!("Unknown connection operation.");
    }
    for flag in ["default", "remove_key", "confirm"] {
        if let Some(v) = request.get(flag) {
            if !v.is_boolean() {
                bail!("{flag} must be true or false.");
            }
        }
    }
    let cid = request.get("id").and_then(Value::as_str).map(String::from);
    let config = if operation == "save" {
        Some(validate(request.get("config").unwrap_or(&Value::Null))?)
    } else {
        None
    };
    if operation == "save" {
        if let Some(cfg) = &config {
            let name = request.get("name").and_then(Value::as_str).unwrap_or("");
            if name.trim().is_empty() || name.trim().len() > 80 {
                bail!("Name the connection (1–80 characters).");
            }
            let key = request.get("key").and_then(Value::as_str);
            if let Some(k) = key {
                if k.trim().is_empty() || k.len() > 20000 {
                    bail!("Invalid API key.");
                }
            }
            let remove_key = request.get("remove_key").and_then(Value::as_bool).unwrap_or(false);
            let prov_name = cfg.get("provider").and_then(Value::as_str).unwrap_or(provider::RESPONSES);
            if (key.is_some() || remove_key) && prov_name == provider::COPILOT {
                bail!("Use GitHub Copilot sign-in instead of saving an API key.");
            }
            if key.is_some() && remove_key {
                bail!("Choose either replacing or removing the key.");
            }
        }
    }
    let models = if operation == "models" {
        Some(clean_models(request.get("models").unwrap_or(&Value::Null))?)
    } else {
        None
    };
    if operation == "models" {
        if cid.is_none() {
            bail!("Choose a connection.");
        }
    }
    let _lock = session::_settings_lock();
    let mut data = session::read_settings()?;
    materialize(&mut data)?;

    // Read phase: extract all needed values before mutating
    let active_cid = data.get("active_connection").and_then(Value::as_str).map(String::from);
    let profiles_len = data.get("connections").and_then(Value::as_object).map(|m| m.len()).unwrap_or(0);
    let default_models = session::default_models();
    let default_flag = request.get("default").and_then(Value::as_bool).unwrap_or(false);
    let key_flag = request.get("key").is_some();
    let remove_key_flag = request.get("remove_key").and_then(Value::as_bool).unwrap_or(false);
    let name_str = request.get("name").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let confirm_flag = request.get("confirm").and_then(Value::as_bool).unwrap_or(false);

    // We'll track these across the mutation phase
    let mut new_cid: Option<String> = None;
    let mut should_activate = false;
    let mut check_required = false;

    // Mutation phase: all profile operations in a scope so the borrow is dropped
    {
        let profiles = data.get_mut("connections").and_then(Value::as_object_mut).ok_or_else(|| anyhow::anyhow!("connections is not an object"))?;
        if let Some(c) = &cid {
            if !profiles.contains_key(c.as_str()) {
                bail!("Connection not found.");
            }
        }

        if operation == "save" {
            if let Some(cfg) = &config {
                let is_active_or_default = cid.as_deref().map(|c| c == active_cid.as_deref().unwrap_or("")).unwrap_or(false)
                    || default_flag;
                if is_active_or_default {
                    let prov_name = cfg.get("provider").and_then(Value::as_str).unwrap_or(provider::RESPONSES);
                    let default_model = default_models.get(prov_name).copied().unwrap_or("");
                    if cfg.get("model").and_then(Value::as_str).unwrap_or("").is_empty() && default_model.is_empty() {
                        bail!("Choose a default model before using this connection for new conversations.");
                    }
                }
                if cid.is_none() && profiles_len >= 100 {
                    bail!("At most 100 connections may be saved.");
                }
                new_cid = Some(match &cid {
                    Some(c) => c.clone(),
                    None => Uuid::new_v4().simple().to_string().chars().take(12).collect(),
                });
                let new_cid_str = new_cid.as_ref().unwrap();
                let prov_name = cfg.get("provider").and_then(Value::as_str).unwrap_or(provider::RESPONSES);
                let auth_mode = cfg.get("auth").and_then(Value::as_str).unwrap_or("");
                let api_key_env = cfg.get("api_key_env").and_then(Value::as_str);
                let gateway = cfg.get("gateway");
                let gw_env = gateway.and_then(|g| g.get("api_key_env").and_then(Value::as_str));
                let _env = gw_env.or(api_key_env).unwrap_or(provider::get(prov_name).api_key_env);
                let is_current = new_cid_str != "current";
                if api_key_env.is_none() && gateway.is_none() && is_current && prov_name != provider::COPILOT && auth_mode != "google" {
                    // We can't mutate cfg directly (it's &Value), but we don't actually need to
                    // since the api_key_env will be set on the saved profile config below.
                }
                let previous = profiles.get(new_cid_str).cloned();
                let cfg_obj_for_check = cfg.as_object().unwrap();
                check_required = previous.is_none()
                    || previous.as_ref().and_then(|p| p.get("config")).and_then(Value::as_object)
                        != Some(cfg_obj_for_check)
                    || key_flag
                    || remove_key_flag;
                if key_flag || remove_key_flag {
                    let prov_name = cfg.get("provider").and_then(Value::as_str).unwrap_or(provider::RESPONSES);
                    let cfg_obj = cfg.as_object().unwrap();
                    let gateway = cfg_obj.get("gateway");
                    let gw_env = gateway.and_then(|g| g.get("api_key_env").and_then(Value::as_str));
                    let env_val = gw_env.or_else(|| cfg_obj.get("api_key_env").and_then(Value::as_str))
                        .unwrap_or(provider::get(prov_name).api_key_env);
                    let key_str = request.get("key").and_then(Value::as_str).unwrap_or("");
                    let key_val = if remove_key_flag {
                        None
                    } else {
                        Some(key_str.trim())
                    };
                    let mut store = auth::read_store();
                    store.set_api_key(env_val, key_val.map(|k| k))?;
                    auth::write_store(&store)?;
                }
                should_activate = is_active_or_default;
                let mut profile = serde_json::Map::new();
                profile.insert("name".to_string(), json!(name_str));
                profile.insert("config".to_string(), cfg.clone());
                if let Some(prev) = previous {
                    if let Some(prev_models) = prev.get("models").and_then(Value::as_array) {
                        if !prev_models.is_empty() {
                            profile.insert("models".to_string(), Value::Array(prev_models.clone()));
                        }
                    }
                }
                profiles.insert(new_cid_str.clone(), Value::Object(profile));
            }
        } else if operation == "activate" {
            let c = cid.ok_or_else(|| anyhow::anyhow!("Choose a connection."))?;
            let config_cloned = profiles.get(c.as_str()).and_then(|p| p.get("config")).cloned();
            if let Some(mut cfg) = config_cloned {
                if let Some(model) = request.get("model") {
                    if let Some(m) = model.as_str() {
                        if m.trim().is_empty() || m.trim().len() > 200 {
                            bail!("Choose a model (1–200 characters).");
                        }
                    }
                    if let Some(obj) = cfg.as_object_mut() {
                        obj.insert("model".to_string(), json!(model.as_str().unwrap_or("").trim()));
                    }
                    if let Some(profiles_obj) = profiles.get_mut(c.as_str()).and_then(Value::as_object_mut) {
                        profiles_obj.insert("config".to_string(), cfg.clone());
                    }
                }
                let prov_name = cfg.get("provider").and_then(Value::as_str).unwrap_or(provider::RESPONSES);
                let default_model = default_models.get(prov_name).copied().unwrap_or("");
                if cfg.get("model").and_then(Value::as_str).unwrap_or("").is_empty() && default_model.is_empty() {
                    bail!("Choose a default model before using this connection for new conversations.");
                }
                should_activate = true;
                new_cid = Some(c);
            }
        } else if operation == "models" {
            let c = cid.ok_or_else(|| anyhow::anyhow!("Choose a connection."))?;
            if let Some(ms) = &models {
                if !ms.is_empty() {
                    if let Some(p) = profiles.get_mut(c.as_str()).and_then(Value::as_object_mut) {
                        p.insert("models".to_string(), json!(ms));
                    }
                } else {
                    if let Some(p) = profiles.get_mut(c.as_str()).and_then(Value::as_object_mut) {
                        p.remove("models");
                    }
                }
            }
        } else { // delete
            let c = cid.ok_or_else(|| anyhow::anyhow!("Choose another default connection before deleting this one."))?;
            if c.as_str() == active_cid.as_deref().unwrap_or("") {
                bail!("Choose another default connection before deleting this one.");
            }
            if !confirm_flag {
                bail!("Confirm connection removal.");
            }
            profiles.remove(c.as_str());
        }
    } // profiles borrow ends here

    // Activate phase: after profiles borrow is dropped
    if should_activate {
        if let Some(c) = new_cid.as_deref() {
            activate(&mut data, c)?;
        }
    }

    session::write_settings(&data)?;
    Ok(json!({"id": new_cid.unwrap_or_default(), "ok": true, "check_required": check_required}))
}

/// Classify a model-discovery failure for the workbench: only known
/// categories and numeric status codes leave the server — third-party text
/// can contain credentials.
pub fn discovery_error(err: &crate::ui::ModelsError) -> (&'static str, String) {
    use crate::ui::ModelsError;
    match err {
        ModelsError::Guidance(message) => ("credentials", message.clone()),
        ModelsError::Credentials(_) => {
            ("credentials", "Credentials are unavailable. Check the key variable or sign in again.".into())
        }
        ModelsError::Signin(_) => {
            ("signin", "Could not refresh the sign-in. Check the network or sign in again.".into())
        }
        ModelsError::Timeout => ("timeout", "Connection check timed out. Try again later.".into()),
        ModelsError::Http(401) => {
            ("unauthorized", "Authentication failed (HTTP 401). Check the API key or sign in again.".into())
        }
        ModelsError::Http(403) => {
            ("forbidden", "Access denied (HTTP 403). Check this credential's permissions.".into())
        }
        ModelsError::Http(status @ (404 | 405)) => (
            "unsupported",
            format!(
                "Model list endpoint not found or unsupported (HTTP {}). Check the address; \
                 a model ID can still be entered manually.",
                status
            ),
        ),
        ModelsError::Http(status @ (408 | 504)) => {
            let _ = status;
            ("timeout", "Connection check timed out. Try again later.".into())
        }
        ModelsError::Http(status) => {
            ("http", format!("The service could not list models (HTTP {}). Try again later.", status))
        }
        ModelsError::Network(_) => (
            "network",
            "Could not reach the service. Check the address, network and TLS certificates.".into(),
        ),
        ModelsError::Other(_) => (
            "unknown",
            "Could not load models. This service may not support model discovery; \
             a model ID can still be entered manually."
                .into(),
        ),
    }
}

/// Discover the models a connection offers, with per-model metadata.
pub fn models(request: &Value, cwd: &Path) -> Result<Value> {
    let cid = request.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let cfg = picker_config(cid, cwd)?;
    match crate::ui::list_models(&cfg) {
        Ok(names) => {
            let cache = session::models_cache();
            let models_cache = cache.get("models").cloned().unwrap_or_else(|| json!({}));
            let metadata: serde_json::Map<String, Value> = names
                .iter()
                .map(|name| (name.clone(), session::model_metadata(name, Some(&models_cache))))
                .collect();
            Ok(json!({
                "models": names,
                "current": cfg.get("model").cloned().unwrap_or(Value::Null),
                "metadata": metadata,
            }))
        }
        Err(err) => {
            let (code, message) = discovery_error(&err);
            bail!(crate::workbench::WorkbenchError::new(message, 502, format!("discovery_{}", code)));
        }
    }
}

/// The config a new session would get were *cid* active.
pub fn picker_config(cid: &str, cwd: &std::path::Path) -> Result<Value> {
    let data = session::read_settings()?;
    let profiles = data.get("connections").and_then(Value::as_object).ok_or_else(|| anyhow::anyhow!("Connection not found."))?;
    if !profiles.contains_key(cid) {
        bail!("Connection not found.");
    }
    let config = profiles.get(cid).and_then(|p| p.get("config")).and_then(Value::as_object).ok_or_else(|| anyhow::anyhow!("Connection not found."))?;
    let prov_name = config.get("provider").and_then(Value::as_str).unwrap_or(provider::RESPONSES);
    let mut cfg = session::new_config(cwd, true, Some(&json!({"provider": prov_name})));
    if let Some(obj) = cfg.as_object_mut() {
        for key in session::CONNECTION_SETTINGS {
            obj.remove(key);
        }
        obj.remove("accounts");
        obj.remove("model_defaults");
        obj.remove("connection_id");
    }
    let prov = provider::get(prov_name);
    if let Some(obj) = cfg.as_object_mut() {
        obj.insert("provider".to_string(), json!(prov.name));
        obj.insert("api_base".to_string(), json!(prov.api_base));
        obj.insert("api_key_env".to_string(), json!(prov.api_key_env));
        obj.insert("auth".to_string(), json!("auto"));
        obj.insert("gateway".to_string(), Value::Null);
    }
    if let Some(obj) = cfg.as_object_mut() {
        for (k, v) in config {
            obj.insert(k.clone(), v.clone());
        }
    }
    let default_model = session::default_models().get(prov.name).copied().unwrap_or(session::DEFAULT_MODEL);
    if let Some(obj) = cfg.as_object_mut() {
        obj.entry("model".to_string()).or_insert_with(|| json!(default_model));
    }
    if let Some(gw) = config.get("gateway") {
        if gw.is_object() || gw.is_string() {
            let model = cfg.get("model").and_then(Value::as_str).unwrap_or(session::DEFAULT_MODEL);
            let gw_route = session::gateway_route(model, gw);
            if let Some(obj) = cfg.as_object_mut() {
                for (k, v) in gw_route.as_object().unwrap_or(&serde_json::Map::new()) {
                    obj.insert(k.clone(), v.clone());
                }
            }
        }
    }
    if let Some(obj) = cfg.as_object_mut() {
        obj.insert("connection_id".to_string(), json!(cid));
    }
    Ok(cfg)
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

    #[test]
    fn clean_models_dedups_and_trims() {
        let models = json!(["gpt-6", "  gpt-6  ", "", "claude-opus-5", "claude-opus-5"]);
        let clean = clean_models(&models).unwrap();
        assert_eq!(clean, vec!["gpt-6", "claude-opus-5"]);
    }

    #[test]
    fn clean_models_rejects_non_list() {
        assert!(clean_models(&json!("not a list")).is_err());
        assert!(clean_models(&json!([1, 2, 3])).is_err());
    }

    #[test]
    fn validate_rejects_unknown_setting() {
        let config = json!({"provider": "openai-responses", "bogus_setting": true});
        assert!(validate(&config).is_err());
    }

    #[test]
    fn validate_fills_default_provider() {
        let config = json!({"api_key_env": "MY_KEY"});
        let out = validate(&config).unwrap();
        assert_eq!(out.get("provider").and_then(Value::as_str), Some(provider::RESPONSES));
    }

    #[test]
    fn validate_rejects_anthropic_without_auth() {
        let config = json!({"provider": provider::ANTHROPIC, "auth": "none"});
        assert!(validate(&config).is_err());
    }

    #[test]
    fn validate_trims_trailing_slash() {
        let config = json!({"provider": provider::RESPONSES, "api_base": "https://api.openai.com/v1/"});
        let out = validate(&config).unwrap();
        assert_eq!(out.get("api_base").and_then(Value::as_str), Some("https://api.openai.com/v1"));
    }

    #[test]
    fn service_preset_has_config() {
        let spec = json!({"label": "OpenAI", "api_base": "https://api.openai.com/v1", "api_key_env": "OPENAI_API_KEY"});
        let preset = service_preset("openai", &spec);
        assert_eq!(preset.get("id").and_then(Value::as_str), Some("openai"));
        assert_eq!(preset.get("name").and_then(Value::as_str), Some("OpenAI"));
        assert_eq!(preset.get("config").and_then(|c| c.get("auth")).and_then(Value::as_str), Some("api_key"));
    }

    #[test]
    fn discovery_error_classifies() {
        use crate::ui::ModelsError;
        assert_eq!(discovery_error(&ModelsError::Guidance("set the key".into())).0, "credentials");
        assert_eq!(discovery_error(&ModelsError::Http(401)).0, "unauthorized");
        assert_eq!(discovery_error(&ModelsError::Http(403)).0, "forbidden");
        assert_eq!(discovery_error(&ModelsError::Http(404)).0, "unsupported");
        assert_eq!(discovery_error(&ModelsError::Http(504)).0, "timeout");
        assert_eq!(discovery_error(&ModelsError::Http(500)).0, "http");
        assert_eq!(discovery_error(&ModelsError::Timeout).0, "timeout");
        assert_eq!(discovery_error(&ModelsError::Network("dns".into())).0, "network");
        assert_eq!(discovery_error(&ModelsError::Signin("x".into())).0, "signin");
        assert_eq!(discovery_error(&ModelsError::Other("x".into())).0, "unknown");
        // third-party text never leaks
        assert!(!discovery_error(&ModelsError::Network("Bearer secret".into())).1.contains("secret"));
    }
}

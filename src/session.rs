use crate::config::{self, Config};
use crate::modelmetadata;
use crate::pricing;
use crate::provider;
use crate::util;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

static SETTINGS_MUTEX: Mutex<()> = Mutex::new(());

/// Provider settings that belong to a connection profile.
pub const PROVIDER_SETTINGS: [&str; 9] = [
    "model", "api_base", "auth", "api_key_env", "request_extra", "context_window",
    "max_output_tokens", "model_options", "service_tier",
];

/// All settings that describe a connection (provider + provider settings).
pub const CONNECTION_SETTINGS: [&str; 12] = [
    "provider", "gateway", "reasoning_effort",
    "model", "api_base", "auth", "api_key_env", "request_extra", "context_window",
    "max_output_tokens", "model_options", "service_tier",
];

/// Built-in service presets for connections (label, provider, api_key_env, api_base, default_model).
static SERVICES_MAP: OnceLock<HashMap<&'static str, Value>> = OnceLock::new();

pub fn services() -> &'static HashMap<&'static str, Value> {
    SERVICES_MAP.get_or_init(|| {
        let mut m = HashMap::new();
        m.insert("openai", json!({"label": "OpenAI", "provider": provider::RESPONSES, "api_key_env": "OPENAI_API_KEY"}));
        m.insert("anthropic", json!({"label": "Anthropic", "provider": provider::ANTHROPIC, "api_key_env": "ANTHROPIC_API_KEY"}));
        m.insert("openrouter", json!({"label": "OpenRouter", "provider": provider::CHAT, "api_key_env": "OPENROUTER_API_KEY", "api_base": "https://openrouter.ai/api/v1", "model": "anthropic/claude-opus-5.5"}));
        m.insert("gemini", json!({"label": "Google Gemini", "provider": provider::CHAT, "api_key_env": "GEMINI_API_KEY", "api_base": "https://generativelanguage.googleapis.com/v1beta/openai", "model": "gemini-4-neon"}));
        m.insert("deepseek", json!({"label": "DeepSeek", "provider": provider::CHAT, "api_key_env": "DEEPSEEK_API_KEY", "api_base": "https://api.deepseek.com/v1", "model": "deepseek-v4-pro"}));
        m.insert("kimi", json!({"label": "Moonshot Kimi", "provider": provider::CHAT, "api_key_env": "MOONSHOT_API_KEY", "api_base": "https://api.moonshot.ai/v1", "model": "kimi-k3.1-pro"}));
        m.insert("kimi-cn", json!({"label": "Moonshot Kimi (CN)", "provider": provider::CHAT, "api_key_env": "MOONSHOT_API_KEY", "api_base": "https://api.moonshot.cn/v1", "model": "kimi-k3.1-pro"}));
        m.insert("qwen", json!({"label": "Alibaba Qwen", "provider": provider::CHAT, "api_key_env": "DASHSCOPE_API_KEY", "api_base": "https://dashscope-intl.aliyuncs.com/compatible-mode/v1", "model": "qwen3.8-max"}));
        m.insert("qwen-cn", json!({"label": "Alibaba Qwen (CN)", "provider": provider::CHAT, "api_key_env": "DASHSCOPE_API_KEY", "api_base": "https://dashscope.aliyuncs.com/compatible-mode/v1", "model": "qwen3.8-max"}));
        m.insert("zai", json!({"label": "Z.ai GLM", "provider": provider::CHAT, "api_key_env": "ZAI_API_KEY", "api_base": "https://api.z.ai/api/paas/v4", "model": "glm-5.3"}));
        m.insert("zhipu", json!({"label": "Zhipu GLM (CN)", "provider": provider::CHAT, "api_key_env": "ZHIPU_API_KEY", "api_base": "https://open.bigmodel.cn/api/paas/v4", "model": "glm-5.3"}));
        m.insert("minimax", json!({"label": "MiniMax", "provider": provider::CHAT, "api_key_env": "MINIMAX_API_KEY", "api_base": "https://api.minimax.io/v1", "model": "MiniMax-M3"}));
        m.insert("minimax-cn", json!({"label": "MiniMax (CN)", "provider": provider::CHAT, "api_key_env": "MINIMAX_API_KEY", "api_base": "https://api.minimax.cn/v1", "model": "MiniMax-M3"}));
        m.insert("xai", json!({"label": "xAI", "provider": provider::CHAT, "api_key_env": "XAI_API_KEY", "api_base": "https://api.x.ai/v1", "model": "grok-4.7"}));
        m.insert("groq", json!({"label": "Groq", "provider": provider::CHAT, "api_key_env": "GROQ_API_KEY", "api_base": "https://api.groq.com/openai/v1", "model": "openai/gpt-oss-120b"}));
        m.insert("mistral", json!({"label": "Mistral", "provider": provider::CHAT, "api_key_env": "MISTRAL_API_KEY", "api_base": "https://api.mistral.ai/v1", "model": "mistral-large-4"}));
        m.insert("bedrock", json!({"label": "Amazon Bedrock", "provider": provider::ANTHROPIC, "api_key_env": "AWS_BEARER_TOKEN_BEDROCK", "api_base": "https://bedrock-runtime.{region}.amazonaws.com/anthropic", "model": DEFAULT_MODEL, "region": "us-east-1"}));
        m.insert("bedrock-openai", json!({"label": "Bedrock (OpenAI API)", "provider": provider::CHAT, "api_key_env": "AWS_BEARER_TOKEN_BEDROCK", "api_base": "https://bedrock-runtime.{region}.amazonaws.com/openai/v1", "model": "openai.gpt-oss-120b-1:0", "region": "us-east-1"}));
        m.insert("azure", json!({"label": "Azure OpenAI", "provider": provider::RESPONSES, "api_key_env": "AZURE_OPENAI_API_KEY", "api_base": "https://{resource}.openai.azure.com/openai/v1", "model": DEFAULT_MODEL, "deployment": true}));
        m.insert("azure-claude", json!({"label": "Azure Foundry Claude", "provider": provider::ANTHROPIC, "api_key_env": "ANTHROPIC_FOUNDRY_API_KEY", "api_base": "https://{resource}.services.ai.azure.com/anthropic", "model": "claude-opus-5-5", "deployment": true}));
        m.insert("vertex", json!({"label": "Google Vertex AI", "provider": provider::CHAT, "auth": "google", "api_base": "https://aiplatform.googleapis.com/v1/projects/{project}/locations/global/endpoints/openapi", "model": "google/gemini-4-neon"}));
        m.insert("vertex-claude", json!({"label": "Vertex AI Claude", "provider": provider::ANTHROPIC, "auth": "google", "api_base": "https://aiplatform.googleapis.com/v1/projects/{project}/locations/global", "model": "claude-opus-5-5"}));
        m
    })
}

/// What a preset's address leaves open ("{region}"), pattern a value must match, and how it is described.
static PLACES_MAP: OnceLock<HashMap<&'static str, (&'static str, &'static str)>> = OnceLock::new();

pub fn places() -> &'static HashMap<&'static str, (&'static str, &'static str)> {
    PLACES_MAP.get_or_init(|| {
        let mut m = HashMap::new();
        m.insert("region", (r"[a-z]{2}(?:-[a-z]+)+-\d{1,2}", "a region name like us-east-1"));
        m.insert("resource", (r"[a-z0-9](?:[a-z0-9-]{0,62}[a-z0-9])?", "a resource name like my-resource"));
        m.insert("project", (r"[a-z][a-z0-9-]{4,28}[a-z0-9]", "a Google Cloud project ID like my-project"));
        m
    })
}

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

/// The settings, or {} when the file cannot be used.
pub fn load_settings() -> Value {
    read_settings().unwrap_or(json!({}))
}

/// Serialize config.json read-modify-write across concurrent access (within-process lock).
pub fn _settings_lock() -> impl FnOnce() {
    let _guard = SETTINGS_MUTEX.lock().unwrap();
    move || drop(_guard)
}

/// Keep the active profile in step with older CLI and Advanced settings writers.
pub fn sync_connection(data: &mut Value) {
    if let Some(obj) = data.as_object_mut() {
        let cid = obj.get("active_connection").and_then(Value::as_str).map(String::from);
        let profile_exists = obj.get("connections")
            .and_then(Value::as_object)
            .and_then(|p| p.get(cid.as_deref().unwrap_or("")))
            .and_then(Value::as_object)
            .is_some();
        if let Some(cid) = cid {
            if profile_exists {
                let mut config = serde_json::Map::new();
                for key in CONNECTION_SETTINGS {
                    if let Some(v) = obj.get(key) {
                        config.insert(key.to_string(), v.clone());
                    }
                }
                if !config.is_empty() {
                    if let Some(profiles_mut) = obj.get_mut("connections").and_then(Value::as_object_mut) {
                        if let Some(p) = profiles_mut.get_mut(&cid) {
                            if let Some(pc) = p.as_object_mut() {
                                pc.insert("config".to_string(), Value::Object(config));
                            }
                        }
                    }
                }
            }
        }
    }
}

/// What *service*'s address leaves open, each with the value offered first.
pub fn service_places(service: &str) -> HashMap<String, String> {
    let mut places = HashMap::new();
    if let Some(preset) = services().get(service) {
        let api_base = preset.get("api_base").and_then(Value::as_str).unwrap_or("");
        for place in api_base.split('{').skip(1) {
            if let Some(end) = place.find('}') {
                let name = &place[..end];
                let value = match name {
                    "region" => std::env::var("AWS_REGION")
                        .or_else(|_| std::env::var("AWS_DEFAULT_REGION"))
                        .unwrap_or_default(),
                    "project" => std::env::var("GOOGLE_CLOUD_PROJECT")
                        .or_else(|_| std::env::var("CLOUDSDK_CORE_PROJECT"))
                        .or_else(|_| std::env::var("GCLOUD_PROJECT"))
                        .unwrap_or_default(),
                    _ => String::new(),
                };
                let preset_value = preset.get(name).and_then(Value::as_str).unwrap_or("");
                places.insert(name.to_string(), if value.is_empty() { preset_value.to_string() } else { value });
            }
        }
    }
    places
}

/// What a key service sets besides its provider: its address, the variable its key is saved under and its model.
pub fn service_settings(service: &str) -> Value {
    if let Some(preset) = services().get(service) {
        let api_base = preset.get("api_base").and_then(Value::as_str).unwrap_or("");
        if api_base.is_empty() {
            return json!({});
        }
        let mut base = api_base.to_string();
        let places = service_places(service);
        for (place, value) in &places {
            base = base.replace(&format!("{{{place}}}"), value);
        }
        let mut out = serde_json::Map::new();
        out.insert("api_base".to_string(), json!(base));
        for k in ["api_key_env", "model", "auth"] {
            if let Some(v) = preset.get(k) {
                out.insert(k.to_string(), v.clone());
            }
        }
        return Value::Object(out);
    }
    json!({})
}

/// The preset an address belongs to, in whichever region it names; None for an address of the person's own.
pub fn service_of(provider: &str, api_base: &str) -> Option<&'static str> {
    let base = api_base.trim_end_matches('/');
    for (name, spec) in services().iter() {
        let prov = spec.get("provider").and_then(Value::as_str).unwrap_or("");
        if prov != provider {
            continue;
        }
        let own = spec.get("api_base")
            .and_then(Value::as_str)
            .unwrap_or_else(|| provider::get(prov).api_base)
            .trim_end_matches('/');
        // Simple prefix match: api_base starts with the service's base up to the first {place}
        let prefix = own.split('{').next().unwrap_or(own);
        if base.starts_with(prefix) {
            return Some(name);
        }
    }
    None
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

pub const DEFAULT_MODEL: &str = "gpt-6.1-sol";
pub const MODELS_TTL_S: f64 = 24.0 * 3600.0;

static DEFAULT_MODELS: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();

pub fn default_models() -> &'static HashMap<&'static str, &'static str> {
    DEFAULT_MODELS.get_or_init(|| {
        HashMap::from([
            (provider::RESPONSES, DEFAULT_MODEL),
            (provider::ANTHROPIC, "claude-opus-5-5"),
            (provider::CHAT, ""),
            (provider::COPILOT, "auto"),
        ])
    })
}

static CONTEXT_WINDOWS: OnceLock<HashMap<&'static str, u64>> = OnceLock::new();

pub fn context_windows() -> &'static HashMap<&'static str, u64> {
    CONTEXT_WINDOWS.get_or_init(|| {
        HashMap::from([
            ("gpt-6.2-astra", 1_050_000),
            ("gpt-6.2-sol", 1_050_000),
            ("gpt-6.1-terra", 1_050_000),
            ("gpt-6.1-sol", 500_000),
            ("gpt-6-astra", 272_000),
            ("gpt-6-sol", 272_000),
            ("gpt-6-luna", 272_000),
            ("gpt-5.6-sol", 272_000),
            ("gpt-5.6-terra", 272_000),
            ("gpt-5.6-luna", 272_000),
            ("claude-fable-5-2", 1_000_000),
            ("claude-fable-5-1", 1_000_000),
            ("claude-fable-5", 1_000_000),
            ("claude-opus-5-5", 1_000_000),
            ("claude-opus-5", 1_000_000),
            ("claude-opus-4-8", 1_000_000),
            ("claude-opus-4-7", 1_000_000),
            ("claude-opus-4-6", 1_000_000),
            ("claude-sonnet-4-6", 1_000_000),
            ("claude-sonnet-5-5", 1_000_000),
            ("claude-sonnet-5", 1_000_000),
            ("claude-haiku-5-5", 1_000_000),
            ("claude-haiku-4-5", 200_000),
            ("claude-sonnet-4-5", 200_000),
            ("claude-opus-4-5", 200_000),
            ("gemini-4-neon", 1_048_576),
            ("gemini-4-hydrogen", 1_048_576),
            ("gemini-4-carbon", 1_048_576),
            ("gemini-4-argon", 1_048_576),
            ("gemini-3.8-flash", 1_048_576),
            ("gemini-3.1-pro-preview", 1_048_576),
            ("gemini-2.5-pro", 1_048_576),
            ("gemini-2.5-flash", 1_048_576),
            ("deepseek-v4-pro", 1_048_576),
            ("deepseek-v4.1-flash", 1_048_576),
            ("deepseek-v4-flash", 1_048_576),
            ("deepseek-chat", 128_000),
            ("deepseek-reasoner", 128_000),
            ("kimi-k3.1-pro", 1_048_576),
            ("kimi-k3", 1_048_576),
            ("kimi-k2.7-code", 262_144),
            ("kimi-k2.6", 262_144),
            ("qwen4-max", 1_000_000),
            ("qwen3.8-max", 1_000_000),
            ("qwen3.8-flash", 1_000_000),
            ("glm-5.3", 1_048_576),
            ("glm-5.3-flash", 1_048_576),
            ("glm-5", 200_000),
            ("glm-4.7", 200_000),
            ("MiniMax-M3", 1_000_000),
            ("MiniMax-M3.1-Flash", 1_048_576),
            ("minimax-m3", 1_000_000),
            ("minimax-m3.1-flash", 1_048_576),
            ("mistral-large-4", 1_048_576),
            ("mistral-large-4-0", 1_048_576),
            ("devstral-2512", 262_144),
            ("gpt-oss-120b", 131_072),
            ("grok-4.7", 500_000),
            ("grok-4.6", 500_000),
            ("grok-4.5", 500_000),
            ("grok-4", 256_000),
        ])
    })
}

/// The "gateway" setting: one service that serves GPT through the Responses API and Claude through the Messages API.
pub fn gateway() -> Option<Value> {
    read_settings().ok().and_then(|s| s.get("gateway").cloned()).filter(|g| g.is_object() && g.get("api_base").is_some())
}

/// Provider settings for *model* through the gateway.
pub fn gateway_route(model: &str, gw: &Value) -> Value {
    let base = gw.get("api_base").and_then(Value::as_str).unwrap_or("").trim_end_matches('/').to_string();
    let api_key_env = gw.get("api_key_env").cloned();
    let accounts = gw.get("accounts").cloned();
    if model.contains("claude-") {
        let api_base = gw.get("anthropic_api_base").and_then(Value::as_str).map(|s| s.to_string()).unwrap_or_else(|| {
            if base.ends_with("/v1") {
                base[..base.len() - 3].to_string()
            } else {
                base.clone()
            }
        });
        json!({"provider": provider::ANTHROPIC, "api_base": api_base, "api_key_env": api_key_env, "auth": "api_key", "accounts": accounts})
    } else if model.contains("gemini-") {
        json!({"provider": provider::CHAT, "api_base": base, "api_key_env": api_key_env, "auth": "api_key", "accounts": accounts})
    } else {
        json!({"provider": provider::RESPONSES, "api_base": base, "api_key_env": api_key_env, "auth": "api_key", "accounts": accounts})
    }
}

pub fn models_cache() -> Value {
    let path = config::home().join("models.json");
    match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(v) if v.is_object() => v,
            _ => json!({}),
        },
        Err(_) => json!({}),
    }
}

pub fn models_stale() -> bool {
    let cache = models_cache();
    let fetched = cache.get("fetched").and_then(Value::as_f64).unwrap_or(0.0);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64();
    now - fetched > MODELS_TTL_S
}

pub fn context_window(model: &str, cache: Option<&Value>) -> Option<u64> {
    let known = cache.cloned().unwrap_or_else(|| models_cache().get("models").cloned().unwrap_or(json!({})));
    let bm = pricing::base_model(model);
    known.get(model).and_then(|v| modelmetadata::clean(v).get("context_window").and_then(Value::as_u64))
        .or_else(|| context_windows().get(model).copied())
        .or_else(|| context_windows().get(bm.as_str()).copied())
        .or_else(|| context_windows().get(bm.to_lowercase().as_str()).copied())
        .or_else(|| modelmetadata::lookup(model).get("context_window").and_then(Value::as_u64))
        .or_else(|| modelmetadata::lookup(&bm).get("context_window").and_then(Value::as_u64))
}

pub fn model_metadata(model: &str, cache: Option<&Value>) -> Value {
    let known = cache.cloned().unwrap_or_else(|| models_cache().get("models").cloned().unwrap_or(json!({})));
    let bm = pricing::base_model(model);
    let mut metadata = modelmetadata::lookup(model);
    if metadata.is_null() {
        metadata = modelmetadata::lookup(&bm);
    }
    let known_clean = modelmetadata::clean(known.get(model).unwrap_or(&Value::Null));
    if let Value::Object(ref mut m) = metadata {
        if let Value::Object(k) = known_clean {
            for (key, val) in k {
                m.insert(key, val);
            }
        }
    }
    if let Some(w) = context_window(model, Some(&known)) {
        if let Value::Object(ref mut m) = metadata {
            m.insert("context_window".to_string(), json!(w));
        }
    }
    modelmetadata::clean(&metadata)
}

pub fn set_title(d: &Path, title: &str) -> Result<()> {
    let path = d.join("session.json");
    let mut data: Value = fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(json!({}));
    if let Value::Object(ref mut m) = data {
        m.insert("title".to_string(), json!(title));
    }
    util::write_json(&path, &data)?;
    Ok(())
}

pub fn auto_titles() -> bool {
    read_settings().ok().and_then(|s| s.get("session_titles").and_then(Value::as_str).map(String::from)).unwrap_or_else(|| "auto".to_string()) != "off"
}

pub fn find(prefix: &str) -> Option<PathBuf> {
    let root = sessions_dir();
    if !root.is_dir() {
        return None;
    }
    let mut matches = Vec::new();
    if let Ok(entries) = fs::read_dir(&root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && path.file_name().and_then(|s| s.to_str()).map(|s| s.starts_with(prefix)).unwrap_or(false) {
                matches.push(path);
            }
        }
    }
    match matches.as_slice() {
        [one] => Some(one.clone()),
        _ => None,
    }
}

fn _transcript_items(d: &Path) -> Vec<Value> {
    let data: Value = match fs::read_to_string(d.join("transcript.json")).ok().and_then(|t| serde_json::from_str(&t).ok()) {
        Some(v) => v,
        None => return Vec::new(),
    };
    let items = if data.is_object() { data.get("items").cloned() } else { Some(data) };
    match items {
        Some(Value::Array(arr)) => arr.into_iter().filter(|it| it.is_object()).collect(),
        _ => Vec::new(),
    }
}

fn clip_title(line: &str, limit: usize) -> String {
    if line.len() <= limit {
        return line.to_string();
    }
    let mut cut = line[..limit.min(line.len()) - 1].to_string();
    if let Some(space) = cut.rfind(' ') {
        if space > limit / 2 {
            cut = cut[..space].to_string();
        }
    }
    cut.trim_end_matches(|c| c == ' ' || c == ',' || c == ';' || c == ':' || c == '-').to_string() + "…"
}

fn first_user_text(d: &Path) -> String {
    for it in _transcript_items(d) {
        if it.get("role").and_then(Value::as_str) == Some("user") {
            let content = it.get("content").cloned().unwrap_or(Value::Null);
            let text = if content.is_string() {
                content.as_str().unwrap_or("").to_string()
            } else if content.is_array() {
                content.as_array().unwrap_or(&Vec::new()).iter().filter_map(|c| c.get("text").and_then(Value::as_str)).collect::<String>()
            } else {
                String::new()
            };
            let text = text.rsplit("</context>").next().unwrap_or("").trim().to_string();
            if !text.is_empty() {
                let first_line = text.split('\n').next().unwrap_or("");
                return clip_title(first_line, 80);
            }
        }
    }
    String::new()
}

pub fn info(d: &Path) -> Value {
    let mut data: Value = fs::read(d.join("session.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(json!({}));
    if !data.is_object() {
        data = json!({});
    }
    let meta: Value = fs::read(d.join(".state").join("meta.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(json!({}));
    let meta = if meta.is_object() { meta } else { json!({}) };
    if let Value::Object(ref mut m) = data {
        m.insert("turn".to_string(), meta.get("turn").cloned().unwrap_or(json!(0)));
        let updated = fs::metadata(d.join(".state").join("meta.json"))
            .ok()
            .and_then(|md| md.modified().ok())
            .map(|t| t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64())
            .unwrap_or_else(|| fs::metadata(d.join("session.json")).ok().and_then(|md| md.modified().ok()).map(|t| t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64()).unwrap_or(0.0));
        m.insert("updated".to_string(), json!(updated));
    }
    let records: Value = fs::read(d.join("messages.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(json!([]));
    let (asked, has_messages) = if records.is_array() {
        let arr = records.as_array().unwrap();
        if arr.is_empty() {
            (0.0, false)
        } else {
            let last_time = arr.last().and_then(|r| r.get("time").and_then(Value::as_f64)).unwrap_or(0.0);
            (last_time, true)
        }
    } else {
        (0.0, false)
    };
    let updated = updated_field(&data);
    let title = data.get("title").and_then(Value::as_str).map(String::from).unwrap_or_else(|| first_user_text(d));
    if let Value::Object(ref mut m) = data {
        m.insert("asked".to_string(), json!(if asked > 0.0 { asked } else { updated }));
        m.insert("has_messages".to_string(), json!(has_messages));
        m.insert("title".to_string(), json!(title));
        m.insert("path".to_string(), json!(d.display().to_string()));
        m.insert("meta".to_string(), meta);
    }
    data
}

fn updated_field(data: &Value) -> f64 {
    data.get("updated").and_then(Value::as_f64).unwrap_or(0.0)
}

pub fn for_cwd(cwd: &Path, interactive_only: bool) -> Vec<Value> {
    let root = sessions_dir();
    if !root.is_dir() {
        return Vec::new();
    }
    let mut found: Vec<Value> = Vec::new();
    if let Ok(entries) = fs::read_dir(&root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let s = info(&path);
                let cwd_match = s.get("cwd").and_then(Value::as_str).map(|c| c == cwd.to_string_lossy()).unwrap_or(false);
                let has_activity = s.get("turn").and_then(Value::as_u64).map(|t| t > 0).unwrap_or(false)
                    || s.get("has_messages").and_then(Value::as_bool).unwrap_or(false);
                let interactive_ok = s.get("interactive").and_then(Value::as_bool).unwrap_or(false) || !interactive_only;
                if cwd_match && has_activity && interactive_ok {
                    found.push(s);
                }
            }
        }
    }
    found.sort_by(|a, b| {
        let aa = a.get("asked").and_then(Value::as_f64).unwrap_or(0.0);
        let bb = b.get("asked").and_then(Value::as_f64).unwrap_or(0.0);
        bb.partial_cmp(&aa).unwrap_or(std::cmp::Ordering::Equal)
    });
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_models_has_providers() {
        let dm = default_models();
        assert_eq!(dm.get(provider::RESPONSES), Some(&DEFAULT_MODEL));
        assert_eq!(dm.get(provider::ANTHROPIC), Some(&"claude-opus-5-5"));
        assert_eq!(dm.get(provider::COPILOT), Some(&"auto"));
    }

    #[test]
    fn context_windows_has_entries() {
        let cw = context_windows();
        assert_eq!(cw.get("gpt-6.1-sol"), Some(&500_000));
        assert_eq!(cw.get("claude-opus-5-5"), Some(&1_000_000));
        assert_eq!(cw.get("grok-4"), Some(&256_000));
    }

    #[test]
    fn gateway_route_claude() {
        let gw = json!({"api_base": "http://gateway.example.com/v1", "api_key_env": "GW_KEY"});
        let route = gateway_route("claude-opus-5-5", &gw);
        assert_eq!(route.get("provider").and_then(Value::as_str), Some(provider::ANTHROPIC));
        assert_eq!(route.get("api_base").and_then(Value::as_str), Some("http://gateway.example.com"));
    }

    #[test]
    fn gateway_route_gemini() {
        let gw = json!({"api_base": "http://gateway.example.com/v1"});
        let route = gateway_route("gemini-4-neon", &gw);
        assert_eq!(route.get("provider").and_then(Value::as_str), Some(provider::CHAT));
        assert_eq!(route.get("api_base").and_then(Value::as_str), Some("http://gateway.example.com/v1"));
    }

    #[test]
    fn gateway_route_default() {
        let gw = json!({"api_base": "http://gateway.example.com"});
        let route = gateway_route("gpt-6-astra", &gw);
        assert_eq!(route.get("provider").and_then(Value::as_str), Some(provider::RESPONSES));
        assert_eq!(route.get("api_base").and_then(Value::as_str), Some("http://gateway.example.com"));
    }

    #[test]
    fn auto_titles_defaults_true() {
        assert!(auto_titles());
    }

    #[test]
    fn clip_title_truncates() {
        let long = "a very long sentence that definitely exceeds eighty characters in length here now and then";
        let clipped = clip_title(long, 80);
        assert!(clipped.len() <= 81);
        assert!(clipped.ends_with("…"));
    }

    #[test]
    fn clip_title_short_unchanged() {
        let short = "short title";
        assert_eq!(clip_title(short, 80), "short title");
    }

    #[test]
    fn context_window_known_model() {
        assert_eq!(context_window("gpt-6.1-sol", None), Some(500_000));
        assert_eq!(context_window("claude-opus-5-5", None), Some(1_000_000));
    }

    #[test]
    fn context_window_unknown_model_none() {
        assert_eq!(context_window("totally-unknown-model-xyz", None), None);
    }
}

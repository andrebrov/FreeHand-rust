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

pub const TRASHED_AT: &str = ".trashed-at";
pub const DISPLAY_NOTE: &str = "\n## Displaying images\n\nIn the web and desktop interfaces, show a local image in your reply with `![description](path/to/image.png)`.\nPaths can be absolute or relative to the working directory. Images must be in the working directory, session directory,\nor system temporary directory. Adding an image to your transcript lets you inspect it; it does not display it in your\nreply.\n";
pub const INTERACTIVE_NOTE: &str = "\nThis is an interactive session with a person. A reply without a tool call ends your turn and is shown to them; their next message continues the session.\n";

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
    // Written as an RFC3339 string by `new_session` and as epoch seconds by `create`.
    pub created: Option<Value>,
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
    sync_connection(&mut data);
    write_settings(&data)
}

/// The settings, or {} when the file cannot be used.
pub fn load_settings() -> Value {
    read_settings().unwrap_or(json!({}))
}

/// How a command the model runs reaches this Freehand: `freehand` when that name on PATH is this
/// installation, else this executable (shell-quoted). Upstream's fallback is
/// `<interpreter> -m freehand`; the Rust binary is the program itself, so it stands alone.
pub fn own_command() -> String {
    let exe = std::env::current_exe().unwrap_or_default();
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("freehand");
            let executable = is_executable(&candidate);
            if executable {
                if let (Ok(resolved), Some(parent)) =
                    (candidate.canonicalize(), exe.canonicalize().ok().and_then(|p| p.parent().map(|q| q.to_path_buf())))
                {
                    if resolved.parent() == Some(parent.as_path()) {
                        return "freehand".to_string();
                    }
                }
                break;
            }
        }
    }
    shlex_quote(&exe.to_string_lossy())
}

fn is_executable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(p).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

/// Python `shlex.quote`: safe strings pass through, others are single-quoted.
fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    let safe = s.chars().all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if safe {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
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

/// What an address's *place* accepts, and how to ask for it (upstream `PLACES`).
const PLACES: &[(&str, &str, &str)] = &[
    ("region", r"[a-z]{2}(?:-[a-z]+)+-\d{1,2}", "a region name like us-east-1"),
    ("resource", r"[a-z0-9](?:[a-z0-9-]{0,62}[a-z0-9])?", "a resource name like my-resource"),
    ("project", r"[a-z][a-z0-9-]{4,28}[a-z0-9]", "a Google Cloud project ID like my-project"),
];

/// What is wrong with *value* for an address's *place*, in words for the
/// person; None when nothing is (upstream `place_problem`).
pub fn place_problem(place: &str, value: &str) -> Option<String> {
    let (_, pattern, what) = PLACES.iter().find(|(p, _, _)| *p == place)?;
    if value.is_empty() {
        return Some(format!("Enter {what}."));
    }
    let re = regex::Regex::new(&format!("^(?:{pattern})$")).ok()?;
    if re.is_match(value) {
        None
    } else if value.contains('\'') || value.contains('\\') {
        Some(format!("{value:?} is not {what}."))
    } else {
        Some(format!("'{value}' is not {what}."))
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

/// `service_settings` with the person's own *places* (and a deployment
/// *model*) filled in (upstream `service_settings(service, places, model)`).
pub fn settings_for_service(service: &str, places: &[(String, String)], model: Option<&str>) -> Value {
    let Some(preset) = services().get(service) else { return json!({}) };
    let Some(api_base) = preset.get("api_base").and_then(Value::as_str).filter(|b| !b.is_empty()) else {
        return json!({});
    };
    let mut base = api_base.to_string();
    for (place, offered) in service_places(service) {
        let asked = places.iter().rev().find(|(p, _)| *p == place).map(|(_, v)| v.as_str());
        let value = asked.filter(|v| !v.trim().is_empty()).unwrap_or(&offered).trim();
        base = base.replace(&format!("{{{place}}}"), value);
    }
    let mut out = serde_json::Map::new();
    out.insert("api_base".to_string(), json!(base));
    for k in ["api_key_env", "model", "auth"] {
        if let Some(v) = preset.get(k) {
            out.insert(k.to_string(), v.clone());
        }
    }
    if let Some(model) = model {
        out.insert("model".to_string(), json!(model));
    }
    Value::Object(out)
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
        created: Some(Value::String(chrono::Utc::now().to_rfc3339())),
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

/// Take a session out of every list by moving it to trash/ under Freehand's home (as the web's delete does):
/// not deleted, so a mistake can be undone by moving it back. Refused while a turn runs in it elsewhere.
pub fn trash(d: &Path) -> Result<PathBuf> {
    let name = d
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let state = d.join(".state");
    fs::create_dir_all(&state)?;
    let file = fs::OpenOptions::new().create(true).append(true).open(state.join("session.lock"))?;
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            anyhow::bail!(
                "the model is working in that session in another Freehand; stop it there first"
            );
        }
    }
    let trash_dir = config::home().join("trash");
    fs::create_dir_all(&trash_dir)?;
    let mut target = trash_dir.join(&name);
    if target.exists() {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        target = trash_dir.join(format!("{name}-{now}"));
    }
    // Write the timestamp before the session becomes visible to gc.
    let _ = fs::File::create(d.join(TRASHED_AT));
    move_tree(d, &target)?;
    Ok(target)
}

fn move_tree(src: &Path, dst: &Path) -> Result<()> {
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let to = dst.join(entry.file_name());
            let ft = entry.file_type()?;
            if ft.is_dir() {
                copy_tree(&entry.path(), &to)?;
            } else if ft.is_symlink() {
                let link = fs::read_link(entry.path())?;
                #[cfg(unix)]
                std::os::unix::fs::symlink(&link, &to)?;
            } else {
                fs::copy(entry.path(), &to)?;
            }
        }
        Ok(())
    }
    copy_tree(src, dst)?;
    fs::remove_dir_all(src)?;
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

/// Every session the person has sent a message in, or that has run a model call; the one they wrote to last
/// first. (Upstream `all_sessions()`; its `info` dict's `turns` is this port's `turn`.)
pub fn all_sessions() -> Vec<Value> {
    let root = sessions_dir();
    if !root.is_dir() {
        return Vec::new();
    }
    let mut found: Vec<Value> = Vec::new();
    if let Ok(entries) = fs::read_dir(&root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && path.join("session.json").exists() {
                let s = info(&path);
                let active = s.get("turn").and_then(Value::as_u64).map(|t| t > 0).unwrap_or(false)
                    || s.get("has_messages").and_then(Value::as_bool).unwrap_or(false);
                if active {
                    found.push(s);
                }
            }
        }
    }
    found.sort_by(|a, b| {
        let asked = |s: &Value| s.get("asked").and_then(Value::as_f64).unwrap_or(0.0);
        asked(b).partial_cmp(&asked(a)).unwrap_or(std::cmp::Ordering::Equal)
    });
    found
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

/// Default reasoning effort for new sessions.
pub const DEFAULT_REASONING_EFFORT: &str = "high";
/// Settings keys that come from the person's settings file (not provider-specific).
pub const USER_SETTINGS: [&str; 18] = [
    "model", "reasoning_effort", "api_base", "auth", "api_key_env", "bash_timeout_s", "request_extra",
    "shell_environment_policy", "retry_budget_s", "request_max_retries", "stream_max_retries",
    "unbounded_connection_retries", "stream_idle_timeout_ms", "compaction", "progress_updates",
    "next_question", "context_window", "max_output_tokens",
];
pub const RETRY_BUDGET_S: Option<f64> = None;

/// Git run by Freehand itself in a folder nobody has looked at yet: a repository's own .git/config can name a
/// command (core.fsmonitor) that `git ls-files` or `git status` would run, so opening a folder would run code.
pub fn git_root(cwd: &Path) -> Option<PathBuf> {
    let out = std::process::Command::new("git")
        .args(["-c", "core.fsmonitor=false", "rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(PathBuf::from(text))
    }
}

/// What a trust decision is recorded for: the repository a folder is in, or the folder itself.
pub fn project_key(cwd: &Path) -> String {
    let resolved = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    git_root(&resolved)
        .map(|r| r.to_string_lossy().to_string())
        .unwrap_or_else(|| resolved.to_string_lossy().to_string())
}

/// True or False once the person has said whether they trust this folder, else None.
pub fn trust(cwd: &Path) -> Option<bool> {
    let settings = load_settings();
    let projects = settings.get("projects").and_then(Value::as_object);
    let level = projects.and_then(|p| p.get(&project_key(cwd))).and_then(Value::as_str);
    match level {
        Some("trusted") => Some(true),
        Some("untrusted") => Some(false),
        _ => None,
    }
}

/// Set whether the person trusts *cwd*.
pub fn set_trust(cwd: &Path, trusted: bool) -> Result<()> {
    let _unlock = _settings_lock();
    let mut data = read_settings()?;
    let mut projects: serde_json::Map<String, Value> = data
        .get("projects")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    projects.insert(project_key(cwd), json!(if trusted { "trusted" } else { "untrusted" }));
    data["projects"] = Value::Object(projects);
    write_settings(&data)
}

/// The `key: value` lines between the two `---` lines that open a SKILL.md; a value may be quoted, or run over
/// indented lines after `>` or `|`. Nothing else of YAML is read: a skill needs its name and description only.
pub fn front_matter(text: &str) -> std::collections::BTreeMap<String, String> {
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() || lines[0].trim() != "---" {
        return Default::default();
    }
    let mut out: std::collections::BTreeMap<String, String> = Default::default();
    let mut key: Option<String> = None;
    for line in &lines[1..] {
        if line.trim() == "---" {
            break;
        }
        if let Some(k) = &key {
            if line.starts_with(' ') || line.starts_with('\t') {
                if let Some(v) = out.get_mut(k) {
                    *v = format!("{} {}", *v, line.trim()).trim().to_string();
                }
                continue;
            }
        }
        let (name, sep, value) = match line.find(':') {
            Some(i) => (&line[..i], true, &line[i + 1..]),
            None => (*line, false, ""),
        };
        if !sep || name.trim().is_empty() || name.trim_start().starts_with('#') {
            continue;
        }
        let k = name.trim().to_string();
        let v = value.trim();
        let stored = if matches!(v, ">" | "|" | ">-" | "|-") {
            String::new()
        } else {
            v.trim_matches(|c| c == '"' || c == '\'').to_string()
        };
        out.insert(k.clone(), stored);
        key = Some(k);
    }
    out
}

/// Whether a skill may be offered to the model. `disable-model-invocation: true` (or yes) in a SKILL.md's
/// frontmatter keeps it out of the model's context while leaving it available to the person as a slash command.
pub fn model_invocation(value: Option<&str>) -> bool {
    !matches!(
        value.unwrap_or("").trim().to_lowercase().as_str(),
        "true" | "yes" | "1"
    )
}

/// A skill as the Agent Skills format has it: a directory with a SKILL.md.
#[derive(Debug, Clone, PartialEq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: String,
    pub model_invocation: bool,
}

/// Where skills are looked for: the person's own, then (in a folder they trust) the repository's and cwd's.
pub fn skill_dirs(cwd: &Path, project: bool) -> Vec<PathBuf> {
    skill_dirs_with_home(cwd, project, &config::home())
}

/// Where skills are looked for rooted at *home* (the person's own is *home*/skills).
pub fn skill_dirs_with_home(cwd: &Path, project: bool, home: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![home.join("skills")];
    if project {
        let resolved = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        let mut bases: Vec<PathBuf> = Vec::new();
        for base in [git_root(&resolved).unwrap_or_else(|| resolved.clone()), resolved.clone()] {
            if !bases.contains(&base) {
                bases.push(base);
            }
        }
        for base in bases {
            dirs.push(base.join(".agents").join("skills"));
            dirs.push(base.join(".freehand").join("skills"));
        }
    }
    dirs
}

/// Skills as the Agent Skills format has them: a directory with a SKILL.md that opens with a name and a
/// description. One entry per name; a later directory (the project's) replaces an earlier one (the person's).
pub fn skills(cwd: &Path, project: bool) -> Vec<Skill> {
    skills_with_home(cwd, project, &config::home())
}

/// Skills rooted at *home* (see `skills`).
pub fn skills_with_home(cwd: &Path, project: bool, home: &Path) -> Vec<Skill> {
    let mut found: Vec<Skill> = Vec::new();
    for root in skill_dirs_with_home(cwd, project, home) {
        if !root.is_dir() {
            continue;
        }
        let mut files: Vec<PathBuf> = Vec::new();
        if let Ok(entries) = fs::read_dir(&root) {
            for entry in entries.flatten() {
                let candidate = entry.path().join("SKILL.md");
                if candidate.is_file() {
                    files.push(candidate);
                }
            }
        }
        files.sort();
        for f in files {
            let text = match fs::read_to_string(&f) {
                Ok(t) => t.chars().take(8000).collect::<String>(),
                Err(_) => continue,
            };
            let meta = front_matter(&text);
            let parent_name = f
                .parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let name = meta.get("name").cloned().unwrap_or(parent_name);
            let description: String = meta
                .get("description")
                .map(|d| d.split_whitespace().collect::<Vec<_>>().join(" "))
                .unwrap_or_default()
                .chars()
                .take(500)
                .collect();
            let skill = Skill {
                name: name.clone(),
                description,
                path: f.display().to_string(),
                model_invocation: model_invocation(meta.get("disable-model-invocation").map(|s| s.as_str())),
            };
            match found.iter_mut().find(|s| s.name == name) {
                Some(existing) => *existing = skill,
                None => found.push(skill),
            }
        }
    }
    found
}

/// The reasoning efforts to offer for *model* at the config's service.
pub fn model_efforts(config: &Value, model: Option<&str>) -> Vec<String> {
    let name = model.unwrap_or(config.get("model").and_then(Value::as_str).unwrap_or(""));
    let cached = modelmetadata::clean_efforts(models_cache().get("efforts").unwrap_or(&Value::Null));
    let found = modelmetadata::efforts(&[cached, modelmetadata::bundled_efforts()], config.get("api_base").and_then(Value::as_str).unwrap_or(""), name);
    match found {
        Some(levels) => levels.into_iter().map(|l| l).collect(),
        None => modelmetadata::DEFAULT_EFFORTS.iter().map(|s| s.to_string()).collect(),
    }
}

/// The offered level nearest to *effort*, a higher one on a tie; thinking is never turned off in its place.
pub fn fit_effort(effort: Option<&str>, efforts: &[String]) -> String {
    if efforts.is_empty() {
        return effort.unwrap_or(DEFAULT_REASONING_EFFORT).to_string();
    }
    let levels = modelmetadata::LEVELS;
    let at = levels.iter().position(|&l| l == effort.unwrap_or(DEFAULT_REASONING_EFFORT))
        .unwrap_or_else(|| levels.iter().position(|&l| l == DEFAULT_REASONING_EFFORT).unwrap_or(0));
    let choices: Vec<&str> = efforts.iter().filter(|e| **e != "none").map(|s| s.as_str()).collect();
    let choices = if choices.is_empty() { efforts.iter().map(|s| s.as_str()).collect() } else { choices };
    choices.into_iter()
        .min_by_key(|e| {
            let ei = levels.iter().position(|&l| l == *e).unwrap_or(0);
            (ei.abs_diff(at), -(ei as isize))
        })
        .map(|s| s.to_string())
        .unwrap_or_else(|| effort.unwrap_or(DEFAULT_REASONING_EFFORT).to_string())
}

/// Only explicitly configured per-model options override connection defaults.
pub fn model_changes(config: &Value, model: &str) -> Value {
    let options = config.get("model_options").and_then(Value::as_object);
    let mut changed = serde_json::Map::new();
    if let Some(options) = options {
        let defaults = config.get("model_defaults").and_then(Value::as_object);
        let changed_effort = defaults.and_then(|d| d.get("reasoning_effort")).and_then(Value::as_str).unwrap_or(DEFAULT_REASONING_EFFORT);
        changed.insert("reasoning_effort".to_string(), json!(changed_effort));
        if let Some(opts) = options.get(model) {
            if let Some(opts) = opts.as_object() {
                for (k, v) in opts {
                    if !v.is_null() {
                        changed.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        if changed.get("context_window").is_none() {
            changed.insert("context_window".to_string(), json!(context_window(model, None)));
        }
    } else {
        let window = config.get("model_defaults")
            .and_then(Value::as_object)
            .and_then(|d| d.get("context_window"))
            .cloned()
            .or_else(|| context_window(model, None).map(Value::from))
            .unwrap_or(Value::Null);
        if !window.is_null() {
            changed.insert("context_window".to_string(), window);
        }
    }
    let effort = changed.get("reasoning_effort").and_then(Value::as_str).unwrap_or(DEFAULT_REASONING_EFFORT);
    let fitted = fit_effort(Some(effort), &model_efforts(config, Some(model)));
    if fitted != effort {
        changed.insert("reasoning_effort".to_string(), json!(fitted));
    }
    Value::Object(changed)
}

/// The config.json a session started in *cwd* now would get: settings, gateway route, overrides.
pub fn new_config(cwd: &Path, interactive: bool, overrides: Option<&Value>) -> Value {
    let settings = load_settings();
    let gw = settings.get("gateway").and_then(|g| if g.is_object() && g.get("api_base").is_some() { Some(g.clone()) } else { None });
    let gw = if overrides.map(|o| o.get("provider").is_some()).unwrap_or(false) { None } else { gw };
    let mut route = None;
    if let Some(gw) = &gw {
        let model = overrides.and_then(|o| o.get("model").and_then(Value::as_str))
            .or_else(|| settings.get("model").and_then(Value::as_str))
            .unwrap_or(DEFAULT_MODEL);
        let mut route_obj = gateway_route(model, gw);
        route_obj.as_object_mut().unwrap().insert("model".to_string(), json!(model));
        route = Some(route_obj);
    }
    let name = route.as_ref().and_then(|r| r.get("provider").and_then(Value::as_str))
        .or_else(|| overrides.and_then(|o| o.get("provider").and_then(Value::as_str)))
        .or_else(|| settings.get("provider").and_then(Value::as_str))
        .unwrap_or(provider::RESPONSES);
    let prov = provider::get(name);
    let mut config = serde_json::Map::new();
    config.insert("provider".to_string(), json!(name));
    config.insert("model".to_string(), json!(DEFAULT_MODELS.get().and_then(|m| m.get(name)).copied().unwrap_or(DEFAULT_MODEL)));
    config.insert("reasoning_effort".to_string(), json!(DEFAULT_REASONING_EFFORT));
    config.insert("workdir".to_string(), json!(cwd.to_string_lossy()));
    config.insert("auth".to_string(), json!("auto"));
    config.insert("api_key_env".to_string(), json!(prov.api_key_env));
    if let Some(b) = RETRY_BUDGET_S {
        config.insert("retry_budget_s".to_string(), json!(b));
    }
    if !prov.api_base.is_empty() {
        config.insert("api_base".to_string(), json!(prov.api_base));
    }
    let same = route.is_some() || (settings.get("provider").and_then(Value::as_str).unwrap_or(provider::RESPONSES) == name);
    if let Some(obj) = settings.as_object() {
        for key in USER_SETTINGS {
            if (same || !PROVIDER_SETTINGS.contains(&key)) && obj.get(key).is_some() {
                config.insert(key.to_string(), obj[key].clone());
            }
        }
    }
    if let Some(r) = route {
        if let Some(r_obj) = r.as_object() {
            for (k, v) in r_obj {
                config.insert(k.clone(), v.clone());
            }
        }
    }
    if interactive {
        config.insert("max_turns".to_string(), json!(Value::Null));
        config.insert("reasoning_summary".to_string(), json!("auto"));
        config.entry("progress_updates").or_insert_with(|| json!(true));
    }
    config.insert("gateway".to_string(), gw.map_or(json!(Value::Null), |g| g));
    config.insert("connection_id".to_string(), json!(settings.get("active_connection").and_then(Value::as_str).unwrap_or("current")));
    let model_defaults: serde_json::Map<String, Value> = ["reasoning_effort", "context_window", "max_output_tokens", "request_extra", "service_tier"]
        .iter()
        .filter_map(|k| overrides.and_then(|o| o.get(k)).or_else(|| config.get(*k)).map(|v| (k.to_string(), v.clone())))
        .collect();
    config.insert("model_defaults".to_string(), json!(model_defaults));
    let model_str = overrides.and_then(|o| o.get("model").and_then(Value::as_str))
        .or_else(|| config.get("model").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let model = model_str.as_str();
    let changes = model_changes(&Value::Object(config.clone()), model);
    if let Value::Object(changes_obj) = changes {
        for (k, v) in changes_obj {
            config.insert(k, v);
        }
    }
    if let Some(o) = overrides {
        if let Some(o_obj) = o.as_object() {
            for (k, v) in o_obj {
                config.insert(k.clone(), v.clone());
            }
        }
    }
    if config.get("context_window").is_none() && !model.is_empty() {
        if let Some(w) = context_window(model, None) {
            config.insert("context_window".to_string(), json!(w));
        }
    }
    let current_effort = config.get("reasoning_effort").and_then(Value::as_str);
    let efforts = model_efforts(&Value::Object(config.clone()), Some(model));
    let fitted = fit_effort(current_effort, &efforts);
    config.insert("reasoning_effort".to_string(), json!(fitted));
    Value::Object(config)
}

/// Create a new session directory under sessions_dir().
pub fn create(cwd: Option<&Path>, interactive: bool, overrides: Option<&Value>, project: bool, worktree: Option<&Value>) -> Result<PathBuf> {
    create_with_web(cwd, interactive, overrides, project, worktree, false)
}

pub fn create_with_web(cwd: Option<&Path>, interactive: bool, overrides: Option<&Value>, project: bool, worktree: Option<&Value>, web: bool) -> Result<PathBuf> {
    use std::time::SystemTime;
    let sid = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs().to_string() + "-" + &uuid::Uuid::new_v4().simple().to_string()[..6];
    let d = sessions_dir().join(&sid);
    fs::create_dir_all(&d)?;
    let cwd = match cwd {
        Some(c) => c.to_path_buf(),
        None => {
            let c = crate::config::home().join("workspaces").join(&sid);
            fs::create_dir_all(&c)?;
            c
        }
    };
    let prompt = crate::PROMPT;
    let mut prompt_with_note = prompt.to_string();
    if web {
        prompt_with_note += DISPLAY_NOTE;
    }
    if interactive {
        prompt_with_note += INTERACTIVE_NOTE;
    }
    fs::write(d.join("prompt.md"), prompt_with_note)?;
    let config = new_config(&cwd, interactive, overrides);
    let trusted_in = worktree.and_then(|w| w.get("project").and_then(Value::as_str)).map(PathBuf::from).unwrap_or(cwd.clone());
    let project_instructions = if project { trust(&trusted_in).unwrap_or(false) } else { false };
    let mut config_obj = config.as_object().cloned().unwrap_or_default();
    config_obj.insert("project_instructions".to_string(), json!(project_instructions));
    fs::write(d.join("config.json"), serde_json::to_string_pretty(&Value::Object(config_obj))? + "\n")?;
    let mut info = serde_json::Map::new();
    info.insert("id".to_string(), json!(sid));
    info.insert("cwd".to_string(), json!(cwd.to_string_lossy()));
    info.insert("project".to_string(), if project { json!(cwd.to_string_lossy().to_string()) } else { Value::Null });
    let created = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    info.insert("created".to_string(), json!(created));
    info.insert("interactive".to_string(), json!(interactive));
    if let Some(wt) = worktree {
        if project {
            info.insert("project".to_string(), json!(wt.get("project").and_then(Value::as_str).unwrap_or("")));
            let mut worktree_obj = serde_json::Map::new();
            for k in ["branch", "base"] {
                if let Some(v) = wt.get(k) {
                    worktree_obj.insert(k.to_string(), v.clone());
                }
            }
            info.insert("worktree".to_string(), json!(worktree_obj));
        }
    }
    fs::write(d.join("session.json"), serde_json::to_string_pretty(&Value::Object(info))? + "\n")?;
    Ok(d)
}

fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)?.flatten() {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_tree(&from, &to)?;
        } else {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// A new session in *d*'s folder holding its conversation, titled "… (branch)"; *d* is left as it is.
pub fn fork(d: &Path) -> Result<PathBuf> {
    let src = info(d);
    let cwd = src
        .get("cwd")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let interactive = src.get("interactive").and_then(Value::as_bool).unwrap_or(true);
    let project = project_path(&src).is_some();
    let new = create(Some(&cwd), interactive, None, project, None)?;
    for name in ["config.json", "prompt.md", "snapshots.json"] {
        let from = d.join(name);
        if from.exists() {
            fs::copy(&from, new.join(name))?;
        }
    }
    for name in ["images", "snapshots.git"] {
        let from = d.join(name);
        if from.is_dir() {
            copy_tree(&from, &new.join(name))?;
        }
    }
    fs::create_dir_all(new.join("log"))?;
    let journal = d.join("log").join("journal.jsonl");
    if journal.exists() {
        fs::copy(&journal, new.join("log").join("journal.jsonl"))?;
    }
    let messages = util::read_json(&d.join("messages.json"))?.unwrap_or_else(|| json!([]));
    util::write_json(&new.join("messages.json"), &messages)?;
    let mut meta = util::read_json(&d.join(".state").join("meta.json"))?.unwrap_or_else(|| json!({}));
    if let Some(obj) = meta.as_object_mut() {
        obj.insert("status".to_string(), json!("idle"));
        obj.insert("finish_summary".to_string(), Value::Null);
    }
    fs::create_dir_all(new.join(".state"))?;
    util::write_json(&new.join(".state").join("meta.json"), &meta)?;
    let items = util::read_json(&d.join("transcript.json"))?
        .and_then(|v| v.get("items").cloned())
        .unwrap_or_else(|| json!([]));
    let mut copy = crate::agent::Agent::new(&new);
    copy.log_to_stderr = false;
    copy.start();
    if let Some(arr) = items.as_array() {
        copy.items = arr.clone();
    }
    copy.save_transcript(true);
    copy.save_meta();
    let title = title(d);
    let branched = if title.ends_with("(branch)") {
        title
    } else {
        format!("{title} (branch)")
    };
    set_title(&new, &branched)?;
    Ok(new)
}

pub fn set_default_provider(name: &str, extra: Option<&Value>) -> Result<Vec<String>> {
    let _unlock = _settings_lock();
    let mut data = read_settings()?;
    let empty = Value::Object(Default::default());
    let extra_ref = extra.unwrap_or(&empty);
    let (updated, dropped) = crate::connections::switch_provider(&mut data, name, extra_ref)?;
    write_settings(&updated)?;
    Ok(dropped)
}

fn fmt_commas_num(n: i64) -> String {
    let negative = n < 0;
    let mut digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    while digits.len() > 3 {
        let cut = digits.len() - 3;
        out = format!(",{}{}", &digits[cut..], out);
        digits.truncate(cut);
    }
    format!("{}{}{}", if negative { "-" } else { "" }, digits, out)
}

/// The whole session as Markdown, from its journal (upstream `export_markdown`).
pub fn export_markdown(d: &Path) -> String {
    export_markdown_with(d, 60)
}

pub fn export_markdown_with(d: &Path, max_output_lines: usize) -> String {
    let s = info(d);
    let meta = s.get("meta").cloned().unwrap_or(json!({}));
    let cfg: Value = fs::read(d.join("config.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(json!({}));
    let title = s.get("title").and_then(Value::as_str).unwrap_or("");
    let title = if title.is_empty() {
        d.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    } else {
        title.to_string()
    };
    let dir_name = d.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut out: Vec<String> = vec![
        format!("# {title}"),
        String::new(),
        format!(
            "Freehand session `{}` · {} · {} {} · started {}",
            dir_name,
            s.get("cwd").and_then(Value::as_str).unwrap_or(""),
            cfg.get("provider").and_then(Value::as_str).unwrap_or("openai-responses"),
            cfg.get("model").and_then(Value::as_str).unwrap_or(""),
            s.get("created").map(|v| v.to_string().trim_matches('"').to_string()).unwrap_or_default()
        ),
        String::new(),
    ];
    let fence = "````";
    let mut open_console = false;
    let known = crate::export::known_calls(d);
    for ev in crate::export::journal(d) {
        let kind = ev.get("kind").and_then(Value::as_str).unwrap_or("");
        if open_console && matches!(kind, "user" | "assistant" | "tool_call" | "transcript_edit" | "interrupt") {
            out.push(fence.to_string());
            out.push(String::new());
            open_console = false;
        }
        match kind {
            "user" if !crate::export::py_truthy(&ev.get("context_only").cloned().unwrap_or(Value::Null)) => {
                let text = crate::export::user_text(ev.get("text").and_then(Value::as_str).unwrap_or(""));
                let heading = if crate::export::py_truthy(&ev.get("queued").cloned().unwrap_or(Value::Null)) {
                    "## You (queued while the model worked)"
                } else {
                    "## You"
                };
                out.push(heading.to_string());
                out.push(String::new());
                out.push(text);
                out.push(String::new());
            }
            "user" => {
                out.push("## You (shared)".to_string());
                out.push(String::new());
                out.push(fence.to_string());
                out.push("text".to_string());
                out.push(ev.get("text").and_then(Value::as_str).unwrap_or("").to_string());
                out.push(fence.to_string());
                out.push(String::new());
            }
            "assistant" if ev.get("text").and_then(Value::as_str).is_some_and(|t| !t.is_empty()) => {
                out.push("## Model".to_string());
                out.push(String::new());
                out.push(ev.get("text").and_then(Value::as_str).unwrap_or("").to_string());
                out.push(String::new());
            }
            "tool_call" => {
                let args = crate::export::tool_args(ev.get("args").and_then(Value::as_str).unwrap_or(""), &known);
                let tool = ev.get("tool").and_then(Value::as_str).unwrap_or("");
                match tool {
                    "bash" => {
                        out.push(format!("{fence}console"));
                        out.push(format!("$ {}", args.get("command").and_then(Value::as_str).unwrap_or("")));
                        open_console = true;
                    }
                    "apply_patch" => {
                        out.push(format!("{fence}diff"));
                        out.push(args.get("patch").and_then(Value::as_str).unwrap_or("").trim().to_string());
                        out.push(fence.to_string());
                        out.push(String::new());
                    }
                    "finish" => {
                        out.push(format!("**Finished:** {}", args.get("summary").and_then(Value::as_str).unwrap_or("")));
                        out.push(String::new());
                    }
                    _ => {
                        out.push(format!("`{tool}` {}", crate::export::py_json_dumps(&args)));
                        out.push(String::new());
                    }
                }
            }
            "tool_result" if ev.get("tool").and_then(Value::as_str) == Some("bash") => {
                if !open_console {
                    out.push(format!("{fence}console"));
                }
                let text = ev
                    .get("output")
                    .and_then(Value::as_str)
                    .and_then(|p| fs::read_to_string(p).ok())
                    .map(|t| t.split_once('\n').map(|(_, r)| r.to_string()).unwrap_or(t))
                    .unwrap_or_default();
                let mut body: Vec<String> = text.trim_end_matches('\n').lines().map(|s| s.to_string()).collect();
                if body.len() > max_output_lines {
                    let half = max_output_lines / 2;
                    let tail: Vec<String> = if half > 0 { body.split_off(body.len() - half) } else { Vec::new() };
                    body.truncate(half);
                    body.push(format!("… {} lines …", body.len() + tail.len()));
                    body.extend(tail);
                }
                let status = if crate::export::py_truthy(&ev.get("killed").cloned().unwrap_or(Value::Null)) {
                    "killed (timeout)".to_string()
                } else {
                    format!("exit {}", ev.get("exit_code").map(|v| v.to_string()).unwrap_or_default())
                };
                let dur = ev.get("duration_s").map(|v| v.to_string()).unwrap_or_default();
                out.extend(body);
                out.push(format!("[{status}, {dur}s]"));
                out.push(fence.to_string());
                out.push(String::new());
                open_console = false;
            }
            "transcript_edit" if ev.get("viewed").is_some_and(|v| !v.is_null()) => {
                let viewed: &[Value] = ev.get("viewed").and_then(Value::as_array).map(|a| a.as_slice()).unwrap_or(&[]);
                out.push(format!("> ◉ The model viewed {}", crate::ui::viewed_note(viewed)));
                out.push(String::new());
            }
            "transcript_edit" => {
                let who = if ev.get("when").and_then(Value::as_str) == Some("between turns") {
                    "You edited"
                } else {
                    "The model edited"
                };
                let mut merged = ev.clone();
                if let Some(o) = merged.as_object_mut() {
                    o.insert("before".to_string(), ev.get("items_before").cloned().unwrap_or(Value::Null));
                    o.insert("after".to_string(), ev.get("items_after").cloned().unwrap_or(Value::Null));
                }
                out.push(format!("> ↺ {who} the context: {}", crate::ui::edit_note(&merged)));
                out.push(String::new());
            }
            "interrupt" => {
                out.push("> ⏹ interrupted".to_string());
                out.push(String::new());
            }
            _ => {}
        }
    }
    if open_console {
        out.push(fence.to_string());
        out.push(String::new());
    }
    if let Some(m) = meta.as_object() {
        if !m.is_empty() {
            let input = m.get("input_tokens").and_then(Value::as_i64).unwrap_or(0);
            let cached_tokens = m.get("cached_tokens").and_then(Value::as_i64).unwrap_or(0);
            let cached = if input != 0 { 100.0 * cached_tokens as f64 / input as f64 } else { 0.0 };
            let cost_part = if m.get("cost_known").map(|v| crate::export::py_truthy(v)).unwrap_or(true) {
                format!("${:.2} at API prices", m.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0))
            } else {
                "cost unknown".to_string()
            };
            out.push("---".to_string());
            out.push(String::new());
            out.push(format!(
                "{} model calls · {} tool calls · input {} tokens ({:.0}% cached) · output {} · {}",
                m.get("model_calls").and_then(Value::as_i64).unwrap_or(0),
                m.get("tool_calls").and_then(Value::as_i64).unwrap_or(0),
                fmt_commas_num(input),
                cached,
                fmt_commas_num(m.get("output_tokens").and_then(Value::as_i64).unwrap_or(0)),
                cost_part
            ));
            out.push(String::new());
        }
    }
    out.join("\n")
}

/// Write JSON through a temporary file, so an interrupted write leaves the old file (upstream
/// `_atomic_write_json`; `util::write_json` is already tmp+rename).
pub fn atomic_write_json(path: &Path, data: &Value) -> Result<()> {
    util::write_json(path, data)?;
    Ok(())
}

/// Set a session-level setting in the person's settings — unless the active connection changed under
/// them, in which case their newer choice stays (upstream `save_session_setting`).
pub fn save_session_setting(config: &Value, key: &str, value: Value) -> Result<()> {
    let mut data = read_settings()?;
    let active = data.get("active_connection").cloned();
    if let Some(active) = &active {
        if active.as_str().is_some() && config.get("connection_id") != Some(active) {
            return Ok(());
        }
    }
    if config.get("gateway") != data.get("gateway") {
        return Ok(());
    }
    if config.get("gateway").is_none_or(Value::is_null) {
        if crate::connections::identity(config) != crate::connections::identity(&data) {
            return Ok(());
        }
    }
    data[key] = value;
    sync_connection(&mut data);
    write_settings(&data)
}

/// The selected folder, not the working directory; older sessions were always started in a project.
pub fn project_path(info: &Value) -> Option<String> {
    info.get("project")
        .or_else(|| info.get("cwd"))
        .and_then(Value::as_str)
        .map(|s| s.to_string())
}

const PROJECT_FILES: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];

/// AGENTS.md (or CLAUDE.md) from the repository root down to cwd, outermost first.
pub fn project_files(cwd: &Path) -> Vec<PathBuf> {
    let resolved = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let root = git_root(&resolved).unwrap_or_else(|| resolved.clone());
    let mut dirs: Vec<PathBuf> = vec![resolved.clone()];
    let mut cur = resolved.parent().map(|p| p.to_path_buf());
    while let Some(dir) = cur {
        let stop_root = dir == root;
        dirs.push(dir.clone());
        if stop_root {
            break;
        }
        cur = dir.parent().map(|p| p.to_path_buf());
    }
    // dirs above the root are only walked when the root is an ancestor; keep root..cwd inclusive.
    let mut found = Vec::new();
    for d in dirs.iter().rev() {
        for name in PROJECT_FILES {
            let candidate = d.join(name);
            if candidate.is_file() {
                found.push(candidate);
                break;
            }
        }
    }
    found
}

/// The person's own instructions for every session: AGENTS.md in $FREEHAND_HOME.
pub fn user_file() -> Option<PathBuf> {
    let f = config::home().join("AGENTS.md");
    if f.is_file() {
        Some(f)
    } else {
        None
    }
}

pub fn environment(cwd: &Path) -> String {
    let os_name = match std::env::consts::OS {
        "macos" => {
            let version = std::process::Command::new("sw_vers")
                .arg("-productVersion")
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_default();
            if version.is_empty() {
                "macOS".to_string()
            } else {
                format!("macOS {version}")
            }
        }
        other => other.to_string(),
    };
    let shell = std::env::var("SHELL")
        .ok()
        .and_then(|s| Path::new(&s).file_name().map(|n| n.to_string_lossy().into_owned()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "sh".into());
    let mut lines = vec![
        format!("cwd: {}", cwd.display()),
        format!("os: {os_name} ({})", std::env::consts::ARCH),
        format!("shell: {shell} (commands run in bash -lc)"),
        format!("date: {}", chrono::Local::now().format("%Y-%m-%d")),
    ];
    if let Some(root) = git_root(cwd) {
        lines.push(format!("git repository: {}", root.display()));
    }
    lines.join("\n")
}

/// Environment and instructions, sent once at the start of a session as part of the first message:
/// the person's own AGENTS.md, the project's, where the skills are, and which MCP servers there are.
/// *project* is False in a folder the person does not trust, whose AGENTS.md and skills are then left out.
pub fn context_block(cwd: &Path, project: bool, mcp_names: Option<&[String]>) -> String {
    let max_chars = 40_000usize;
    let mut parts: Vec<String> = vec![format!("<environment>\n{}\n</environment>", environment(cwd))];
    let mut files: Vec<(PathBuf, &str)> = vec![];
    if let Some(mine) = user_file() {
        files.push((mine, "user_instructions"));
    }
    if project {
        for f in project_files(cwd) {
            files.push((f, "project_instructions"));
        }
    }
    for (f, tag) in files {
        let mut text = fs::read_to_string(&f).unwrap_or_else(|_| String::from_utf8_lossy(&fs::read(&f).unwrap_or_default()).into_owned());
        if text.chars().count() > max_chars {
            let kept: String = text.chars().take(max_chars).collect();
            text = format!("{kept}\n…[truncated; full file: {}]", f.display());
        }
        parts.push(format!("<{tag} path=\"{}\">\n{}\n</{tag}>", f.display(), text.trim()));
    }
    let all_skills = skills(cwd, project);
    let listed: Vec<&Skill> = all_skills.iter().filter(|s| s.model_invocation).collect();
    if !listed.is_empty() {
        let rows: Vec<String> = listed
            .iter()
            .map(|s| format!("- {}: {} ({})", s.name, s.description, s.path))
            .collect();
        parts.push(format!(
            "<skills>\nInstructions the person keeps for particular kinds of task, one file each. Read a file when your task matches its description.\n{}\n</skills>",
            rows.join("\n")
        ));
    }
    let names: Vec<String> = match mcp_names {
        Some(names) => names.to_vec(),
        None => crate::mcp::servers(&load_settings()).into_iter().map(|(name, _)| name).collect(),
    };
    if !names.is_empty() {
        parts.push(crate::mcp::note(&names, &format!("{} mcp", own_command())));
    }
    format!("<context>\n{}\n</context>\n\n", parts.join("\n"))
}

/// Why a session with this config has nothing to sign its requests with, in words for the person. None
/// when it has, and for any service but the two public ones: a gateway or a local server may need no
/// key at all. (Copilot deviation: the Python SDK availability check has no Rust counterpart — the
/// bridge is a pure-logic port — so it reads as signed in exactly when its token is present.)
pub fn credentials_problem(cfg: &Value) -> Option<String> {
    let name = cfg.get("provider").and_then(Value::as_str).unwrap_or(provider::RESPONSES).to_string();
    let prov = provider::get(&name);
    if name == provider::COPILOT {
        let env = cfg.get("api_key_env").and_then(Value::as_str).unwrap_or(prov.api_key_env);
        return if saved_api_key(Some(env)).is_some() {
            None
        } else {
            Some("Not signed in with GitHub Copilot. Run `freehand login copilot`.".into())
        };
    }
    let mode = cfg.get("auth").and_then(Value::as_str).unwrap_or("auto");
    let env = cfg.get("api_key_env").and_then(Value::as_str).unwrap_or(prov.api_key_env);
    if mode == "google" {
        return crate::auth::google_problem();
    }
    if mode == "none" || name == provider::CHAT {
        return None;
    }
    let api_base = cfg.get("api_base").and_then(Value::as_str).unwrap_or(prov.api_base);
    if api_base.trim_end_matches('/') != prov.api_base.trim_end_matches('/') {
        return None;
    }
    if name == provider::RESPONSES && (mode == "auto" || mode == "chatgpt") && crate::auth::read_store().has_login() {
        return None;
    }
    if (mode == "auto" || mode == "api_key") && saved_api_key(Some(env)).is_some() {
        return None;
    }
    if name == provider::ANTHROPIC {
        return Some(format!(
            "No Anthropic API key. Save one with `freehand login anthropic`, or set {env}.\n(Claude subscriptions cannot be used; Claude models need an API key.)"
        ));
    }
    if mode == "chatgpt" {
        return Some("Not signed in with ChatGPT. Run `freehand login`.".into());
    }
    Some(format!(
        "Not signed in. One of these sets Freehand up:\n  freehand login             sign in with ChatGPT (uses your Plus or Pro plan)\n  freehand login openai      save an OpenAI API key (or set {env})\n  freehand login anthropic   save an Anthropic API key and use Claude models"
    ))
}

/// The key named *env*: from the environment, else the one saved under that name (upstream `providers.api_key`).
pub fn saved_api_key(env: Option<&str>) -> Option<String> {
    let env = env?;
    if let Ok(value) = std::env::var(env) {
        if !value.is_empty() {
            return Some(value);
        }
    }
    crate::auth::read_store().api_keys().get(env).cloned().filter(|s| !s.is_empty())
}

pub const TITLE_PROMPT: &str = "You name conversations. Given the start of one, reply with a title for it and nothing else: at most six words, in the language the person writes in, without quotes, Markdown or a full stop. Do not call a tool.";

/// Name a session after its first exchange, with one small call to its own model, and keep the name.
/// Nothing is done when the person named it already, or when the call fails.
pub fn auto_title(d: &Path) -> Option<String> {
    let session = util::read_json(&d.join("session.json")).ok().flatten()?;
    if session.get("title").and_then(Value::as_str).is_some_and(|t| !t.is_empty()) {
        return None;
    }
    let entries = crate::export::timeline(d);
    let asked = entries
        .iter()
        .find(|e| e.get("kind").and_then(Value::as_str) == Some("user") && !e.get("queued").is_some_and(crate::export::py_truthy))
        .and_then(|e| e.get("text").and_then(Value::as_str))
        .unwrap_or("")
        .trim()
        .to_string();
    let said = entries
        .iter()
        .find(|e| e.get("kind").and_then(Value::as_str) == Some("assistant"))
        .and_then(|e| e.get("text").and_then(Value::as_str))
        .unwrap_or("")
        .trim()
        .to_string();
    if asked.is_empty() {
        return None;
    }
    let mut cfg = util::read_json(&d.join("config.json")).ok().flatten()?;
    let td = std::env::temp_dir().join(format!("freehand-title-{}-{}", std::process::id(), util::now() as u64));
    let h = td.join("title");
    let title = (|| -> Option<String> {
        fs::create_dir_all(&h).ok()?;
        let asked_head: String = asked.chars().take(2000).collect();
        let mut text = format!("The person wrote:\n{asked_head}");
        if !said.is_empty() {
            let said_head: String = said.chars().take(1000).collect();
            text.push_str(&format!("\n\nThe reply began:\n{said_head}"));
        }
        if let Some(obj) = cfg.as_object_mut() {
            obj.insert("workdir".into(), json!(td.display().to_string()));
            obj.insert("reasoning_effort".into(), json!("low"));
            obj.insert("max_turns".into(), json!(1));
            obj.insert("status_line".into(), json!(false));
            obj.insert("progress_updates".into(), json!(false));
        }
        util::write_json(&h.join("config.json"), &cfg).ok()?;
        fs::write(h.join("prompt.md"), TITLE_PROMPT).ok()?;
        let mut agent = crate::agent::Agent::new(&h);
        agent.log_to_stderr = false;
        agent.start();
        agent.items = vec![provider::user(agent.provider, &text)];
        let response = agent.call_model().ok()?;
        let (_, calls, reply) = provider::digest(agent.provider, &response, false);
        if !calls.is_empty() {
            return None;
        }
        Some(reply)
    })();
    let _ = fs::remove_dir_all(&td);
    let title = clean_title(title.as_deref().unwrap_or(""));
    if title.is_empty() {
        return None;
    }
    let session = util::read_json(&d.join("session.json")).ok().flatten()?;
    if session.get("title").and_then(Value::as_str).is_some_and(|t| !t.is_empty()) {
        return None;
    }
    set_title(d, &title).ok()?;
    Some(title)
}

pub fn clean_title(reply: &str) -> String {
    let mut line = reply
        .trim()
        .lines()
        .find(|x| !x.trim().is_empty())
        .unwrap_or("")
        .to_string();
    for _ in 0..2 {
        line = line
            .trim()
            .trim_start_matches('#')
            .trim()
            .trim_matches(|c| matches!(c, '*' | '_' | '`' | '"' | '\'' | '“' | '”' | '‘' | '’' | '「' | '」' | '『' | '』'))
            .trim()
            .to_string();
        line = strip_title_label(&line);
    }
    line.trim_end_matches(|c| matches!(c, '.' | '。' | '!' | '！')).trim().chars().take(80).collect()
}

fn strip_title_label(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    let title: Vec<char> = "title".chars().collect();
    let is_title = chars.len() >= title.len() && chars[..title.len()].iter().zip(&title).all(|(a, b)| a.eq_ignore_ascii_case(b));
    let is_cn = chars.len() >= 2 && chars[0] == '标' && chars[1] == '题';
    if is_title {
        i = title.len();
    } else if is_cn {
        i = 2;
    } else {
        return line.to_string();
    }
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    if i < chars.len() && (chars[i] == ':' || chars[i] == '：') {
        i += 1;
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        chars[i..].iter().collect()
    } else {
        line.to_string()
    }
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
    fn clean_title_strips_wrapping_and_labels() {
        assert_eq!(clean_title("**Title: \"Fix the Parser\"**"), "Fix the Parser");
        assert_eq!(clean_title("标题：修复解析器"), "修复解析器");
        assert_eq!(clean_title("Hello world."), "Hello world");
        assert_eq!(clean_title("## Plan\nmore"), "Plan");
        assert_eq!(clean_title(""), "");
        assert_eq!(clean_title("  'quoted title'  "), "quoted title");
    }

    #[test]
    fn project_path_prefers_project_then_cwd() {
        assert_eq!(project_path(&json!({"project": "/p", "cwd": "/c"})), Some("/p".into()));
        assert_eq!(project_path(&json!({"cwd": "/c"})), Some("/c".into()));
        assert_eq!(project_path(&json!({})), None);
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

    #[test]
    fn fit_effort_picks_nearest() {
        let efforts = vec!["low".to_string(), "medium".to_string(), "high".to_string()];
        assert_eq!(fit_effort(Some("low"), &efforts), "low");
        assert_eq!(fit_effort(Some("medium"), &efforts), "medium");
        assert_eq!(fit_effort(Some("xhigh"), &efforts), "high");
        assert_eq!(fit_effort(Some("high"), &efforts), "high");
        assert_eq!(fit_effort(Some("none"), &efforts), "low");
    }

    #[test]
    fn fit_effort_no_none_option() {
        let efforts = vec!["low".to_string(), "medium".to_string()];
        assert_eq!(fit_effort(Some("none"), &efforts), "low");
    }

    #[test]
    fn model_efforts_defaults_when_unknown() {
        let config = json!({"api_base": "https://unknown.example.com/v1"});
        let efforts = model_efforts(&config, Some("unknown-model"));
        assert!(!efforts.is_empty());
        assert!(!efforts.contains(&"none".to_string()));
    }

    #[test]
    fn model_changes_uses_defaults() {
        let config = json!({
            "model": "gpt-6.1-sol",
            "reasoning_effort": "high"
        });
        let changes = model_changes(&config, "gpt-6.1-sol");
        // Without model_options, reasoning_effort is only inserted if fitted differs
        assert!(changes.get("reasoning_effort").is_none() || changes.get("reasoning_effort").and_then(Value::as_str) == Some("high"));
    }

    #[test]
    fn project_key_uses_cwd_without_git() {
        let key = project_key(std::path::Path::new("/tmp/some-folder"));
        assert_eq!(key, "/tmp/some-folder");
    }

    #[test]
    fn trust_returns_none_without_settings() {
        let result = trust(std::path::Path::new("/tmp/some-folder"));
        assert_eq!(result, None);
    }

    #[test]
    fn new_config_has_provider_and_model() {
        // Hermetic: point FREEHAND_HOME at an empty tempdir so load_settings() sees no user config.
        let home = tempfile::tempdir().unwrap();
        let prior = std::env::var_os("FREEHAND_HOME");
        std::env::set_var("FREEHAND_HOME", home.path());
        struct Guard(Option<std::ffi::OsString>);
        impl Drop for Guard {
            fn drop(&mut self) {
                match &self.0 {
                    Some(v) => std::env::set_var("FREEHAND_HOME", v),
                    None => std::env::remove_var("FREEHAND_HOME"),
                }
            }
        }
        let _guard = Guard(prior);
        let config = new_config(std::path::Path::new("/tmp/test-cwd"), false, None);
        assert_eq!(config.get("provider").and_then(Value::as_str), Some(provider::RESPONSES));
        assert_eq!(config.get("model").and_then(Value::as_str), Some(DEFAULT_MODEL));
        assert_eq!(config.get("reasoning_effort").and_then(Value::as_str), Some(DEFAULT_REASONING_EFFORT));
        assert_eq!(config.get("auth").and_then(Value::as_str), Some("auto"));
    }

    #[test]
    fn front_matter_basic_and_quoted() {
        let m = front_matter("---\nname: \"demo\"\ndescription: 'does things'\n---\nbody\n");
        assert_eq!(m.get("name").map(|s| s.as_str()), Some("demo"));
        assert_eq!(m.get("description").map(|s| s.as_str()), Some("does things"));
    }

    #[test]
    fn front_matter_none_without_opening_marker() {
        assert!(front_matter("name: demo\n").is_empty());
        assert!(front_matter("").is_empty());
    }

    #[test]
    fn front_matter_block_scalar_then_continuation() {
        let m = front_matter("---\ndescription: >\n  folded here\nname: x\n---\n");
        assert_eq!(m.get("description").map(|s| s.as_str()), Some("folded here"));
        assert_eq!(m.get("name").map(|s| s.as_str()), Some("x"));
    }

    #[test]
    fn front_matter_skips_comments_and_colonless() {
        let m = front_matter("---\n# note: ignored\nno colon here\nname: kept\n---\n");
        assert_eq!(m.len(), 1);
        assert_eq!(m.get("name").map(|s| s.as_str()), Some("kept"));
    }

    #[test]
    fn model_invocation_disabled_only_on_true_values() {
        assert!(!model_invocation(Some("true")));
        assert!(!model_invocation(Some(" YES ")));
        assert!(!model_invocation(Some("1")));
        assert!(model_invocation(Some("false")));
        assert!(model_invocation(None));
    }

    #[test]
    fn skills_reads_home_and_project_later_wins() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let write_skill = |root: &Path, dir: &str, desc: &str| {
            let d = root.join(dir);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("SKILL.md"), format!("---\nname: demo\ndescription: {desc}\n---\nbody\n")).unwrap();
        };
        write_skill(&home.path().join("skills"), "demo", "mine");
        write_skill(
            &cwd.path().join(".agents").join("skills"),
            "demo",
            "project\n   version",
        );
        let found = skills_with_home(cwd.path(), true, home.path());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].description, "project version");
        assert!(found[0].model_invocation);
        // without project, only the person's own
        let found = skills_with_home(cwd.path(), false, home.path());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].description, "mine");
    }

    #[test]
    fn place_problem_words() {
        assert_eq!(place_problem("region", ""), Some("Enter a region name like us-east-1.".into()));
        assert_eq!(place_problem("region", "us-east-1"), None);
        assert_eq!(
            place_problem("region", "nowhere"),
            Some("'nowhere' is not a region name like us-east-1.".into())
        );
        assert_eq!(place_problem("resource", "my-resource"), None);
        assert_eq!(
            place_problem("project", "x"),
            Some("'x' is not a Google Cloud project ID like my-project.".into())
        );
        assert_eq!(place_problem("project", "my-project-1"), None);
        assert_eq!(place_problem("no-such-place", "x"), None);
    }

    #[test]
    fn settings_for_service_fills_places_and_model() {
        let v = settings_for_service("azure", &[("resource".into(), "myres".into())], Some("my-deploy"));
        assert_eq!(v["api_base"], "https://myres.openai.azure.com/openai/v1");
        assert_eq!(v["api_key_env"], "AZURE_OPENAI_API_KEY");
        assert_eq!(v["model"], "my-deploy");
        let v = settings_for_service("openai", &[], None);
        assert_eq!(v, json!({}));
    }
}

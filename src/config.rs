use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum MidTurnSteering {
    Auto,
    On,
    Off,
}

impl Default for MidTurnSteering {
    fn default() -> Self {
        MidTurnSteering::Auto
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub model: String,
    pub api_base: String,
    pub provider: String,
    pub api_key_env: Option<String>,
    pub auth: String,
    pub stream: bool,
    pub prompt_cache_key: bool,
    pub reasoning_effort: String,
    pub reasoning_summary: Option<String>,
    pub service_tier: Option<String>,
    pub progress_updates: bool,
    pub max_output_tokens: Option<u64>,
    pub parallel_tool_calls: bool,
    pub keep_reasoning_items: bool,
    pub workdir: String,
    pub bash_timeout_s: u64,
    pub tool_output_max_chars: usize,
    pub image_max_bytes: usize,
    pub status_line: bool,
    pub max_turns: Option<u64>,
    pub max_cost_usd: Option<f64>,
    pub pricing_per_token: Option<Pricing>,
    pub context_window: Option<u64>,
    pub shell_environment_policy: Option<Value>,
    pub send_reasoning: String,
    pub request_extra: Option<Value>,
    pub accounts: Option<BTreeMap<String, String>>,
    pub retry_budget_s: Option<f64>,
    pub request_max_retries: u32,
    pub stream_max_retries: u32,
    pub unbounded_connection_retries: bool,
    pub stream_idle_timeout_ms: u64,
    pub mid_turn_steering: MidTurnSteering,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            model: "gpt-6-astra".into(),
            api_base: "https://api.openai.com/v1".into(),
            provider: "openai-responses".into(),
            api_key_env: Some("OPENAI_API_KEY".into()),
            auth: "auto".into(),
            stream: true,
            prompt_cache_key: true,
            reasoning_effort: "high".into(),
            reasoning_summary: None,
            service_tier: None,
            progress_updates: false,
            max_output_tokens: None,
            parallel_tool_calls: true,
            keep_reasoning_items: true,
            workdir: "/app".into(),
            bash_timeout_s: 120,
            tool_output_max_chars: 40_000,
            image_max_bytes: 4_000_000,
            status_line: true,
            max_turns: Some(1000),
            max_cost_usd: None,
            pricing_per_token: None,
            context_window: None,
            shell_environment_policy: None,
            send_reasoning: "auto".into(),
            request_extra: None,
            accounts: None,
            retry_budget_s: None,
            request_max_retries: 4,
            stream_max_retries: 5,
            unbounded_connection_retries: true,
            stream_idle_timeout_ms: 300_000,
            mid_turn_steering: MidTurnSteering::Auto,
            extra: Map::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Pricing {
    pub input: f64,
    pub cached_input: f64,
    pub cache_write: Option<f64>,
    pub output: f64,
    pub long: Option<Box<Pricing>>,
    pub long_above: Option<u64>,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        match fs::read(path) {
            Ok(raw) => {
                let value: Value = serde_json::from_slice(&raw)
                    .with_context(|| format!("config.json is not valid JSON: {}", path.display()))?;
                if !value.is_object() {
                    anyhow::bail!("config.json must contain a JSON object");
                }
                Ok(serde_json::from_value(value)?)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let cfg = Self::default();
                let raw = serde_json::to_vec_pretty(&cfg)?;
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(path, raw)?;
                Ok(cfg)
            }
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn merged_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }

    pub fn get(&self, key: &str) -> Option<Value> {
        self.merged_value().get(key).cloned().filter(|v| !v.is_null()).or_else(|| self.extra.get(key).cloned())
    }

    pub fn set(&mut self, key: &str, value: Value) {
        let mut merged = self.merged_value();
        merged[key] = value;
        if let Ok(updated) = serde_json::from_value::<Config>(merged) {
            *self = updated;
        }
    }
}

pub fn home() -> PathBuf {
    std::env::var_os("FREEHAND_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs_home().join(".freehand"))
}

fn dirs_home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn config_value(key: &str, cfg: &Config) -> Value {
    cfg.merged_value().get(key).cloned().unwrap_or(Value::Null)
}

pub fn map_with(entries: impl IntoIterator<Item = (String, Value)>) -> Map<String, Value> {
    entries.into_iter().collect()
}

use crate::config::Pricing;
use crate::util;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::OnceLock;

pub const LONG_CONTEXT_ABOVE: u64 = 272_000;

static PRICING_JSON: &str = r#"{
  "gpt-6.2-astra": {"input": 0.000008, "cached_input": 0.0000004, "cache_write": 0.00001, "output": 0.00004, "long": {"input": 0.000016, "cached_input": 0.0000008, "cache_write": 0.00002, "output": 0.00006}},
  "gpt-6.2-sol": {"input": 0.000002, "cached_input": 0.0000001, "cache_write": 0.0000025, "output": 0.00001, "long": {"input": 0.000004, "cached_input": 0.0000002, "cache_write": 0.000005, "output": 0.000015}},
  "gpt-6.1-sol": {"input": 0.000002, "cached_input": 0.0000001, "cache_write": 0.0000025, "output": 0.00001, "long": {"input": 0.000004, "cached_input": 0.0000002, "cache_write": 0.000005, "output": 0.000015}},
  "gpt-6.1-terra": {"input": 0.000001, "cached_input": 0.00000005, "cache_write": 0.0000025, "output": 0.0000075, "long": {"input": 0.000002, "cached_input": 0.0000001, "cache_write": 0.000005, "output": 0.000007}},
  "gpt-6-astra": {"input": 0.00001, "cached_input": 0.000001, "cache_write": 0.0000125, "output": 0.00005, "long": {"input": 0.00002, "cached_input": 0.000002, "cache_write": 0.000025, "output": 0.000075}},
  "gpt-6-sol": {"input": 0.000002, "cached_input": 0.0000002, "cache_write": 0.0000025, "output": 0.00001, "long": {"input": 0.000004, "cached_input": 0.0000004, "cache_write": 0.000005, "output": 0.000015}},
  "gpt-6-luna": {"input": 0.0000001, "cached_input": 0.00000001, "cache_write": 0.000000125, "output": 0.0000005, "long": {"input": 0.0000002, "cached_input": 0.00000002, "cache_write": 0.00000025, "output": 0.00000075}},
  "claude-fable-5-2": {"input": 0.000008, "cached_input": 0.0000002, "cache_write": 0.00001, "output": 0.00004},
  "claude-fable-5-1": {"input": 0.00001, "cached_input": 0.00000025, "cache_write": 0.0000125, "output": 0.00005},
  "claude-fable-5": {"input": 0.00001, "cached_input": 0.000001, "cache_write": 0.0000125, "output": 0.00005},
  "claude-opus-5-5": {"input": 0.000004, "cached_input": 0.0000002, "cache_write": 0.000005, "output": 0.00002},
  "claude-opus-5": {"input": 0.000005, "cached_input": 0.0000005, "cache_write": 0.00000625, "output": 0.000025},
  "claude-sonnet-5-5": {"input": 0.000002, "cached_input": 0.0000002, "cache_write": 0.0000025, "output": 0.00001},
  "claude-haiku-5-5": {"input": 0.0000001, "cached_input": 0.00000001, "cache_write": 0.000000125, "output": 0.0000005, "long": {"input": 0.0000005, "cached_input": 0.0000000625, "cache_write": 0.000000625, "output": 0.0000025}, "long_above": 100000}
}"#;

fn table() -> &'static HashMap<String, Pricing> {
    static TABLE: OnceLock<HashMap<String, Pricing>> = OnceLock::new();
    TABLE.get_or_init(|| serde_json::from_str(PRICING_JSON).unwrap_or_default())
}

pub fn base_model(model: &str) -> String {
    let name = model.split('@').next().unwrap_or(model);
    let slug = name.rsplit('/').next().unwrap_or(name).split(':').next().unwrap_or(name);
    let low = slug.to_lowercase();
    if table().contains_key(&low) {
        return low;
    }
    for family in ["claude-", "gemini-", "deepseek-", "kimi-", "qwen", "glm-", "minimax-", "grok-"] {
        if let Some(i) = low.find(family) {
            return low[i..].to_string();
        }
    }
    table()
        .keys()
        .filter(|k| low.ends_with(&format!("-{k}")))
        .max_by_key(|k| k.len())
        .cloned()
        .unwrap_or_else(|| slug.to_string())
}

pub fn pricing_for(model: &str) -> Option<Pricing> {
    if let Some(p) = table().get(&base_model(model)) {
        return Some(p.clone());
    }
    let path = crate::config::home().join("models.json");
    let data: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    data.get("models")?.get(&base_model(model))?.get("pricing")?.clone().pipe(serde_json::from_value).ok()
}

trait Pipe: Sized {
    fn pipe<T>(self, f: impl FnOnce(Self) -> T) -> T {
        f(self)
    }
}
impl<T> Pipe for T {}

#[derive(Debug, Default, Clone)]
pub struct Usage {
    pub input: u64,
    pub cached: u64,
    pub cache_write: u64,
    pub output: u64,
    pub reasoning: u64,
}

impl Usage {
    pub fn from_response(response: &Value) -> Self {
        let u = response.get("usage").cloned().unwrap_or(Value::Null);
        let details = u.get("input_tokens_details").cloned().unwrap_or(Value::Null);
        let out_details = u.get("output_tokens_details").cloned().unwrap_or(Value::Null);
        Self {
            input: u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
            cached: details.get("cached_tokens").and_then(Value::as_u64).unwrap_or(0),
            cache_write: details.get("cache_write_tokens").and_then(Value::as_u64).unwrap_or(0),
            output: u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
            reasoning: out_details.get("reasoning_tokens").and_then(Value::as_u64).unwrap_or(0),
        }
    }
}

pub fn cost(pricing: &Pricing, usage: &Usage) -> (f64, bool) {
    let rate = match &pricing.long {
        Some(long) if usage.input > pricing.long_above.unwrap_or(LONG_CONTEXT_ABOVE) => long.as_ref(),
        _ => pricing,
    };
    let plain = usage.input.saturating_sub(usage.cached).saturating_sub(usage.cache_write);
    let total = plain as f64 * rate.input
        + usage.cached as f64 * rate.cached_input
        + usage.cache_write as f64 * rate.cache_write.unwrap_or(rate.input)
        + usage.output as f64 * rate.output;
    (total, true)
}

pub fn estimate_cost(model: &str, configured: Option<&Pricing>, usage: &Usage) -> (f64, bool) {
    let owned;
    let pricing = if let Some(p) = configured {
        p
    } else {
        owned = pricing_for(model);
        match owned.as_ref() {
            Some(p) => p,
            None => return (0.0, false),
        }
    };
    cost(pricing, usage)
}

pub fn last_context_tokens(_resp: &Value) -> Option<u64> {
    None
}

pub fn now_minutes(started: f64) -> f64 {
    (util::now() - started) / 60.0
}

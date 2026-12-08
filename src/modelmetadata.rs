/// Small, offline model capabilities shared by catalog sync and the connection editor.
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const LIMITS: [&str; 2] = ["context_window", "max_output_tokens"];
/// Freehand's reasoning effort levels, in order; "none" turns thinking off where a model allows that.
pub const LEVELS: [&str; 6] = ["none", "low", "medium", "high", "xhigh", "max"];
/// What a model without published levels is offered.
pub const DEFAULT_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// A service decides which levels a model takes, so they are kept per service: by the host of its API address, or by
/// the catalog's provider name where the catalog gives no address. Several names may serve one host, tried in order.
pub const HOST_PROVIDERS: [(&str, &str); 13] = [
    ("api.openai.com", "openai"),
    ("chatgpt.com", "openai"),
    ("api.anthropic.com", "anthropic"),
    ("generativelanguage.googleapis.com", "google"),
    ("api.x.ai", "xai"),
    ("api.groq.com", "groq"),
    ("api.mistral.ai", "mistral"),
    ("amazonaws.com", "amazon-bedrock"),
    ("openai.azure.com", "azure"),
    ("services.ai.azure.com", "azure-cognitive-services"),
    ("services.ai.azure.com", "azure"),
    ("aiplatform.googleapis.com", "google-vertex"),
    ("aiplatform.googleapis.com", "google-vertex-anthropic"),
];

/// Only public, well-formed capability fields may reach the connection editor.
pub fn clean(value: &Value) -> Value {
    if !value.is_object() {
        return json!({});
    }
    let mut result = serde_json::Map::new();
    for key in LIMITS {
        if let Some(v) = value.get(key) {
            if v.is_number() {
                if let Some(n) = v.as_u64() {
                    if n > 0 && n <= 100_000_000 {
                        result.insert(key.to_string(), json!(n));
                    }
                }
            }
        }
    }
    if let Some(modalities) = value.get("input_modalities") {
        if modalities.is_array() {
            let mods: Vec<String> = modalities
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|m| m.as_str().map(String::from))
                .filter(|m| !m.is_empty())
                .collect();
            if !mods.is_empty() {
                let mut sorted = mods.clone();
                sorted.sort();
                sorted.dedup();
                result.insert("input_modalities".to_string(), json!(sorted));
            }
        }
    }
    if let Some(reasoning) = value.get("reasoning") {
        if reasoning.is_boolean() {
            result.insert("reasoning".to_string(), reasoning.clone());
        }
    }
    Value::Object(result)
}

pub fn capabilities(info: &Value) -> Value {
    let limits = info.get("limit").and_then(Value::as_object).cloned().unwrap_or_default();
    let modalities = info.get("modalities").and_then(Value::as_object).cloned().unwrap_or_default();
    clean(&json!({
        "context_window": limits.get("context"),
        "max_output_tokens": limits.get("output"),
        "input_modalities": modalities.get("input"),
        "reasoning": info.get("reasoning")
    }))
}

pub fn build(catalog: &Value) -> Value {
// Keep exact IDs; add bare aliases only when they cannot shadow an exact ID.
// Different hosts publish different limits for the same ID. Use the smallest reported limit rather than let
// catalog iteration order pick a host's larger allowance. These remain editable suggestions, not service facts.
    let mut groups: HashMap<String, Vec<Value>> = HashMap::new();
    if let Some(providers) = catalog.as_object() {
        for (_provider_name, provider) in providers {
            let models = provider.get("models").and_then(Value::as_object);
            if let Some(models) = models {
                for (name, info) in models {
                    if name.is_empty() || !info.is_object() {
                        continue;
                    }
                    let entry = capabilities(info);
                    if !entry.is_object() || entry.as_object().unwrap().is_empty() {
                        continue;
                    }
                    groups.entry(name.clone()).or_default().push(entry);
                }
            }
        }
    }
    let mut aliases: HashMap<String, Vec<Value>> = HashMap::new();
    for (name, entries) in &groups {
        let bare = name.rsplit('/').next().unwrap_or(name);
        if !bare.is_empty() && !groups.contains_key(bare) {
            aliases.entry(bare.to_string()).or_default().extend(entries.clone());
        }
    }
    let mut all: HashMap<String, Vec<Value>> = groups;
    for (k, v) in aliases {
        all.entry(k).or_default().extend(v);
    }
    let mut names: Vec<String> = all.keys().cloned().collect();
    names.sort();
    let mut result = serde_json::Map::new();
    for name in names {
        let entries = all.get(&name).unwrap();
        let mut merged = serde_json::Map::new();
        for key in LIMITS {
            let mut values: Vec<u64> = Vec::new();
            for e in entries {
                if let Some(v) = e.get(key).and_then(Value::as_u64) {
                    values.push(v);
                }
            }
            if let Some(&m) = values.iter().min() {
                merged.insert(key.to_string(), json!(m));
            }
        }
        let mut inputs: Vec<Vec<String>> = Vec::new();
        for e in entries {
            if let Some(mods) = e.get("input_modalities").and_then(Value::as_array) {
                let ms: Vec<String> = mods.iter().filter_map(|m| m.as_str().map(String::from)).collect();
                if !ms.is_empty() {
                    inputs.push(ms);
                }
            }
        }
        if !inputs.is_empty() {
            let mut intersection: Vec<String> = inputs[0].clone();
            for input in &inputs[1..] {
                intersection.retain(|x| input.contains(x));
            }
            intersection.sort();
            intersection.dedup();
            if !intersection.is_empty() {
                merged.insert("input_modalities".to_string(), json!(intersection));
            }
        }
        let mut reasoning: Vec<bool> = Vec::new();
        for e in entries {
            if let Some(r) = e.get("reasoning").and_then(Value::as_bool) {
                reasoning.push(r);
            }
        }
        if !reasoning.is_empty() {
            merged.insert("reasoning".to_string(), json!(reasoning.iter().all(|&r| r)));
        }
        result.insert(name, clean(&Value::Object(merged)));
    }
    Value::Object(result)
}

/// A model's levels as one string ("low high max"); "" when its reasoning cannot be set, None when unknown.
pub fn effort_levels(options: &Value) -> Option<String> {
    if !options.is_array() {
        return None;
    }
    let opts = options.as_array().unwrap();
    if opts.is_empty() {
        return Some(String::new());
    }
    let mut levels: Vec<String> = Vec::new();
    let mut known = false;
    let mut toggle = false;
    for option in opts {
        if option.is_object() {
            let opt_type = option.get("type").and_then(Value::as_str).unwrap_or("");
            if opt_type == "effort" {
                known = true;
                if let Some(values) = option.get("values").and_then(Value::as_array) {
                    for v in values {
                        if let Some(s) = v.as_str() {
                            if LEVELS.contains(&s) && !levels.contains(&s.to_string()) {
                                levels.push(s.to_string());
                            }
                        }
                    }
                }
            } else if opt_type == "toggle" {
                known = true;
                toggle = true;
            }
        }
    }
    if !known {
        // a token budget only: Freehand has no setting for it
        return None;
    }
    if toggle {
        if !levels.contains(&"none".to_string()) {
            levels.push("none".to_string());
        }
        if levels == vec!["none".to_string()] {
            levels.push("high".to_string());
        }
    }
    let mut out: Vec<String> = Vec::new();
    for level in LEVELS {
        if levels.iter().any(|l| l == level) {
            out.push(level.to_string());
        }
    }
    if out.is_empty() {
        Some(String::new())
    } else {
        Some(out.join(" "))
    }
}

pub fn clean_efforts(value: &Value) -> HashMap<String, HashMap<String, String>> {
    let mut result: HashMap<String, HashMap<String, String>> = HashMap::new();
    if let Some(services) = value.as_object() {
        for (service, models) in services {
            if !models.is_object() {
                continue;
            }
            let mut m: HashMap<String, String> = HashMap::new();
            for (name, levels) in models.as_object().unwrap() {
                let levels_str = levels.as_str().unwrap_or("");
                let parts: Vec<&str> = levels_str.split_whitespace().collect();
                let valid = parts.iter().all(|p| LEVELS.contains(p));
                if valid && !levels_str.is_empty() {
                    m.insert(name.clone(), levels_str.to_string());
                }
            }
            if !m.is_empty() {
                result.insert(service.clone(), m);
            }
        }
    }
    result
}

/// Extract the hostname from a URL like "https://api.openai.com/v1".
fn hostname_from(url_str: &str) -> Option<String> {
    let rest = url_str
        .strip_prefix("http://")
        .or_else(|| url_str.strip_prefix("https://"))
        .unwrap_or(url_str);
    let host_end = rest.find('/').unwrap_or(rest.len());
    let host_part = &rest[..host_end];
    // Strip userinfo and port.
    let host_part = host_part.rsplit('@').next().unwrap_or(host_part);
    let host_part = host_part.split(':').next().unwrap_or(host_part);
    if host_part.is_empty() {
        None
    } else {
        Some(host_part.to_string())
    }
}

pub fn build_efforts(catalog: &Value) -> HashMap<String, HashMap<String, String>> {
    // {service: {model: levels}}, the service being an API host or, without an address, the provider's name.
// Different hosts publish different limits for the same ID. Use the smallest reported limit rather than let
// catalog iteration order pick a host's larger allowance. These remain editable suggestions, not service facts.
    let mut result: HashMap<String, HashMap<String, String>> = HashMap::new();
    if let Some(providers) = catalog.as_object() {
        for (name, provider) in providers {
            if !provider.is_object() {
                continue;
            }
            let models = provider.get("models").and_then(Value::as_object);
            if let Some(models) = models {
                let api = provider.get("api").and_then(Value::as_str);
                let host = api.and_then(hostname_from);
                let service = host.unwrap_or_else(|| name.clone());
                let entry = result.entry(service).or_default();
                for (model, info) in models {
                    if !model.is_empty() && info.is_object() {
                        let levels = effort_levels(info.get("reasoning_options").unwrap_or(&Value::Null));
                        if let Some(levels) = levels {
                            let bare = model.rsplit('/').next().unwrap_or(model);
                            let plain = model.split('@').next().unwrap_or(model);
                            let default_name = format!("{plain}@default");
                            let names: Vec<String> = vec![model.to_string(),
                                                          plain.to_string(),
                                                          bare.to_string(),
                                                          default_name];
                            let mut seen = std::collections::HashSet::new();
                            let unique_names: Vec<&str> = names.iter()
                                .filter(|n| seen.insert(n.as_str()))
                                .map(|n| n.as_str())
                                .collect();
                            if let Some(existing) = entry.get(model) {
                                let existing_levels: Vec<String> = existing.split_whitespace().map(String::from).collect();
                                let merged: Vec<String> = existing_levels
                                    .iter()
                                    .filter(|v| levels.split_whitespace().any(|l| l == v.as_str()))
                                    .cloned()
                                    .collect();
                                entry.insert(model.clone(), merged.join(" "));
                                let levels_for_alias = levels.clone();
                                for n in unique_names.iter().skip(1) {
                                    let k = n.to_string();
                                    if !entry.contains_key(&k) {
                                        entry.insert(k, levels_for_alias.clone());
                                    }
                                }
                            } else {
                                entry.insert(model.clone(), levels.clone());
                                for n in unique_names.iter().skip(1) {
                                    let k = n.to_string();
                                    if !entry.contains_key(&k) {
                                        entry.insert(k, levels.clone());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    result.retain(|_, models| !models.is_empty());
    result
}

/// The levels the service at *api_base* publishes for *model*: [] when they cannot be set, None when unknown.
pub fn efforts(tables: &[HashMap<String, HashMap<String, String>>], api_base: &str, model: &str) -> Option<Vec<String>> {
    let host = hostname_from(api_base);
    let host_lower = host.map(|h| h.to_lowercase()).unwrap_or_default();
    if host_lower.is_empty() || model.is_empty() {
        return None;
    }
    let mut services: Vec<String> = Vec::new();
    for (suffix, prov) in HOST_PROVIDERS {
        if host_lower == suffix || host_lower.ends_with(&format!(".{suffix}")) {
            services.push(prov.to_string());
        }
    }
    services.push(host_lower.clone());
    let plain = model.split('@').next().unwrap_or(model);
    let bare = plain.rsplit('/').next().unwrap_or(plain);
    let mut names: Vec<String> = Vec::new();
    for n in [model, plain, bare, &format!("{plain}@default")] {
        if !names.contains(&n.to_string()) {
            names.push(n.to_string());
        }
    }
    for table in tables {
        for service in &services {
            if let Some(found) = table.get(service) {
                for name in &names {
                    if let Some(levels) = found.get(name) {
                        return Some(levels.split_whitespace().map(String::from).collect());
                    }
                }
            }
        }
    }
    None
}

static BUNDLED_EFFORTS: std::sync::OnceLock<HashMap<String, HashMap<String, String>>> = std::sync::OnceLock::new();
static BUNDLED: std::sync::OnceLock<HashMap<String, Value>> = std::sync::OnceLock::new();

fn bundled_metadata_path() -> Option<PathBuf> {
    // Look for model-metadata.json alongside this module's source, then alongside the crate root.
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let candidates = [
        here.join("src").join("model-metadata.json"),
        here.join("model-metadata.json"),
    ];
    for c in &candidates {
        if c.is_file() {
            return Some(c.clone());
        }
    }
    None
}

pub fn bundled_efforts() -> HashMap<String, HashMap<String, String>> {
    BUNDLED_EFFORTS.get_or_init(|| {
        let path = match bundled_metadata_path() {
            Some(p) => p,
            None => return HashMap::new(),
        };
        let data = match std::fs::read_to_string(&path) {
            Ok(d) => d,
            Err(_) => return HashMap::new(),
        };
        let parsed: Result<Value, _> = serde_json::from_str(&data);
        if let Ok(parsed) = parsed {
            let efforts = parsed.get("efforts").and_then(Value::as_object);
            if let Some(efforts) = efforts {
                return clean_efforts(&Value::Object(efforts.clone()));
            }
        }
        HashMap::new()
    }).clone()
}

pub fn bundled() -> HashMap<String, Value> {
    BUNDLED.get_or_init(|| {
        let path = match bundled_metadata_path() {
            Some(p) => p,
            None => return HashMap::new(),
        };
        let data = match std::fs::read_to_string(&path) {
            Ok(d) => d,
            Err(_) => return HashMap::new(),
        };
        let parsed: Result<Value, _> = serde_json::from_str(&data);
        if let Ok(parsed) = parsed {
            let models = parsed.get("models").and_then(Value::as_object);
            if let Some(models) = models {
                let mut out = HashMap::new();
                for (name, info) in models {
                    if info.is_object() {
                        out.insert(name.clone(), clean(info));
                    }
                }
                return out;
            }
        }
        HashMap::new()
    }).clone()
}

pub fn lookup(model: &str) -> Value {
    let v = bundled().get(model).cloned().unwrap_or(Value::Null);
    clean(&v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_extracts_public_fields() {
        let input = json!({
            "context_window": 128000,
            "max_output_tokens": 4096,
            "input_modalities": ["text", "image"],
            "reasoning": true,
            "secret": "should_not_appear"
        });
        let out = clean(&input);
        assert_eq!(out.get("context_window").and_then(Value::as_u64), Some(128000));
        assert_eq!(out.get("max_output_tokens").and_then(Value::as_u64), Some(4096));
        assert_eq!(out.get("input_modalities").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0), 2);
        assert_eq!(out.get("reasoning").and_then(Value::as_bool), Some(true));
        assert!(out.get("secret").is_none());
    }

    #[test]
    fn clean_ignores_invalid_values() {
        let input = json!({
            "context_window": -5,
            "max_output_tokens": 0,
            "input_modalities": ["text"],
            "reasoning": "not_a_bool"
        });
        let out = clean(&input);
        assert!(out.get("context_window").is_none());
        assert!(out.get("max_output_tokens").is_none());
        assert!(out.get("reasoning").is_none());
        assert_eq!(out.get("input_modalities").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0), 1);
    }

    #[test]
    fn effort_levels_parse_options() {
        let options = json!([
            { "type": "effort", "values": ["low", "high", "max"] },
            { "type": "toggle" }
        ]);
        assert_eq!(effort_levels(&options), Some("none low high max".to_string()));

        let toggle_only = json!([{ "type": "toggle" }]);
        assert_eq!(effort_levels(&toggle_only), Some("none high".to_string()));

        let effort_only = json!([{ "type": "effort", "values": ["low", "medium"] }]);
        assert_eq!(effort_levels(&effort_only), Some("low medium".to_string()));

        let unknown = json!([{ "type": "token_budget", "values": ["low"] }]);
        assert_eq!(effort_levels(&unknown), None);

        let empty = json!([]);
        assert_eq!(effort_levels(&empty), Some(String::new()));
    }

    #[test]
    fn build_merges_catalog_takes_min() {
        let catalog = json!({
            "prov-a": {
                "models": {
                    "model-x": { "limit": { "context": 1000, "output": 500 }, "reasoning": true },
                    "model-y": { "limit": { "context": 2000 } }
                }
            },
            "prov-b": {
                "models": {
                    "model-x": { "limit": { "context": 500, "output": 800 } }
                }
            }
        });
        let out = build(&catalog);
        let mx = out.get("model-x").unwrap();
        assert_eq!(mx.get("context_window").and_then(Value::as_u64), Some(500));
        assert_eq!(mx.get("max_output_tokens").and_then(Value::as_u64), Some(500));
        assert_eq!(mx.get("reasoning").and_then(Value::as_bool), Some(true));
        let my = out.get("model-y").unwrap();
        assert_eq!(my.get("context_window").and_then(Value::as_u64), Some(2000));
        assert!(my.get("max_output_tokens").is_none());
    }

    #[test]
    fn clean_efforts_validates() {
        let input = json!({
            "svc-a": {
                "model-1": "low medium high",
                "model-2": "invalid level",
                "model-3": "none high"
            },
            "svc-b": { "model-4": "low" }
        });
        let out = clean_efforts(&input);
        assert_eq!(out.get("svc-a").unwrap().get("model-1"), Some(&"low medium high".to_string()));
        assert!(out.get("svc-a").unwrap().get("model-2").is_none());
        assert_eq!(out.get("svc-a").unwrap().get("model-3"), Some(&"none high".to_string()));
        assert_eq!(out.get("svc-b").unwrap().get("model-4"), Some(&"low".to_string()));
    }

    #[test]
    fn efforts_lookup() {
        let table: HashMap<String, HashMap<String, String>> = HashMap::from([
            ("api.openai.com".to_string(), HashMap::from([
                ("gpt-5".to_string(), "low medium high".to_string()),
            ])),
            ("openai".to_string(), HashMap::from([
                ("gpt-5".to_string(), "none low".to_string()),
            ])),
        ]);
        let tables = vec![table];

        // Provider name checked before host
        assert_eq!(efforts(&tables, "https://api.openai.com/v1", "gpt-5"), Some(vec!["none".to_string(), "low".to_string()]));

        // Host match when no provider entry
        let table2: HashMap<String, HashMap<String, String>> = HashMap::from([
            ("api.openai.com".to_string(), HashMap::from([
                ("gpt-5".to_string(), "low medium high".to_string()),
            ])),
        ]);
        let tables2 = vec![table2];
        assert_eq!(efforts(&tables2, "https://api.openai.com/v1", "gpt-5"), Some(vec!["low".to_string(), "medium".to_string(), "high".to_string()]));

        // Unknown host
        assert_eq!(efforts(&tables, "https://other.example.com/v1", "gpt-5"), None);

        // Empty model
        assert_eq!(efforts(&tables, "https://api.openai.com/v1", ""), None);
    }
}

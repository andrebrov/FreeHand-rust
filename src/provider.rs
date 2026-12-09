use crate::config::Config;
use crate::tools;
use crate::util;
use anyhow::Result;
use reqwest::blocking::{Client, Response};
use reqwest::header::{HeaderMap, HeaderValue, CONTENT_TYPE};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;

pub const RESPONSES: &str = "openai-responses";
pub const ANTHROPIC: &str = "anthropic";
pub const CHAT: &str = "openai-chat";
pub const COPILOT: &str = "github-copilot";

/// Provider metadata for connections: name, default API base, default API key env var.
pub struct ProviderInfo {
    pub name: &'static str,
    pub api_base: &'static str,
    pub api_key_env: &'static str,
}

pub fn get(name: &str) -> ProviderInfo {
    match name {
        ANTHROPIC => ProviderInfo { name: ANTHROPIC, api_base: "https://api.anthropic.com", api_key_env: "ANTHROPIC_API_KEY" },
        CHAT => ProviderInfo { name: CHAT, api_base: "https://api.openai.com/v1", api_key_env: "OPENAI_API_KEY" },
        COPILOT => ProviderInfo { name: COPILOT, api_base: "https://api.githubcopilot.com", api_key_env: "COPILOT_GITHUB_TOKEN" },
        _ => ProviderInfo { name: RESPONSES, api_base: "https://api.openai.com/v1", api_key_env: "OPENAI_API_KEY" },
    }
}

#[derive(Debug, Clone)]
pub struct Call {
    pub call_id: Option<String>,
    pub name: Option<String>,
    pub arguments: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("HTTP {status}: {body}")]
    Http { status: u16, body: String, retry_after: Option<f64> },
    #[error("stream failed ({code}): {body}")]
    Stream { code: String, body: String },
    #[error("stream interrupted: {0}")]
    Interrupted(String),
    #[error("the {0} provider is not implemented in this build")]
    Unsupported(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    Responses,
    Anthropic,
    Chat,
}

impl ProviderKind {
    pub fn from_config(cfg: &Config) -> Self {
        let p = cfg.provider.as_str();
        if p == ANTHROPIC || p == "claude" || p == "bedrock" {
            Self::Anthropic
        } else if p == CHAT || p == COPILOT || p == "openai-chat" || p == "github-copilot" {
            Self::Chat
        } else {
            Self::Responses
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Responses => RESPONSES,
            Self::Anthropic => ANTHROPIC,
            Self::Chat => CHAT,
        }
    }
    pub fn image_part(self) -> &'static str {
        match self {
            Self::Responses => "an input_image part",
            Self::Anthropic => "an image part",
            Self::Chat => "an image_url part",
        }
    }
}

pub fn deployment(model: &str, accounts: Option<&BTreeMap<String, String>>) -> String {
    let Some(accounts) = accounts else { return model.to_string() };
    let mut best: Option<(&str, &str)> = None;
    for (prefix, account) in accounts {
        if model.starts_with(prefix) && best.map(|(b, _)| prefix.len() > b.len()).unwrap_or(true) {
            best = Some((prefix, account));
        }
    }
    match best {
        Some((prefix, account)) => format!("{}/{}@{}", prefix.trim_end_matches('-'), &model[prefix.len()..], account),
        None => model.to_string(),
    }
}

pub fn user(kind: ProviderKind, text: &str) -> Value {
    match kind {
        ProviderKind::Responses => json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]}),
        ProviderKind::Anthropic => json!({"role": "user", "content": [{"type": "text", "text": text}]}),
        ProviderKind::Chat => json!({"role": "user", "content": text}),
    }
}

pub fn note(kind: ProviderKind, text: &str) -> Value {
    match kind {
        ProviderKind::Responses | ProviderKind::Chat => json!({"role": "developer", "content": [{"type": "input_text", "text": text}]}),
        ProviderKind::Anthropic => json!({"role": "system", "content": [{"type": "text", "text": text}]}),
    }
}

pub fn tool_result(kind: ProviderKind, call_id: Option<&str>, output: &str) -> Value {
    let call_id = call_id.unwrap_or("");
    match kind {
        ProviderKind::Responses => json!({"type": "function_call_output", "call_id": call_id, "output": output}),
        ProviderKind::Anthropic => json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": call_id, "content": output}]}),
        ProviderKind::Chat => json!({"role": "tool", "tool_call_id": call_id, "content": output}),
    }
}

/// A user message from text plus image parts (kind-agnostic `input_image` parts, as `inputs::image_part`
/// makes), converted to the provider's own shape: upstream's `provider.user(parts)`.
pub fn user_parts(kind: ProviderKind, text: &str, images: &[Value]) -> Value {
    let mut parts: Vec<Value> = vec![json!({"type": "input_text", "text": text})];
    parts.extend(images.iter().cloned());
    match kind {
        ProviderKind::Responses => json!({"type": "message", "role": "user", "content": parts}),
        ProviderKind::Anthropic => {
            let content: Vec<Value> = parts
                .iter()
                .map(|p| {
                    let url = p.get("image_url").and_then(Value::as_str).unwrap_or("");
                    if p.get("type").and_then(Value::as_str) == Some("input_image") {
                        if let Some((media, data)) = data_url(url) {
                            return json!({"type": "image", "source": {"type": "base64", "media_type": media, "data": data}});
                        }
                    }
                    json!({"type": "text", "text": p.get("text").and_then(Value::as_str).unwrap_or("")})
                })
                .collect();
            json!({"role": "user", "content": content})
        }
        ProviderKind::Chat => {
            if parts.iter().all(|p| p.get("type").and_then(Value::as_str) == Some("input_text")) {
                let text: String = parts.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect();
                json!({"role": "user", "content": text})
            } else {
                let content: Vec<Value> = parts
                    .iter()
                    .map(|p| {
                        if p.get("type").and_then(Value::as_str) == Some("input_image") {
                            json!({"type": "image_url", "image_url": {"url": p.get("image_url").cloned().unwrap_or(Value::Null)}})
                        } else {
                            json!({"type": "text", "text": p.get("text").and_then(Value::as_str).unwrap_or("")})
                        }
                    })
                    .collect();
                json!({"role": "user", "content": content})
            }
        }
    }
}

fn data_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("data:")?;
    let (media, data) = rest.split_once(";base64,")?;
    Some((media.to_string(), data.to_string()))
}

/// Call IDs that have no result yet (after an interrupt), in transcript order. Mirrors upstream
/// `provider.open_calls` for each API.
pub fn open_calls(kind: ProviderKind, items: &[Value]) -> Vec<Option<String>> {
    match kind {
        ProviderKind::Responses => {
            let answered: std::collections::HashSet<Option<String>> = items
                .iter()
                .filter(|i| i.get("type").and_then(Value::as_str) == Some("function_call_output"))
                .map(|i| i.get("call_id").and_then(Value::as_str).map(String::from))
                .collect();
            items
                .iter()
                .filter(|i| i.get("type").and_then(Value::as_str) == Some("function_call"))
                .map(|i| i.get("call_id").and_then(Value::as_str).map(String::from))
                .filter(|id| !answered.contains(id))
                .collect()
        }
        ProviderKind::Chat => {
            let answered: std::collections::HashSet<Option<String>> = items
                .iter()
                .filter(|i| i.get("role").and_then(Value::as_str) == Some("tool"))
                .map(|i| i.get("tool_call_id").and_then(Value::as_str).map(String::from))
                .collect();
            items
                .iter()
                .filter(|i| i.get("role").and_then(Value::as_str) == Some("assistant"))
                .flat_map(|i| i.get("tool_calls").and_then(Value::as_array).cloned().unwrap_or_default())
                .map(|c| c.get("id").and_then(Value::as_str).map(String::from))
                .filter(|id| !answered.contains(id))
                .collect()
        }
        ProviderKind::Anthropic => {
            let answered: std::collections::HashSet<Option<String>> = items
                .iter()
                .filter(|i| i.get("role").and_then(Value::as_str) == Some("user"))
                .filter_map(|i| i.get("content").and_then(Value::as_array))
                .flat_map(|blocks| blocks.iter())
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                .map(|b| b.get("tool_use_id").and_then(Value::as_str).map(String::from))
                .collect();
            items
                .iter()
                .filter(|i| i.get("role").and_then(Value::as_str) == Some("assistant"))
                .filter_map(|i| i.get("content").and_then(Value::as_array))
                .flat_map(|blocks| blocks.iter())
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
                .map(|b| b.get("id").and_then(Value::as_str).map(String::from))
                .filter(|id| !answered.contains(id))
                .collect()
        }
    }
}

/// Give every open call a result with *text*, placed where the API wants it (right after its call, or after
/// the run of calls it belongs to). Returns how many were added. Mirrors upstream `provider.pair_calls`.
pub fn pair_calls(kind: ProviderKind, items: &mut Vec<Value>, text: &str) -> usize {
    match kind {
        ProviderKind::Responses => {
            let have: std::collections::HashSet<Option<String>> = items
                .iter()
                .filter(|i| i.get("type").and_then(Value::as_str) == Some("function_call_output"))
                .map(|i| i.get("call_id").and_then(Value::as_str).map(String::from))
                .collect();
            let mut out: Vec<Value> = Vec::with_capacity(items.len());
            let mut pending: Vec<Option<String>> = vec![];
            let mut added = 0usize;
            for it in items.iter().chain(std::iter::once(&Value::Null)) {
                let ty = it.get("type").and_then(Value::as_str);
                if !pending.is_empty() && !matches!(ty, Some("function_call" | "function_call_output")) {
                    for c in pending.drain(..) {
                        out.push(json!({"type": "function_call_output", "call_id": c, "output": text}));
                        added += 1;
                    }
                }
                if !it.is_null() {
                    out.push(it.clone());
                }
                if ty == Some("function_call") {
                    let id = it.get("call_id").and_then(Value::as_str).map(String::from);
                    if !have.contains(&id) {
                        pending.push(id);
                    }
                }
            }
            *items = out;
            added
        }
        ProviderKind::Chat => {
            let missing: std::collections::HashSet<Option<String>> = open_calls(kind, items).into_iter().collect();
            let mut added = 0usize;
            let mut out: Vec<Value> = Vec::with_capacity(items.len());
            for item in items.iter() {
                out.push(item.clone());
                if item.get("role").and_then(Value::as_str) == Some("assistant") {
                    if let Some(calls) = item.get("tool_calls").and_then(Value::as_array) {
                        for c in calls {
                            let id = c.get("id").and_then(Value::as_str).map(String::from);
                            if missing.contains(&id) {
                                out.push(json!({"role": "tool", "tool_call_id": id, "content": text}));
                                added += 1;
                            }
                        }
                    }
                }
            }
            *items = out;
            added
        }
        ProviderKind::Anthropic => {
            let missing: std::collections::HashSet<Option<String>> = open_calls(kind, items).into_iter().collect();
            let mut added = 0usize;
            let mut out: Vec<Value> = Vec::with_capacity(items.len());
            for item in items.iter() {
                out.push(item.clone());
                if item.get("role").and_then(Value::as_str) == Some("assistant") {
                    if let Some(blocks) = item.get("content").and_then(Value::as_array) {
                        let results: Vec<Value> = blocks
                            .iter()
                            .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
                            .map(|b| b.get("id").and_then(Value::as_str).map(String::from))
                            .filter(|id| missing.contains(id))
                            .map(|id| json!({"type": "tool_result", "tool_use_id": id, "content": text, "is_error": true}))
                            .collect();
                        added += results.len();
                        if !results.is_empty() {
                            out.push(json!({"role": "user", "content": results}));
                        }
                    }
                }
            }
            *items = out;
            added
        }
    }
}

pub fn sendable(kind: ProviderKind, items: &[Value]) -> Vec<Value> {
    items
        .iter()
        .map(|it| {
            let mut out = it.clone();
            if kind == ProviderKind::Responses
                && matches!(out.get("type").and_then(Value::as_str), Some("message" | "reasoning" | "function_call"))
            {
                if let Some(obj) = out.as_object_mut() {
                    obj.remove("id");
                }
            }
            out
        })
        .collect()
}

pub fn request_body(kind: ProviderKind, cfg: &Config, prompt: &str, items: &[Value], session_id: &str, plan: bool) -> Value {
    match kind {
        ProviderKind::Responses => {
            let mut body = json!({
                "model": deployment(&cfg.model, cfg.accounts.as_ref()),
                "instructions": prompt,
                "input": sendable(kind, items),
                "tools": [tools::tool_spec("root")],
                "parallel_tool_calls": cfg.parallel_tool_calls,
                "reasoning": {"effort": cfg.reasoning_effort},
                "store": false,
                "include": ["reasoning.encrypted_content"],
                "stream": cfg.stream || plan,
            });
            if let Some(tier) = &cfg.service_tier {
                body["service_tier"] = json!(tier);
            }
            if let Some(summary) = &cfg.reasoning_summary {
                body["reasoning"]["summary"] = json!(summary);
            }
            if cfg.prompt_cache_key {
                body["prompt_cache_key"] = json!(session_id);
            }
            if let Some(max) = cfg.max_output_tokens.filter(|_| !plan) {
                body["max_output_tokens"] = json!(max);
            }
            body
        }
        ProviderKind::Chat => {
            let mut messages = vec![json!({"role": "system", "content": prompt})];
            messages.extend(chat_messages(items));
            let mut body = json!({
                "model": deployment(&cfg.model, cfg.accounts.as_ref()),
                "messages": messages,
                "tools": [chat_tool(tools::tool_spec("root"))],
                "stream": cfg.stream,
            });
            if cfg.stream {
                body["stream_options"] = json!({"include_usage": true});
            }
            if let Some(max) = cfg.max_output_tokens {
                let key = if cfg.model.starts_with("gpt-5") || cfg.model.starts_with("gpt-6") {
                    "max_completion_tokens"
                } else {
                    "max_tokens"
                };
                body[key] = json!(max);
            }
            if cfg.reasoning_effort != "none" {
                body["reasoning_effort"] = json!(cfg.reasoning_effort);
            }
            if let Some(extra) = &cfg.request_extra {
                if let (Some(obj), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
                    for (k, v) in extra {
                        obj.insert(k.clone(), v.clone());
                    }
                }
            }
            body
        }
        ProviderKind::Anthropic => {
            let mut body = json!({
                "model": deployment(&cfg.model, cfg.accounts.as_ref()),
                "max_tokens": cfg.max_output_tokens.unwrap_or(128_000),
                "system": prompt,
                "messages": anthropic_messages(items),
                "tools": [anthropic_tool(tools::tool_spec("root"))],
                "cache_control": {"type": "ephemeral"},
            });
            if cfg.reasoning_effort == "none" || cfg.reasoning_effort == "off" {
                body["thinking"] = json!({"type": "disabled"});
            } else {
                let mut thinking = json!({"type": "adaptive"});
                if let Some(summary) = &cfg.reasoning_summary {
                    thinking["display"] = json!("summarized");
                    let _ = summary;
                }
                body["thinking"] = thinking;
                body["output_config"] = json!({"effort": cfg.reasoning_effort});
            }
            if !cfg.parallel_tool_calls {
                body["tool_choice"] = json!({"type": "auto", "disable_parallel_tool_use": true});
            }
            body
        }
    }
}

fn chat_messages(items: &[Value]) -> Vec<Value> {
    let mut messages: Vec<Value> = vec![];
    for item in items {
        match item.get("type").and_then(Value::as_str) {
            Some("function_call") => {
                let call = json!({
                    "id": item.get("call_id").cloned().unwrap_or(Value::Null),
                    "type": "function",
                    "function": {
                        "name": item.get("name").cloned().unwrap_or(Value::Null),
                        "arguments": item.get("arguments").cloned().unwrap_or(json!("{}")),
                    }
                });
                let append_to_last = messages.last_mut()
                    .filter(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
                    .and_then(|m| m.get_mut("tool_calls").and_then(Value::as_array_mut));
                if let Some(calls) = append_to_last {
                    calls.push(call);
                } else {
                    messages.push(json!({"role": "assistant", "content": "", "tool_calls": [call]}));
                }
            }
            Some("function_call_output") => messages.push(json!({
                "role": "tool",
                "tool_call_id": item.get("call_id").cloned().unwrap_or(Value::Null),
                "content": item.get("output").cloned().unwrap_or(Value::Null),
            })),
            _ => match item.get("role").and_then(Value::as_str) {
                Some("assistant") => {
                    let text = message_text(item);
                    if !text.is_empty() {
                        messages.push(json!({"role": "assistant", "content": text}));
                    }
                }
                Some("developer") | Some("system") => {
                    let text = message_text(item);
                    if !text.is_empty() {
                        messages.push(json!({"role": "user", "content": text}));
                    }
                }
                _ => {
                    let text = message_text(item);
                    if !text.is_empty() {
                        messages.push(json!({"role": "user", "content": text}));
                    }
                }
            },
        }
    }
    messages
}

fn anthropic_messages(items: &[Value]) -> Vec<Value> {
    let mut messages: Vec<Value> = vec![];
    for item in items {
        match item.get("type").and_then(Value::as_str) {
            Some("function_call") => {
                let call = json!({
                    "type": "tool_use",
                    "id": item.get("call_id").cloned().unwrap_or(Value::Null),
                    "name": item.get("name").cloned().unwrap_or(Value::Null),
                    "input": serde_json::from_str::<Value>(item.get("arguments").and_then(Value::as_str).unwrap_or("{}")).unwrap_or(json!({})),
                });
                let append_to_last = messages.last_mut()
                    .filter(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
                    .and_then(|m| m.get_mut("content").and_then(Value::as_array_mut));
                if let Some(content) = append_to_last {
                    content.push(call);
                } else {
                    messages.push(json!({"role": "assistant", "content": [call]}));
                }
            }
            Some("function_call_output") => messages.push(json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": item.get("call_id").cloned().unwrap_or(Value::Null),
                    "content": item.get("output").cloned().unwrap_or(Value::Null),
                }],
            })),
            _ => match item.get("role").and_then(Value::as_str) {
                Some("assistant") => {
                    let text = message_text(item);
                    if !text.is_empty() {
                        messages.push(json!({"role": "assistant", "content": [{"type": "text", "text": text}]}));
                    }
                }
                Some("system") => {
                    let text = message_text(item);
                    if !text.is_empty() {
                        messages.push(json!({"role": "user", "content": [{"type": "text", "text": text}]}));
                    }
                }
                _ => {
                    let text = message_text(item);
                    if !text.is_empty() {
                        messages.push(json!({"role": "user", "content": [{"type": "text", "text": text}]}));
                    }
                }
            },
        }
    }
    messages
}

fn chat_tool(spec: Value) -> Value {
    json!({"type": "function", "function": {"name": spec["name"], "description": spec["description"], "parameters": spec["parameters"]}})
}

fn anthropic_tool(spec: Value) -> Value {
    json!({"name": spec["name"], "description": spec["description"], "input_schema": spec["parameters"]})
}

pub fn send(kind: ProviderKind, cfg: &Config, session_id: &str, api_key: Option<&str>, _plan: bool, body: &Value) -> Result<Value> {
    let base = cfg.api_base.trim_end_matches('/').to_string();
    let (url, auth_header) = match kind {
        ProviderKind::Responses => (format!("{base}/responses"), "Authorization"),
        ProviderKind::Chat => (format!("{base}/chat/completions"), "Authorization"),
        ProviderKind::Anthropic => (format!("{base}/v1/messages"), "x-api-key"),
    };
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Some(token) = api_key {
        if kind == ProviderKind::Anthropic {
            headers.insert("x-api-key", HeaderValue::from_str(token)?);
        } else {
            headers.insert(auth_header, HeaderValue::from_str(&format!("Bearer {token}"))?);
        }
    }
    if kind == ProviderKind::Anthropic {
        headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        headers.insert("anthropic-beta", HeaderValue::from_static("messages-2025-09-01"));
        if let Some(token) = api_key {
            headers.insert("authorization", HeaderValue::from_str(&format!("Bearer {token}"))?);
        }
    }
    if cfg.prompt_cache_key && kind == ProviderKind::Responses {
        if let Ok(uuid) = uuid::Uuid::parse_str(session_id) {
            headers.insert("session_id", HeaderValue::from_str(&uuid.to_string())?);
        }
    }
    let timeout = Duration::from_secs(600);
    let client = Client::builder().timeout(timeout).build()?;
    let response = client.post(url).headers(headers).json(body).send()?;
    let status = response.status().as_u16();
    let retry_after = retry_after(&response);
    let text = response.text()?;
    if status >= 400 {
        return Err(ProviderError::Http { status, body: text, retry_after }.into());
    }
    if text.trim_start().starts_with("data:") || text.contains("\ndata:") {
        return parse_stream(kind, &text);
    }
    let data: Value = serde_json::from_str(&text)
        .map_err(|e| ProviderError::Interrupted(format!("the API response was not JSON ({e}): {}", &text[..text.len().min(500)])))?;
    if let Some(err) = data.get("error") {
        let code = err.get("code").or_else(|| err.get("type")).and_then(Value::as_str).unwrap_or("error");
        return Err(ProviderError::Stream { code: code.to_string(), body: data.to_string() }.into());
    }
    normalize_json(kind, data)
}

fn retry_after(response: &Response) -> Option<f64> {
    let value = response.headers().get("retry-after")?.to_str().ok()?;
    if let Ok(seconds) = value.parse::<f64>() {
        return Some(seconds);
    }
    chrono::DateTime::parse_from_rfc2822(value)
        .ok()
        .map(|dt| (dt.timestamp() as f64 - chrono::Utc::now().timestamp() as f64).max(0.0))
}

fn normalize_json(kind: ProviderKind, data: Value) -> Result<Value> {
    match kind {
        ProviderKind::Responses => {
            if !data.get("output").map(Value::is_array).unwrap_or(false) {
                return Err(ProviderError::Interrupted(format!("unfinished response: {}", &data.to_string()[..data.to_string().len().min(500)])).into());
            }
            Ok(data)
        }
        ProviderKind::Anthropic => {
            let stop = data.get("stop_reason").and_then(Value::as_str).unwrap_or("");
            if stop.is_empty() {
                return Err(ProviderError::Interrupted("the Anthropic response had no stop_reason".into()).into());
            }
            Ok(anthropic_normalized(data))
        }
        ProviderKind::Chat => {
            if data.get("choices").and_then(Value::as_array).map(|a| a.is_empty()).unwrap_or(true) {
                return Err(ProviderError::Interrupted(format!("unfinished response: {data}")).into());
            }
            Ok(chat_normalized(data))
        }
    }
}

fn parse_stream(kind: ProviderKind, text: &str) -> Result<Value> {
    let events = sse_events(text);
    match kind {
        ProviderKind::Responses => {
            let mut items: BTreeMap<usize, Value> = BTreeMap::new();
            for (event, data) in events {
                if data.trim() == "[DONE]" {
                    break;
                }
                let value: Value = match serde_json::from_str(&data) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                let kind = value.get("type").and_then(Value::as_str).unwrap_or(event.as_str());
                match kind {
                    "response.output_item.done" => {
                        if let Some(item) = value.get("item") {
                            let index = value.get("output_index").and_then(Value::as_u64).unwrap_or(items.len() as u64) as usize;
                            items.insert(index, item.clone());
                        }
                    }
                    "response.completed" | "response.incomplete" => {
                        let mut final_response = value.get("response").cloned().unwrap_or_else(|| json!({}));
                        if !items.is_empty() {
                            final_response["output"] = Value::Array(items.values().cloned().collect());
                        }
                        return Ok(final_response);
                    }
                    "response.failed" => {
                        let err = value.pointer("/response/error").cloned().unwrap_or_else(|| json!({}));
                        let code = err.get("code").and_then(Value::as_str).unwrap_or("error").to_string();
                        return Err(ProviderError::Stream { code, body: json!({"error": err}).to_string() }.into());
                    }
                    "error" => {
                        let code = value.get("code").and_then(Value::as_str)
                            .or_else(|| value.pointer("/error/code").and_then(Value::as_str))
                            .unwrap_or("error").to_string();
                        return Err(ProviderError::Stream { code, body: data }.into());
                    }
                    _ => {}
                }
            }
            Err(ProviderError::Interrupted("the stream ended before response.completed".into()).into())
        }
        ProviderKind::Chat => {
            let mut role = String::from("assistant");
            let mut content = String::new();
            let mut calls: BTreeMap<usize, Value> = BTreeMap::new();
            let mut model = Value::Null;
            let mut usage = json!({});
            let mut finish_reason = Value::Null;
            for (_, data) in events {
                if data.trim() == "[DONE]" {
                    break;
                }
                let value: Value = match serde_json::from_str(&data) { Ok(v) => v, Err(_) => continue };
                if let Some(m) = value.get("model") { model = m.clone(); }
                if let Some(u) = value.get("usage").filter(|u| !u.is_null()) { usage = u.clone(); }
                let Some(choice) = value.get("choices").and_then(Value::as_array).and_then(|a| a.first()) else { continue };
                if let Some(fr) = choice.get("finish_reason").filter(|v| !v.is_null()) { finish_reason = fr.clone(); }
                let delta = choice.get("delta").cloned().unwrap_or_else(|| json!({}));
                if let Some(r) = delta.get("role").and_then(Value::as_str) { role = r.to_string(); }
                if let Some(c) = delta.get("content").and_then(Value::as_str) { content.push_str(c); }
                if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
                    for tc in tcs {
                        let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                        let entry = calls.entry(idx).or_insert_with(|| json!({"id": "", "type": "function", "function": {"name": "", "arguments": ""}}));
                        if let Some(id) = tc.get("id").and_then(Value::as_str) { entry["id"] = json!(id); }
                        if let Some(name) = tc.pointer("/function/name").and_then(Value::as_str) { entry["function"]["name"] = json!(name); }
                        if let Some(args) = tc.pointer("/function/arguments").and_then(Value::as_str) { entry["function"]["arguments"] = json!(format!("{}{}", entry["function"]["arguments"].as_str().unwrap_or(""), args)); }
                    }
                }
            }
            let mut assistant = json!({"role": role, "content": content});
            if !calls.is_empty() { assistant["tool_calls"] = Value::Array(calls.into_values().collect()); }
            normalize_json(kind, json!({"choices": [{"message": assistant, "finish_reason": finish_reason}], "usage": usage, "model": model}))
        }
        ProviderKind::Anthropic => {
            // Assemble Messages SSE events into the final message object.
            let mut message = json!({"role": "assistant", "content": []});
            let mut usage = json!({});
            let mut stop_reason: Option<String> = None;
            for (event, data) in events {
                let value: Value = match serde_json::from_str(&data) { Ok(v) => v, Err(_) => continue };
                match event.as_str() {
                    "message_start" => {
                        if let Some(m) = value.get("message") {
                            message = m.clone();
                            if let Some(u) = m.get("usage") { usage = u.clone(); }
                        }
                    }
                    "content_block_start" => {
                        let idx = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                        if let Some(block) = value.get("content_block") {
                            let arr = message["content"].as_array_mut().unwrap();
                            while arr.len() <= idx { arr.push(json!({"type": "text", "text": ""})); }
                            arr[idx] = block.clone();
                        }
                    }
                    "content_block_delta" => {
                        let idx = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                        if let Some(block) = message["content"].as_array_mut().and_then(|a| a.get_mut(idx)) {
                            let delta = value.get("delta").cloned().unwrap_or_else(|| json!({}));
                            match delta.get("type").and_then(Value::as_str) {
                                Some("text_delta") => {
                                    let text = delta.get("text").and_then(Value::as_str).unwrap_or("");
                                    let old = block.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                                    block["text"] = json!(format!("{old}{text}"));
                                }
                                Some("input_json_delta") => {
                                    let partial = delta.get("partial_json").and_then(Value::as_str).unwrap_or("");
                                    let old = block.get("partial_json").and_then(Value::as_str).unwrap_or("").to_string();
                                    block["partial_json"] = json!(format!("{old}{partial}"));
                                }
                                Some("thinking_delta") => {
                                    let text = delta.get("thinking").and_then(Value::as_str).unwrap_or("");
                                    let old = block.get("thinking").and_then(Value::as_str).unwrap_or("").to_string();
                                    block["thinking"] = json!(format!("{old}{text}"));
                                }
                                Some("signature_delta") => {
                                    block["signature"] = delta.get("signature").cloned().unwrap_or(Value::Null);
                                }
                                _ => {}
                            }
                        }
                    }
                    "content_block_stop" => {
                        if let Some(block) = message["content"].as_array_mut().and_then(|a| a.get_mut(value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize)) {
                            if let Some(partial) = block.get("partial_json").and_then(Value::as_str) {
                                if let Ok(input) = serde_json::from_str::<Value>(partial) {
                                    block["input"] = input;
                                }
                                if let Some(obj) = block.as_object_mut() { obj.remove("partial_json"); }
                            }
                        }
                    }
                    "message_delta" => {
                        if let Some(sr) = value.pointer("/delta/stop_reason").and_then(Value::as_str) { stop_reason = Some(sr.to_string()); }
                        if let Some(u) = value.get("usage") {
                            for key in ["input_tokens", "output_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"] {
                                if let Some(v) = u.get(key) { usage[key] = v.clone(); }
                            }
                        }
                    }
                    _ => {}
                }
            }
            message["stop_reason"] = json!(stop_reason);
            message["usage"] = usage;
            normalize_json(ProviderKind::Anthropic, message)
        }
    }
}

fn sse_events(text: &str) -> Vec<(String, String)> {
    let mut out = vec![];
    let mut event = String::new();
    let mut data: Vec<String> = vec![];
    for line in text.lines() {
        if line.is_empty() {
            if !data.is_empty() {
                out.push((std::mem::take(&mut event), data.join("\n")));
                data.clear();
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            event = rest.trim_start().to_string();
        } else if let Some(rest) = line.strip_prefix("data:") {
            data.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        }
    }
    if !data.is_empty() {
        out.push((event, data.join("\n")));
    }
    out
}

pub fn digest(kind: ProviderKind, response: &Value, keep_reasoning: bool) -> (Vec<Value>, Vec<Call>, String) {
    match kind {
        ProviderKind::Responses => {
            let mut kept = vec![];
            let mut text = String::new();
            for item in response.get("output").and_then(Value::as_array).into_iter().flatten() {
                match item.get("type").and_then(Value::as_str) {
                    Some("reasoning") => {
                        if keep_reasoning && item.get("encrypted_content").is_some() {
                            let mut out = json!({"type": "reasoning"});
                            for key in ["id", "summary", "encrypted_content", "content"] {
                                if let Some(v) = item.get(key) { out[key] = v.clone(); }
                            }
                            kept.push(out);
                        }
                    }
                    Some("message") => {
                        if item.get("role").and_then(Value::as_str) == Some("user") {
                            kept.push(item.clone());
                        } else {
                            text.push_str(&message_text(item));
                            let mut out = json!({"type": "message", "role": item.get("role").cloned().unwrap_or(json!("assistant")), "id": item.get("id").cloned().unwrap_or(Value::Null), "content": item.get("content").cloned().unwrap_or(json!([]))});
                            if out["id"].is_null() { out.as_object_mut().unwrap().remove("id"); }
                            kept.push(out);
                        }
                    }
                    Some("function_call") => {
                        let mut out = json!({"type": "function_call"});
                        for key in ["id", "call_id", "name", "arguments"] {
                            if let Some(v) = item.get(key) { out[key] = v.clone(); }
                        }
                        kept.push(out);
                    }
                    _ => kept.push(item.clone()),
                }
            }
            let calls = response.get("output").and_then(Value::as_array).into_iter().flatten()
                .filter(|it| it.get("type").and_then(Value::as_str) == Some("function_call"))
                .map(|it| Call {
                    call_id: it.get("call_id").and_then(Value::as_str).map(String::from),
                    name: it.get("name").and_then(Value::as_str).map(String::from),
                    arguments: it.get("arguments").and_then(Value::as_str).unwrap_or("{}").to_string(),
                }).collect();
            (kept, calls, text)
        }
        ProviderKind::Anthropic => {
            let mut kept = vec![];
            let mut calls = vec![];
            let mut text = String::new();
            for item in response.get("output").and_then(Value::as_array).into_iter().flatten() {
                match item.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        text.push_str(item.get("text").and_then(Value::as_str).unwrap_or(""));
                    }
                    Some("tool_use") => {
                        let input = item.get("input").cloned().unwrap_or(json!({}));
                        calls.push(Call {
                            call_id: item.get("id").and_then(Value::as_str).map(String::from),
                            name: item.get("name").and_then(Value::as_str).map(String::from),
                            arguments: input.to_string(),
                        });
                    }
                    _ => {}
                }
            }
            kept.push(json!({"role": "assistant", "content": response.get("output").cloned().unwrap_or(json!([]))}));
            (kept, calls, text)
        }
        ProviderKind::Chat => {
            let message = response.pointer("/choices/0/message").cloned().unwrap_or(json!({"role":"assistant","content":""}));
            let text = message.get("content").and_then(Value::as_str).unwrap_or("").to_string();
            let calls = message.get("tool_calls").and_then(Value::as_array).into_iter().flatten().map(|tc| Call {
                call_id: tc.get("id").and_then(Value::as_str).map(String::from),
                name: tc.pointer("/function/name").and_then(Value::as_str).map(String::from),
                arguments: tc.pointer("/function/arguments").and_then(Value::as_str).unwrap_or("{}").to_string(),
            }).collect();
            (vec![message], calls, text)
        }
    }
}

fn message_text(item: &Value) -> String {
    item.get("content").and_then(Value::as_array).into_iter().flatten()
        .filter_map(|c| c.get("text").and_then(Value::as_str))
        .collect()
}

fn chat_normalized(data: Value) -> Value {
    let usage = data.get("usage").cloned().unwrap_or(json!({}));
    let choice = data.pointer("/choices/0").cloned().unwrap_or_else(|| json!({}));
    let message = choice.get("message").cloned().unwrap_or(json!({}));
    let tool_calls = message.get("tool_calls").cloned().unwrap_or(json!([]));
    let mut outputs = vec![];
    if let Some(content) = message.get("content") {
        if !content.is_null() && !content.as_str().map(str::is_empty).unwrap_or(false) {
            outputs.push(json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": content}]}));
        }
    }
    for tc in tool_calls.as_array().into_iter().flatten() {
        outputs.push(json!({
            "type": "function_call",
            "id": tc.get("id").cloned().unwrap_or(Value::Null),
            "call_id": tc.get("id").cloned().unwrap_or(Value::Null),
            "name": tc.pointer("/function/name").cloned().unwrap_or(Value::Null),
            "arguments": tc.pointer("/function/arguments").cloned().unwrap_or(json!("{}")),
        }));
    }
    json!({
        "output": outputs,
        "usage": {
            "input_tokens": usage.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0),
            "input_tokens_details": {"cached_tokens": usage.pointer("/prompt_tokens_details/cached_tokens").and_then(Value::as_u64).unwrap_or(0)},
            "output_tokens": usage.get("completion_tokens").and_then(Value::as_u64).unwrap_or(0),
            "output_tokens_details": {"reasoning_tokens": usage.pointer("/completion_tokens_details/reasoning_tokens").and_then(Value::as_u64).unwrap_or(0)},
            "cost_usd": usage.get("cost").cloned().unwrap_or(Value::Null),
        },
        "model": data.get("model").cloned().unwrap_or(Value::Null),
        "status": if choice.get("finish_reason").and_then(Value::as_str) == Some("length") { "incomplete" } else { "completed" },
    })
}

fn anthropic_normalized(data: Value) -> Value {
    let u = data.get("usage").cloned().unwrap_or(json!({}));
    let read = u.get("cache_read_input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let written = u.get("cache_creation_input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let stop = data.get("stop_reason").and_then(Value::as_str).unwrap_or("");
    json!({
        "output": data.get("content").cloned().unwrap_or(json!([])),
        "model": data.get("model").cloned().unwrap_or(Value::Null),
        "stop_reason": stop,
        "status": if matches!(stop, "max_tokens" | "model_context_window_exceeded") { "incomplete" } else { "completed" },
        "usage": {
            "input_tokens": u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0) + read + written,
            "input_tokens_details": {"cached_tokens": read, "cache_write_tokens": written},
            "output_tokens": u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
            "output_tokens_details": {"reasoning_tokens": 0},
        },
    })
}

pub fn api_key(cfg: &Config) -> Option<String> {
    let name = cfg.api_key_env.as_deref()?;
    std::env::var(name).ok().filter(|s| !s.is_empty())
}

pub fn model_effort_allowed(effort: &str) -> bool {
    matches!(effort, "none" | "off" | "minimal" | "low" | "medium" | "high" | "xhigh")
}

#[allow(dead_code)]
fn _unused_context(err: anyhow::Error) -> anyhow::Error {
    err.context("provider call failed")
}

#[allow(dead_code)]
fn _unused_util(_: &dyn std::any::Any) {
    let _ = util::now();
}

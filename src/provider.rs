use crate::config::Config;
use crate::config::MidTurnSteering;
use crate::export::py_truthy;
use crate::tools;
use crate::util;
use anyhow::Result;
use reqwest::blocking::{Client, Response};
use reqwest::header::{HeaderMap, HeaderValue, CONTENT_TYPE};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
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

/// Whether this call goes over the WebSocket mode, where a message typed while the model works steers the
/// running response (`response.steer`) instead of waiting for the next call. Only for an interface someone types
/// into, and by default only where it exists: the GPT-6 family at OpenAI itself. `mid_turn_steering`: "auto",
/// true or false. (Upstream `providers.py:359`.)
pub fn steerable(cfg: &Config, agent_steerable: bool, ws_off: bool) -> bool {
    match cfg.mid_turn_steering {
        MidTurnSteering::Off => return false,
        MidTurnSteering::On => return true,
        MidTurnSteering::Auto => {}
    }
    if !agent_steerable || ws_off {
        return false;
    }
    let host = url::Url::parse(&cfg.api_base)
        .ok()
        .and_then(|u| u.host_str().map(|s| s.to_string()))
        .unwrap_or_default();
    let slug = cfg.model.rsplit('/').next().unwrap_or("").to_lowercase();
    host == "api.openai.com" && {
        let rest = slug.strip_prefix("gpt-").unwrap_or("");
        let major: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        major.parse::<u64>().map(|n| n >= 6).unwrap_or(false)
            && (rest.len() > major.len()
                && matches!(rest.as_bytes()[major.len()], b'.' | b'-' | b'_')
                || rest.len() == major.len())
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
                match messages.last_mut().filter(|m| m.get("role").and_then(Value::as_str) == Some("assistant")) {
                    Some(last) => {
                        let calls = last.as_object_mut().unwrap().entry("tool_calls").or_insert_with(|| json!([])).as_array_mut().unwrap();
                        calls.push(call);
                    }
                    None => messages.push(json!({"role": "assistant", "content": "", "tool_calls": [call]})),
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
                    let rc = item.get("reasoning_content").and_then(Value::as_str);
                    let rd = item.get("reasoning_details").filter(|v| !v.is_null());
                    if !text.is_empty() || rc.is_some() || rd.is_some() {
                        let mut msg = json!({"role": "assistant", "content": text});
                        if let Some(rc) = rc { msg["reasoning_content"] = json!(rc); }
                        if let Some(rd) = rd { msg["reasoning_details"] = rd.clone(); }
                        messages.push(msg);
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

pub fn send(
    kind: ProviderKind,
    cfg: &Config,
    session_id: &str,
    api_key: Option<&str>,
    _plan: bool,
    body: &Value,
    steerable_agent: bool,
    ws_off: bool,
    mut on_event: impl FnMut(&str, &Value) -> Result<()>,
) -> Result<Value> {
    let base = cfg.api_base.trim_end_matches('/').to_string();
    // Upstream `Responses.send`/`steerable`: when the call would go over the WebSocket mode, the Rust
    // build has no WebSocket transport yet, so it logs the deviation and falls back to HTTP.
    if kind == ProviderKind::Responses && steerable(cfg, steerable_agent, ws_off) {
        eprintln!("[harness] WebSocket steering transport not implemented in this build; falling back to HTTP for model {:?}", cfg.model);
    }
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
    let timeout_ms = cfg.stream_idle_timeout_ms;
    let timeout = Duration::from_secs(timeout_ms.saturating_div(1000));
    let client = Client::builder().timeout(timeout).build()?;
    let response = client.post(url).headers(headers).json(body).send()?;
    let status = response.status().as_u16();
    let retry_after = retry_after(&response);
    if status >= 400 {
        let text = response.text()?;
        return Err(ProviderError::Http { status, body: text, retry_after }.into());
    }
    // Upstream `_post`: read a stream when one was asked for (the ChatGPT route sends no
    // Content-Type), else JSON.
    let ctype = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let want_stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    if ctype.contains("event-stream") || (want_stream && !ctype.contains("json")) {
        let reader = BufReader::new(response);
        let lines = reader.split(b'\n').filter_map(|r| r.ok()).map(|b| {
            let text = String::from_utf8_lossy(&b).into_owned();
            text.trim_end_matches('\r').to_string()
        });
        return parse_stream_events(kind, sse_lines(lines), &mut on_event);
    }
    let text = response.text()?;
    if text.trim_start().starts_with("data:") || text.contains("\ndata:") {
        return parse_stream(kind, &text, &mut on_event);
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

fn parse_stream(
    kind: ProviderKind,
    text: &str,
    on_event: &mut dyn FnMut(&str, &Value) -> Result<()>,
) -> Result<Value> {
    parse_stream_events(kind, sse_events(text).into_iter(), on_event)
}

fn parse_stream_events<I>(
    kind: ProviderKind,
    events: I,
    on_event: &mut dyn FnMut(&str, &Value) -> Result<()>,
) -> Result<Value>
where
    I: Iterator<Item = (String, String)>,
{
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
                on_event(kind, &value)?;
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
            // Mirrors upstream Chat `read_stream`: events go out in the Responses names the
            // display understands (`response.output_text.delta` and friends).
            let mut content = String::new();
            let mut reasoning = String::new();
            let mut reasoning_details: Vec<Value> = Vec::new();
            let mut calls: BTreeMap<usize, Value> = BTreeMap::new();
            let mut model = Value::Null;
            let mut usage = json!({});
            let mut finish_reason = Value::Null;
            let mut done = false;
            let mut started_reasoning = false;
            let mut refused = false;
            for (_, data) in events {
                if data.trim() == "[DONE]" {
                    done = true;
                    break;
                }
                let chunk: Value = match serde_json::from_str(&data) { Ok(v) => v, Err(_) => continue };
                if let Some(err) = chunk.get("error").filter(|e| !e.is_null()) {
                    let err = if err.is_object() { err.clone() } else { json!({"message": err.to_string()}) };
                    let code = err.get("code").and_then(Value::as_str).or_else(|| err.get("type").and_then(Value::as_str)).unwrap_or("error").to_string();
                    return Err(ProviderError::Stream { code, body: json!({"error": err}).to_string() }.into());
                }
                if let Some(m) = chunk.get("model").filter(|m| !m.is_null()) { model = m.clone(); }
                if let Some(u) = chunk.get("usage").filter(|u| !u.is_null()) { usage = u.clone(); }
                let choices = chunk.get("choices").and_then(Value::as_array).cloned().unwrap_or_default();
                for choice in &choices {
                    let delta = choice.get("delta").cloned().unwrap_or_else(|| json!({}));
                    refused = refused || delta.get("refusal").map(py_truthy).unwrap_or(false);
                    if let Some(details) = delta.get("reasoning_details") {
                        merge_stream_list(&mut reasoning_details, details);
                    }
                    let piece = delta.get("reasoning_content").and_then(Value::as_str).filter(|s| !s.is_empty())
                        .or_else(|| delta.get("reasoning").and_then(Value::as_str));
                    if let Some(piece) = piece {
                        if !started_reasoning {
                            started_reasoning = true;
                            on_event("response.reasoning_summary_part.added", &json!({}))?;
                        }
                        reasoning.push_str(piece);
                        on_event("response.reasoning_summary_text.delta", &json!({"delta": piece}))?;
                    }
                    if let Some(text) = delta.get("content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        content.push_str(text);
                        on_event("response.output_text.delta", &json!({"delta": text}))?;
                    }
                    if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
                        for tc in tcs {
                            let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                            let slot = calls.entry(idx).or_insert_with(|| json!({"id": "", "type": "function", "function": {"name": "", "arguments": ""}}));
                            if let Some(id) = tc.get("id").and_then(Value::as_str) { slot["id"] = json!(id); }
                            if let Some(name) = tc.pointer("/function/name").and_then(Value::as_str) {
                                let old = slot["function"]["name"].as_str().unwrap_or("").to_string();
                                slot["function"]["name"] = json!(format!("{old}{name}"));
                            }
                            if let Some(args) = tc.pointer("/function/arguments").and_then(Value::as_str) {
                                let old = slot["function"]["arguments"].as_str().unwrap_or("").to_string();
                                slot["function"]["arguments"] = json!(format!("{old}{args}"));
                            }
                            // Keep vendor tool-call fields (e.g. Gemini's thought signature).
                            if let (Some(slot_obj), Some(tc_obj)) = (slot.as_object_mut(), tc.as_object()) {
                                for (k, v) in tc_obj {
                                    if !matches!(k.as_str(), "index" | "id" | "type" | "function") && !v.is_null() {
                                        if v.is_object() {
                                            let mut merged = slot_obj.get(k).and_then(Value::as_object).cloned().unwrap_or_default();
                                            for (mk, mv) in v.as_object().unwrap() { merged.insert(mk.clone(), mv.clone()); }
                                            slot_obj.insert(k.clone(), Value::Object(merged));
                                        } else {
                                            slot_obj.insert(k.clone(), v.clone());
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if let Some(fr) = choice.get("finish_reason").filter(|v| !v.is_null()) { finish_reason = fr.clone(); }
                }
            }
            if !done && finish_reason.is_null() {
                return Err(ProviderError::Interrupted("the stream ended before its final chunk".into()).into());
            }
            if started_reasoning {
                on_event("response.reasoning_summary_part.done", &json!({}))?;
            }
            on_event("response.output_item.done", &json!({}))?;
            on_event("response.completed", &json!({}))?;
            let content_value = if content.is_empty() && !calls.is_empty() {
                json!("")
            } else if content.is_empty() {
                Value::Null
            } else {
                json!(content)
            };
            let mut assistant = json!({"role": "assistant", "content": content_value});
            if !calls.is_empty() {
                let mut tool_calls: Vec<Value> = Vec::new();
                for (n, call) in calls.into_values().enumerate() {
                    let mut call = call;
                    if call.get("id").and_then(Value::as_str).unwrap_or("").is_empty() {
                        call["id"] = json!(format!("call_{n}"));
                    }
                    tool_calls.push(call);
                }
                assistant["tool_calls"] = Value::Array(tool_calls);
            }
            if !reasoning.is_empty() {
                assistant["reasoning_content"] = json!(reasoning);
            }
            if !reasoning_details.is_empty() {
                assistant["reasoning_details"] = Value::Array(reasoning_details);
            }
            let mut normalized = normalize_json(kind, json!({"choices": [{"message": assistant, "finish_reason": finish_reason}], "usage": usage, "model": model}))?;
            // Upstream `read_stream`: any refusal delta makes the assembled response a refusal
            // (`content_filter` finishes already arrive that way via `chat_normalized`).
            if refused {
                normalized["refusal"] = json!({"type": "refusal"});
            }
            Ok(normalized)
        }
        ProviderKind::Anthropic => {
            // Assemble Messages SSE events into the final message object.
            let mut message = json!({"role": "assistant", "content": []});
            let mut usage = json!({});
            let mut stop_reason: Option<String> = None;
            let mut stop_details: Value = Value::Null;
            let mut kinds: BTreeMap<usize, String> = BTreeMap::new();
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
                            let btype = block.get("type").and_then(Value::as_str).unwrap_or("").to_string();
                            kinds.insert(idx, btype.clone());
                            if btype == "thinking" {
                                on_event("response.reasoning_summary_part.added", &json!({}))?;
                            }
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
                                    on_event("response.output_text.delta", &json!({"delta": text}))?;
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
                                    on_event("response.reasoning_summary_text.delta", &json!({"delta": text}))?;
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
                        let stop_idx = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                        if kinds.get(&stop_idx).map(|k| k.as_str()) == Some("thinking") {
                            on_event("response.reasoning_summary_part.done", &json!({}))?;
                        } else {
                            on_event("response.output_item.done", &json!({}))?;
                        }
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
                        if let Some(sd) = value.pointer("/delta/stop_details").filter(|v| !v.is_null()) { stop_details = sd.clone(); }
                        if let Some(u) = value.get("usage") {
                            for key in ["input_tokens", "output_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"] {
                                if let Some(v) = u.get(key) { usage[key] = v.clone(); }
                            }
                        }
                    }
                    "message_stop" => {
                        on_event("response.completed", &json!({}))?;
                    }
                    _ => {}
                }
            }
            message["stop_reason"] = json!(stop_reason);
            if !stop_details.is_null() {
                message["stop_details"] = stop_details;
            }
            message["usage"] = usage;
            normalize_json(ProviderKind::Anthropic, message)
        }
    }
}

/// (event, data) pairs from a line iterator, as upstream `iter_sse` yields them as the
/// lines arrive; a trailing event with no blank line after it is yielded at the end.
fn sse_lines<I>(lines: I) -> impl Iterator<Item = (String, String)>
where
    I: Iterator<Item = String>,
{
    let mut lines = lines;
    let mut event = String::new();
    let mut data: Vec<String> = Vec::new();
    std::iter::from_fn(move || loop {
        match lines.next() {
            Some(line) => {
                if line.is_empty() {
                    if !data.is_empty() {
                        let out = (std::mem::take(&mut event), data.join("\n"));
                        data.clear();
                        return Some(out);
                    }
                } else if let Some(rest) = line.strip_prefix("event:") {
                    event = rest.trim_start().to_string();
                } else if let Some(rest) = line.strip_prefix("data:") {
                    data.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
                }
            }
            None => {
                if !data.is_empty() {
                    let out = (std::mem::take(&mut event), data.join("\n"));
                    data.clear();
                    return Some(out);
                }
                return None;
            }
        }
    })
}

/// Accumulate streamed indexed dicts (such as OpenRouter `reasoning_details`); upstream
/// `_merge_stream_list`.
fn merge_stream_list(acc: &mut Vec<Value>, incoming: &Value) {
    let Some(items) = incoming.as_array() else { return };
    for item in items {
        let Some(item_obj) = item.as_object() else { continue };
        let idx = item_obj.get("index").and_then(Value::as_i64);
        let cur = idx
            .filter(|&i| i >= 0 && (i as usize) < acc.len())
            .and_then(|i| acc.get_mut(i as usize))
            .filter(|cur| cur.get("type") == item_obj.get("type"));
        match cur {
            Some(cur) => {
                let Some(cur_obj) = cur.as_object_mut() else { continue };
                for (k, v) in item_obj {
                    if matches!(k.as_str(), "text" | "summary" | "data" | "signature") {
                        if let Some(s) = v.as_str() {
                            let old = cur_obj.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                            cur_obj.insert(k.clone(), json!(format!("{old}{s}")));
                        }
                    } else if !v.is_null() {
                        cur_obj.insert(k.clone(), v.clone());
                    }
                }
            }
            None => acc.push(item.clone()),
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

/// The unified transcript message item for a Chat reply, reasoning carried for the next request.
fn chat_message_item(text: &str, reasoning_content: Option<&str>, reasoning_details: Option<&[Value]>) -> Value {
    let mut item = json!({"type": "message", "role": "assistant", "content": if text.is_empty() { json!([]) } else { json!([{"type": "output_text", "text": text}]) }});
    if let Some(rc) = reasoning_content {
        item["reasoning_content"] = json!(rc);
    }
    if let Some(rd) = reasoning_details {
        item["reasoning_details"] = Value::Array(rd.to_vec());
    }
    item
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
            // The normalized response carries Responses-shaped output items; a raw completion
            // (choices[0].message) is read the same way. Either way the transcript keeps unified
            // items, with reasoning carried on the message item for the next request.
            let mut text = String::new();
            let mut reasoning_content: Option<String> = None;
            let mut reasoning_details: Option<Vec<Value>> = None;
            let mut calls: Vec<Call> = Vec::new();
            let mut kept: Vec<Value> = Vec::new();
            if let Some(message) = response.pointer("/choices/0/message") {
                text = message.get("content").and_then(Value::as_str).unwrap_or("").to_string();
                reasoning_content = message.get("reasoning_content").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
                reasoning_details = message.get("reasoning_details").and_then(Value::as_array).filter(|a| !a.is_empty()).cloned();
                if let Some(tcs) = message.get("tool_calls").and_then(Value::as_array) {
                    for tc in tcs {
                        calls.push(Call {
                            call_id: tc.get("id").and_then(Value::as_str).map(String::from),
                            name: tc.pointer("/function/name").and_then(Value::as_str).map(String::from),
                            arguments: tc.pointer("/function/arguments").and_then(Value::as_str).unwrap_or("{}").to_string(),
                        });
                        kept.push(json!({"type": "function_call", "call_id": tc.get("id").cloned().unwrap_or(Value::Null), "name": tc.pointer("/function/name").cloned().unwrap_or(Value::Null), "arguments": tc.pointer("/function/arguments").cloned().unwrap_or(json!("{}"))}));
                    }
                }
                if !text.is_empty() || reasoning_content.is_some() || reasoning_details.is_some() || calls.is_empty() {
                    let mut items = vec![chat_message_item(&text, reasoning_content.as_deref(), reasoning_details.as_deref())];
                    items.extend(kept);
                    kept = items;
                }
            } else {
                for item in response.get("output").and_then(Value::as_array).into_iter().flatten() {
                    match item.get("type").and_then(Value::as_str) {
                        Some("message") => {
                            text.push_str(&message_text(item));
                            if reasoning_content.is_none() {
                                reasoning_content = item.get("reasoning_content").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
                            }
                            if reasoning_details.is_none() {
                                reasoning_details = item.get("reasoning_details").and_then(Value::as_array).filter(|a| !a.is_empty()).cloned();
                            }
                        }
                        Some("function_call") => {
                            calls.push(Call {
                                call_id: item.get("call_id").and_then(Value::as_str).map(String::from),
                                name: item.get("name").and_then(Value::as_str).map(String::from),
                                arguments: item.get("arguments").and_then(Value::as_str).unwrap_or("{}").to_string(),
                            });
                            kept.push(item.clone());
                        }
                        _ => {}
                    }
                }
                if !text.is_empty() || reasoning_content.is_some() || reasoning_details.is_some() {
                    let mut items = vec![chat_message_item(&text, reasoning_content.as_deref(), reasoning_details.as_deref())];
                    items.extend(kept);
                    kept = items;
                }
            }
            (kept, calls, text)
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
    let content_val = message.get("content").cloned().unwrap_or(Value::Null);
    let has_content = !content_val.is_null() && !content_val.as_str().map(str::is_empty).unwrap_or(false);
    let reasoning_content = message.get("reasoning_content").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    let reasoning_details = message.get("reasoning_details").and_then(Value::as_array).filter(|a| !a.is_empty()).cloned();
    if has_content || reasoning_content.is_some() || reasoning_details.is_some() {
        let mut item = json!({"type": "message", "role": "assistant", "content": if has_content { json!([{"type": "output_text", "text": content_val}]) } else { json!([]) }});
        if let Some(rc) = &reasoning_content {
            item["reasoning_content"] = json!(rc);
        }
        if let Some(rd) = &reasoning_details {
            item["reasoning_details"] = Value::Array(rd.clone());
        }
        outputs.push(item);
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
    // Upstream `from_json`: a refusal message or a `content_filter` finish is a classifier refusal.
    let refused = message.get("refusal").map(py_truthy).unwrap_or(false)
        || choice.get("finish_reason").and_then(Value::as_str) == Some("content_filter");
    json!({
        "output": outputs,
        "refusal": if refused { json!({"type": "refusal"}) } else { Value::Null },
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
    // Upstream Anthropic `send`: `stop_details` rides along when present; a `refusal` stop is a
    // classifier refusal carrying them (or the bare `{"type": "refusal"}` when there are none).
    let mut incomplete_details = json!({"reason": stop});
    if let Some(sd) = data.get("stop_details").filter(|v| py_truthy(v)) {
        incomplete_details["stop_details"] = sd.clone();
    }
    json!({
        "output": data.get("content").cloned().unwrap_or(json!([])),
        "model": data.get("model").cloned().unwrap_or(Value::Null),
        "stop_reason": stop,
        "status": if matches!(stop, "max_tokens" | "model_context_window_exceeded") { "incomplete" } else { "completed" },
        "incomplete_details": if matches!(stop, "max_tokens" | "refusal" | "model_context_window_exceeded") { incomplete_details } else { Value::Null },
        "refusal": if stop == "refusal" {
            data.get("stop_details").filter(|v| py_truthy(v)).cloned().unwrap_or_else(|| json!({"type": "refusal"}))
        } else { Value::Null },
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn recorder() -> (Arc<Mutex<Vec<(String, Value)>>>, impl FnMut(&str, &Value) -> Result<()>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        (
            seen,
            move |kind: &str, data: &Value| {
                seen2.lock().unwrap().push((kind.to_string(), data.clone()));
                Ok(())
            },
        )
    }

    fn kinds(seen: &Arc<Mutex<Vec<(String, Value)>>>) -> Vec<String> {
        seen.lock().unwrap().iter().map(|(k, _)| k.clone()).collect()
    }

    #[test]
    fn responses_stream_events_reach_listener_before_assembly() {
        let text = "\
event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Hello \"}\n\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"world\"}\n\nevent: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"m1\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Hello world\"}]}}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"model\":\"fake\",\"usage\":{\"input_tokens\":3,\"output_tokens\":2}}}\n\n";
        let (seen, mut rec) = recorder();
        let response = parse_stream(ProviderKind::Responses, text, &mut rec).unwrap();
        assert_eq!(
            kinds(&seen),
            ["response.output_text.delta", "response.output_text.delta", "response.output_item.done", "response.completed"]
        );
        let (_, _, reply) = digest(ProviderKind::Responses, &response, true);
        assert_eq!(reply, "Hello world");
    }

    #[test]
    fn chat_stream_synthesizes_response_events_and_reasoning() {
        let text = "\
data: {\"model\":\"fake\",\"choices\":[{\"delta\":{\"reasoning_content\":\"Considering \",\"reasoning_details\":[{\"index\":0,\"type\":\"reasoning.text\",\"text\":\"Considering \"}]},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{\"reasoning_content\":\"this.\",\"reasoning_details\":[{\"index\":0,\"type\":\"reasoning.text\",\"text\":\"this.\"}]},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"Answer\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"ba\",\"arguments\":\"{\\\"comm\"}}]},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"sh\",\"arguments\":\"and\\\":\\\"echo hi\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n";
        let (seen, mut rec) = recorder();
        let response = parse_stream(ProviderKind::Chat, text, &mut rec).unwrap();
        assert_eq!(
            kinds(&seen),
            [
                "response.reasoning_summary_part.added",
                "response.reasoning_summary_text.delta",
                "response.reasoning_summary_text.delta",
                "response.output_text.delta",
                "response.reasoning_summary_part.done",
                "response.output_item.done",
                "response.completed",
            ]
        );
        let (kept, calls, reply) = digest(ProviderKind::Chat, &response, true);
        assert_eq!(reply, "Answer");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].call_id.as_deref(), Some("call_1"));
        assert_eq!(calls[0].name.as_deref(), Some("bash"));
        assert!(calls[0].arguments.contains("echo hi"), "{}", calls[0].arguments);
        assert_eq!(kept[0]["reasoning_content"], json!("Considering this."));
        assert_eq!(kept[0]["reasoning_details"][0]["text"], json!("Considering this."));
        // The kept items go back out with the reasoning and the call on one assistant message.
        let messages = chat_messages(&kept);
        let assistant = messages.iter().find(|m| m.get("role").and_then(Value::as_str) == Some("assistant")).unwrap();
        assert_eq!(assistant["reasoning_content"], json!("Considering this."));
        assert_eq!(assistant["tool_calls"][0]["id"], json!("call_1"));
    }

    #[test]
    fn anthropic_stream_relays_thinking_and_text_events() {
        let text = "\
event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Hmm\"}}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi\"}}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        let (seen, mut rec) = recorder();
        let response = parse_stream(ProviderKind::Anthropic, text, &mut rec).unwrap();
        assert_eq!(
            kinds(&seen),
            [
                "response.reasoning_summary_part.added",
                "response.reasoning_summary_text.delta",
                "response.reasoning_summary_part.done",
                "response.output_text.delta",
                "response.output_item.done",
                "response.completed",
            ]
        );
        let (_, _, reply) = digest(ProviderKind::Anthropic, &response, true);
        assert_eq!(reply, "Hi");
    }

    #[test]
    fn listener_error_aborts_the_stream() {
        let text = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"x\"}\n\n";
        let mut fail = |_: &str, _: &Value| -> Result<()> { Err(anyhow::anyhow!("stop")) };
        let err = parse_stream(ProviderKind::Responses, text, &mut fail).unwrap_err();
        assert!(err.to_string().contains("stop"), "{err}");
    }

    #[test]
    fn digest_chat_reads_normalized_output() {
        let response = json!({
            "output": [
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Done"}], "reasoning_content": "thought"},
                {"type": "function_call", "call_id": "c1", "name": "bash", "arguments": "{\"command\":\"echo hi\"}"},
            ],
            "status": "completed",
        });
        let (kept, calls, reply) = digest(ProviderKind::Chat, &response, true);
        assert_eq!(reply, "Done");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].call_id.as_deref(), Some("c1"));
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0]["reasoning_content"], json!("thought"));
        assert_eq!(kept[1]["type"], json!("function_call"));
    }

    #[test]
    fn chat_normalized_refusal_from_message_and_content_filter() {
        let refused = chat_normalized(json!({
            "choices": [{"message": {"role": "assistant", "content": null, "refusal": "I can't help with that."}, "finish_reason": "stop"}],
            "usage": {}, "model": "fake",
        }));
        assert_eq!(refused["refusal"], json!({"type": "refusal"}));
        let filtered = chat_normalized(json!({
            "choices": [{"message": {"role": "assistant", "content": ""}, "finish_reason": "content_filter"}],
            "usage": {}, "model": "fake",
        }));
        assert_eq!(filtered["refusal"], json!({"type": "refusal"}));
        let plain = chat_normalized(json!({
            "choices": [{"message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
            "usage": {}, "model": "fake",
        }));
        assert_eq!(plain["refusal"], Value::Null);
    }

    #[test]
    fn chat_stream_refusal_delta_marks_the_response() {
        let text = "\
data: {\"model\":\"fake\",\"choices\":[{\"delta\":{\"refusal\":\"I can't \"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{\"refusal\":\"help with that.\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let (_, mut rec) = recorder();
        let response = parse_stream(ProviderKind::Chat, text, &mut rec).unwrap();
        assert_eq!(response["refusal"], json!({"type": "refusal"}));
    }

    #[test]
    fn anthropic_normalized_refusal_carries_stop_details() {
        let with_details = anthropic_normalized(json!({
            "content": [{"type": "text", "text": "refused"}],
            "model": "fake",
            "stop_reason": "refusal",
            "stop_details": {"type": "refusal", "category": "bioweapons"},
            "usage": {"input_tokens": 3, "output_tokens": 1},
        }));
        assert_eq!(with_details["refusal"], json!({"type": "refusal", "category": "bioweapons"}));
        assert_eq!(
            with_details["incomplete_details"],
            json!({"reason": "refusal", "stop_details": {"type": "refusal", "category": "bioweapons"}})
        );
        assert_eq!(with_details["status"], json!("completed"));
        let bare = anthropic_normalized(json!({
            "content": [], "model": "fake", "stop_reason": "refusal", "usage": {},
        }));
        assert_eq!(bare["refusal"], json!({"type": "refusal"}));
        assert_eq!(bare["incomplete_details"], json!({"reason": "refusal"}));
        let plain = anthropic_normalized(json!({
            "content": [{"type": "text", "text": "hi"}], "model": "fake", "stop_reason": "end_turn", "usage": {},
        }));
        assert_eq!(plain["refusal"], Value::Null);
        assert_eq!(plain["incomplete_details"], Value::Null);
    }
}

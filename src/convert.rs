//! Cross-provider transcript conversion (upstream `runtime/providers.py` switching section).
//!
//! Converts `transcript.json` items between the Responses, Anthropic Messages, and Chat Completions
//! formats, so a session can switch APIs mid-session (`/model`). Earlier reasoning is left out
//! (it only verifies for the model that wrote it).

use crate::export::py_json_dumps;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

const RESPONSES: &str = "openai-responses";
const ANTHROPIC: &str = "anthropic";
const CHAT: &str = "openai-chat";

pub const FORMAT_NAMES: &[(&str, &str)] = &[
    (RESPONSES, "OpenAI Responses"),
    (ANTHROPIC, "Anthropic Messages"),
    (CHAT, "Chat Completions"),
];

const _OTHER_URL_IMAGE: &str = "[harness] an image that was not inline data was left out when the transcript changed format";

/// Anthropic rejects tool_use IDs outside `^[a-zA-Z0-9_-]{1,64}$`.
fn anthropic_tool_id_regex() -> regex::Regex {
    regex::Regex::new(r"^[a-zA-Z0-9_-]{1,64}$").unwrap()
}

fn data_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("data:")?;
    let (media, data) = rest.split_once(";base64,")?;
    Some((media.to_string(), data.to_string()))
}

/// Sanitize a tool call ID for the Anthropic Messages API.
///
/// Anthropic requires IDs matching `^[a-zA-Z0-9_-]{1,64}$`. Responses IDs may contain `|` or
/// exceed 64 chars. This returns a sanitized ID, caching the mapping so round-trips are stable.
fn anthropic_id(raw: &str, mapping: &mut HashMap<String, String>) -> String {
    let s = raw.to_string();
    if let Some(cached) = mapping.get(&s) {
        return cached.clone();
    }
    let re = anthropic_tool_id_regex();
    if re.is_match(&s) && !mapping.values().any(|v| v == &s) {
        mapping.insert(s.clone(), s.clone());
        return s;
    }
    let stem: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .take(48)
        .collect::<String>()
        .trim_end_matches('_')
        .to_string();
    let stem: &str = if stem.is_empty() { "call" } else { &stem };
    let hash = Sha256::digest(s.as_bytes());
    let hex: String = hash.iter().take(6).map(|b| format!("{:02x}", b)).collect();
    let cand = format!("{}_{}", stem, &hex[..12]);
    let cand = cand.chars().take(64).collect::<String>();
    mapping.insert(s, cand.clone());
    cand
}

/// Extract plain text from content (string or array of parts).
fn plain(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        _ => content
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(|p| {
                p.get("type")
                    .and_then(Value::as_str)
                    .and_then(|t| {
                        if matches!(t, "text" | "input_text" | "output_text") {
                            p.get("text").and_then(Value::as_str).map(str::to_string)
                        } else {
                            None
                        }
                    })
            })
            .collect::<Vec<_>>()
            .join(""),
    }
}

/// Convert Responses-style content blocks to Anthropic Messages blocks.
fn anthropic_parts(content: &Value) -> Vec<Value> {
    if let Some(s) = content.as_str() {
        return if s.is_empty() {
            vec![]
        } else {
            vec![json!({"type": "text", "text": s})]
        };
    }
    let blocks = content.as_array().cloned().unwrap_or_default();
    let mut out = Vec::new();
    for p in blocks {
        let t = p.get("type").and_then(Value::as_str);
        match t {
            Some("input_text") | Some("output_text") | Some("text") => {
                if let Some(text) = p.get("text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    out.push(json!({"type": "text", "text": text}));
                }
            }
            Some("refusal") => {
                if let Some(refusal) = p.get("refusal").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    out.push(json!({"type": "text", "text": refusal}));
                }
            }
            Some("input_image") | Some("image_url") => {
                let raw_url = p.get("image_url");
                let url = raw_url
                    .and_then(|r| {
                        if r.is_object() {
                            r.get("url").and_then(Value::as_str)
                        } else {
                            r.as_str()
                        }
                    })
                    .unwrap_or("");
                match data_url(url) {
                    Some((media, data)) => out.push(json!({"type": "image", "source": {"type": "base64", "media_type": media, "data": data}})),
                    None => out.push(json!({"type": "text", "text": _OTHER_URL_IMAGE})),
                }
            }
            _ => {}
        }
    }
    out
}

/// Convert Anthropic/Chat blocks to Responses input items.
fn responses_parts(blocks: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for b in blocks {
        let t = b.get("type").and_then(Value::as_str);
        match t {
            Some("text") | Some("input_text") | Some("output_text") => {
                if let Some(text) = b.get("text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    out.push(json!({"type": "input_text", "text": text}));
                }
            }
            Some("image") => {
                let src = b.get("source").and_then(Value::as_object).cloned().unwrap_or_default();
                if src.get("type").and_then(Value::as_str) == Some("base64") {
                    let media = src.get("media_type").and_then(Value::as_str).unwrap_or("");
                    let data = src.get("data").and_then(Value::as_str).unwrap_or("");
                    out.push(json!({"type": "input_image", "image_url": format!("data:{media};base64,{data}")}));
                } else {
                    out.push(json!({"type": "input_text", "text": _OTHER_URL_IMAGE}));
                }
            }
            Some("image_url") => {
                let raw_url = b.get("image_url");
                let url = raw_url
                    .and_then(|r| {
                        if r.is_object() {
                            r.get("url").and_then(Value::as_str)
                        } else {
                            r.as_str()
                        }
                    })
                    .unwrap_or("");
                if !url.is_empty() {
                    out.push(json!({"type": "input_image", "image_url": url}));
                }
            }
            Some("input_image") => {
                if let Some(url) = b.get("image_url").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    out.push(json!({"type": "input_image", "image_url": url}));
                }
            }
            _ => {}
        }
    }
    out
}

/// Convert a Responses transcript to Anthropic Messages API format.
///
/// Encrypted reasoning only works for the model that wrote it, so it is left out.
/// Calls and their outputs become tool_use / tool_result blocks with valid IDs.
pub fn to_anthropic(items: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut id_map: HashMap<String, String> = HashMap::new();

    for it in items {
        let t = it.get("type").and_then(Value::as_str);
        let role = it.get("role").and_then(Value::as_str);
        match t {
            Some("function_call") => {
                let call_id = it.get("call_id").and_then(Value::as_str).unwrap_or("");
                let name = it.get("name").cloned().unwrap_or(Value::Null);
                let arguments = it.get("arguments").and_then(Value::as_str).unwrap_or("{}");
                let inp: Value = serde_json::from_str(arguments).unwrap_or(json!({}));
                let id = anthropic_id(call_id, &mut id_map);
                let block = json!({"type": "tool_use", "id": id, "name": name, "input": if inp.is_object() { inp } else { json!({}) }});
                if let Some(last) = out
                    .last_mut()
                    .filter(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
                {
                    if let Some(content) = last.get_mut("content").and_then(Value::as_array_mut) {
                        content.push(block);
                    }
                } else {
                    out.push(json!({"role": "assistant", "content": [block]}));
                }
            }
            Some("function_call_output") => {
                let call_id = it.get("call_id").and_then(Value::as_str).unwrap_or("");
                let o = it.get("output").unwrap_or(&Value::Null);
                let content = if let Some(s) = o.as_str() {
                    json!(s)
                } else {
                    let parts = anthropic_parts(o);
                    if parts.is_empty() { json!("") } else { Value::Array(parts) }
                };
                let id = anthropic_id(call_id, &mut id_map);
                let block = json!({"type": "tool_result", "tool_use_id": id, "content": content});
                out.push(json!({"role": "user", "content": [block]}));
            }
            Some("reasoning") => continue,
            _ => match role {
                Some("developer") | Some("system") => {
                    let text = plain(it.get("content").unwrap_or(&Value::Null));
                    out.push(json!({"role": "system", "content": text}));
                }
                Some("user") | Some("assistant") => {
                    let blocks = anthropic_parts(it.get("content").unwrap_or(&Value::Null));
                    if !blocks.is_empty() {
                        let target_role = role.unwrap_or("user");
                        if target_role == "assistant"
                            && out
                                .last()
                                .filter(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
                                .is_some()
                        {
                            let last = out.last_mut().unwrap();
                            if let Some(content) = last.get_mut("content").and_then(Value::as_array_mut) {
                                content.extend(blocks);
                            }
                        } else {
                            out.push(json!({"role": target_role, "content": blocks}));
                        }
                    }
                }
                _ => {}
            },
        }
    }
    out
}

/// Convert an Anthropic Messages transcript to Responses format.
///
/// Thinking blocks only verify for the model that wrote them, so they are left out.
/// An image inside a tool result follows the output as a user message.
pub fn to_responses(items: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for it in items {
        let role = it.get("role").and_then(Value::as_str);
        let c = it.get("content").unwrap_or(&Value::Null);
        if role == Some("system") {
            let text = plain(c);
            out.push(json!({"type": "message", "role": "developer", "content": [{"type": "input_text", "text": text}]}));
            continue;
        }
        let blocks: Vec<Value> = if let Some(s) = c.as_str() {
            vec![json!({"type": "text", "text": s})]
        } else {
            c.as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|b| b.is_object())
                .collect()
        };
        match role {
            Some("assistant") => {
                let mut texts: Vec<Value> = Vec::new();
                for b in &blocks {
                    if b.get("type").and_then(Value::as_str) == Some("text")
                        && b.get("text").and_then(Value::as_str).map(|s| !s.is_empty()).unwrap_or(false)
                    {
                        texts.push(json!({"type": "output_text", "text": b.get("text").unwrap()}));
                    } else if b.get("type").and_then(Value::as_str) == Some("tool_use") {
                        if !texts.is_empty() {
                            out.push(json!({"type": "message", "role": "assistant", "content": texts}));
                            texts = Vec::new();
                        }
                        let call_id = b.get("id").cloned().unwrap_or(Value::Null);
                        let name = b.get("name").cloned().unwrap_or(Value::Null);
                        let input = b.get("input").cloned().unwrap_or(json!({}));
                        let arguments = py_json_dumps(&input);
                        out.push(json!({"type": "function_call", "call_id": call_id, "name": name, "arguments": arguments}));
                    }
                }
                if !texts.is_empty() {
                    out.push(json!({"type": "message", "role": "assistant", "content": texts}));
                }
            }
            Some("user") => {
                let mut parts: Vec<Value> = Vec::new();
                for b in &blocks {
                    if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                        let rc = b.get("content").unwrap_or(&Value::Null);
                        let sub = if rc.is_array() {
                            responses_parts(rc.as_array().unwrap())
                        } else {
                            Vec::new()
                        };
                        let text = if rc.is_array() { plain(rc) } else { rc.as_str().unwrap_or("").to_string() };
                        let call_id = b.get("tool_use_id").cloned().unwrap_or(Value::Null);
                        out.push(json!({"type": "function_call_output", "call_id": call_id, "output": text}));
                        let images: Vec<Value> = sub
                            .iter()
                            .filter(|p| p.get("type").and_then(Value::as_str) == Some("input_image"))
                            .cloned()
                            .collect();
                        if !images.is_empty() {
                            out.push(json!({"type": "message", "role": "user", "content": images}));
                        }
                    } else {
                        parts.extend(responses_parts(&[b.clone()]));
                    }
                }
                if !parts.is_empty() {
                    out.push(json!({"type": "message", "role": "user", "content": parts}));
                }
            }
            _ => {}
        }
    }
    out
}

/// Convert a list of Responses-style parts (as produced by `responses_parts`) to Chat Completions message format.
///
/// Mirrors upstream `Chat.user(_responses_parts(c))`.
fn chat_user_parts(parts: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for p in parts {
        let t = p.get("type").and_then(Value::as_str);
        match t {
            Some("input_text") => {
                if let Some(text) = p.get("text").and_then(Value::as_str) {
                    out.push(json!({"type": "text", "text": text}));
                }
            }
            Some("input_image") => {
                if let Some(url) = p.get("image_url").and_then(Value::as_str) {
                    out.push(json!({"type": "image_url", "image_url": {"url": url}}));
                }
            }
            _ => {}
        }
    }
    out
}

/// Convert a Responses transcript to Chat Completions format.
///
/// Encrypted reasoning is dropped.
pub fn responses_to_chat(items: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for it in items {
        let t = it.get("type").and_then(Value::as_str);
        let role = it.get("role").and_then(Value::as_str);
        if t == Some("reasoning") {
            continue;
        }
        if t == Some("function_call") {
            let call_id = it.get("call_id").cloned().unwrap_or(Value::Null);
            let name = it.get("name").cloned().unwrap_or(Value::Null);
            let arguments = it.get("arguments").cloned().unwrap_or(json!("{}"));
            let call = json!({"id": call_id, "type": "function", "function": {"name": name, "arguments": arguments}});
            let can_merge = out.last().map(|m| {
                m.get("role").and_then(Value::as_str) == Some("assistant")
                    && !m.get("tool_calls").map(|v| v.is_array() && !v.as_array().unwrap().is_empty()).unwrap_or(false)
            }).unwrap_or(false);
            if can_merge {
                let last = out.last_mut().unwrap();
                last.as_object_mut().unwrap().entry("tool_calls").or_insert_with(|| json!([])).as_array_mut().unwrap().push(call);
            } else {
                out.push(json!({"role": "assistant", "content": "", "tool_calls": [call]}));
            }
            continue;
        }
        if t == Some("function_call_output") {
            let call_id = it.get("call_id").cloned().unwrap_or(Value::Null);
            let o = it.get("output").unwrap_or(&Value::Null);
            let content: Value = if let Some(s) = o.as_str() {
                json!(s)
            } else {
                Value::String(plain(o))
            };
            out.push(json!({"role": "tool", "tool_call_id": call_id, "content": content}));
            continue;
        }
        match role {
            Some("developer") | Some("system") => {
                let text = plain(it.get("content").unwrap_or(&Value::Null));
                out.push(json!({"role": "user", "content": text}));
            }
            Some("user") => {
                let c = it.get("content").unwrap_or(&Value::Null);
                if let Some(s) = c.as_str() {
                    out.push(json!({"role": "user", "content": s}));
                } else {
                    out.push(json!({"role": "user", "content": chat_user_parts(&responses_parts(c.as_array().cloned().unwrap_or_default().as_slice()))}));
                }
            }
            Some("assistant") => {
                let text = plain(it.get("content").unwrap_or(&Value::Null));
                if !text.is_empty() {
                    let can_merge = out.last().map(|m| {
                        m.get("role").and_then(Value::as_str) == Some("assistant")
                            && !m.get("tool_calls").map(|v| v.is_array() && !v.as_array().cloned().unwrap_or_default().is_empty()).unwrap_or(false)
                    }).unwrap_or(false);
                    if can_merge {
                        let last = out.last_mut().unwrap();
                        let old = last.get("content").and_then(Value::as_str).unwrap_or("").to_string();
                        last["content"] = json!(format!("{old}{text}"));
                    } else {
                        out.push(json!({"role": "assistant", "content": text}));
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Convert a Chat Completions transcript to Responses format.
///
/// Vendor-specific reasoning fields are left out.
pub fn chat_to_responses(items: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for it in items {
        let role = it.get("role").and_then(Value::as_str);
        let c = it.get("content").unwrap_or(&Value::Null);
        if role == Some("system") || role == Some("developer") {
            let text = plain(c);
            out.push(json!({"type": "message", "role": "developer", "content": [{"type": "input_text", "text": text}]}));
        } else if role == Some("user") {
            let parts: Vec<Value> = if let Some(s) = c.as_str() {
                vec![json!({"type": "input_text", "text": s})]
            } else {
                responses_parts(c.as_array().cloned().unwrap_or_default().as_slice())
            };
            if !parts.is_empty() {
                out.push(json!({"type": "message", "role": "user", "content": parts}));
            }
        } else if role == Some("assistant") {
            let text = plain(c);
            if !text.is_empty() {
                out.push(json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]}));
            }
            if let Some(tcs) = it.get("tool_calls").and_then(Value::as_array) {
                for tc in tcs {
                    let fn_ = tc.get("function").and_then(Value::as_object).cloned().unwrap_or_default();
                    let call_id = tc.get("id").cloned().unwrap_or(Value::Null);
                    let name = fn_.get("name").cloned().unwrap_or(Value::Null);
                    let arguments = fn_.get("arguments").cloned().unwrap_or(json!("{}"));
                    let arguments = arguments.as_str().unwrap_or("{}").to_string();
                    out.push(json!({"type": "function_call", "call_id": call_id, "name": name, "arguments": arguments}));
                }
            }
        } else if role == Some("tool") {
            let call_id = it.get("tool_call_id").cloned().unwrap_or(Value::Null);
            let content: Value = if let Some(s) = c.as_str() {
                json!(s)
            } else {
                Value::String(plain(c))
            };
            out.push(json!({"type": "function_call_output", "call_id": call_id, "output": content}));
        }
    }
    out
}

fn valid_provider(name: &str) -> bool {
    matches!(name, RESPONSES | ANTHROPIC | CHAT)
}

/// Convert *items* from *src* provider format to *dst* provider format.
///
/// Returns `None` when either *src* or *dst` is unknown. Uses Responses as the intermediate
/// canonical format (mirrors upstream `providers.convert`).
pub fn convert(items: &[Value], src: &str, dst: &str) -> Option<Vec<Value>> {
    if src == dst && valid_provider(src) {
        return Some(items.to_vec());
    }
    let to_resp: Box<dyn Fn(&[Value]) -> Vec<Value>> = match src {
        RESPONSES => Box::new(|x| x.to_vec()),
        ANTHROPIC => Box::new(to_responses),
        CHAT => Box::new(chat_to_responses),
        _ => return None,
    };
    let from_resp: Box<dyn Fn(&[Value]) -> Vec<Value>> = match dst {
        RESPONSES => Box::new(|x| x.to_vec()),
        ANTHROPIC => Box::new(to_anthropic),
        CHAT => Box::new(responses_to_chat),
        _ => return None,
    };
    Some(from_resp(&to_resp(items)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn thinking(text: &str, sig: &str) -> Value {
        json!({"type": "thinking", "thinking": text, "signature": sig})
    }

    #[test]
    fn transcripts_convert_between_responses_and_messages() {
        let img = "data:image/png;base64,QUJD";
        let responses = vec![
            json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "look"}, {"type": "input_image", "image_url": img}]}),
            json!({"type": "reasoning", "id": "rs_1", "encrypted_content": "enc", "summary": []}),
            json!({"type": "message", "role": "assistant", "id": "msg_1", "content": [{"type": "output_text", "text": "Checking."}]}),
            json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "bash", "arguments": "{\"command\": \"ls\"}"}),
            json!({"type": "function_call_output", "call_id": "call_1", "output": "a.txt\n[exit 0, 0.0s]"}),
            json!({"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "[harness] turn 1"}]}),
        ];

        let claude = to_anthropic(&responses);
        assert_eq!(claude, vec![
            json!({"role": "user", "content": [
                {"type": "text", "text": "look"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "QUJD"}}
            ]}),
            json!({"role": "assistant", "content": [
                {"type": "text", "text": "Checking."},
                {"type": "tool_use", "id": "call_1", "name": "bash", "input": {"command": "ls"}}
            ]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_1", "content": "a.txt\n[exit 0, 0.0s]"}
            ]}),
            json!({"role": "system", "content": "[harness] turn 1"}),
        ]);

        let mut claude_with_thinking = claude.clone();
        claude_with_thinking[1]["content"].as_array_mut().unwrap().insert(0, thinking("hmm", "sig"));
        let back = to_responses(&claude_with_thinking);
        assert_eq!(back, vec![
            json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "look"}, {"type": "input_image", "image_url": img}]}),
            json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Checking."}]}),
            json!({"type": "function_call", "call_id": "call_1", "name": "bash", "arguments": "{\"command\": \"ls\"}"}),
            json!({"type": "function_call_output", "call_id": "call_1", "output": "a.txt\n[exit 0, 0.0s]"}),
            json!({"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "[harness] turn 1"}]}),
        ]);

        let chat = responses_to_chat(&back);
        assert_eq!(chat, vec![
            json!({"role": "user", "content": [{"type": "text", "text": "look"}, {"type": "image_url", "image_url": {"url": img}}]}),
            json!({"role": "assistant", "content": "Checking.", "tool_calls": [
                {"id": "call_1", "type": "function", "function": {"name": "bash", "arguments": "{\"command\": \"ls\"}"}}
            ]}),
            json!({"role": "tool", "tool_call_id": "call_1", "content": "a.txt\n[exit 0, 0.0s]"}),
            json!({"role": "user", "content": "[harness] turn 1"}),
        ]);

        let claude_from_chat = convert(&chat, CHAT, ANTHROPIC).unwrap();
        assert_eq!(claude_from_chat, vec![
            json!({"role": "user", "content": [
                {"type": "text", "text": "look"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "QUJD"}}
            ]}),
            json!({"role": "assistant", "content": [
                {"type": "text", "text": "Checking."},
                {"type": "tool_use", "id": "call_1", "name": "bash", "input": {"command": "ls"}}
            ]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_1", "content": "a.txt\n[exit 0, 0.0s]"}
            ]}),
            json!({"role": "user", "content": [{"type": "text", "text": "[harness] turn 1"}]}),
        ]);

        assert!(convert(&back, RESPONSES, "unknown").is_none());
    }

    #[test]
    fn to_anthropic_sanitizes_tool_call_ids_that_violate_messages_api_pattern() {
        let bad_id = format!("call_abc|item_xyz_{}", "0".repeat(80));
        let items = vec![
            json!({"type": "function_call", "call_id": bad_id.clone(), "name": "bash", "arguments": "{\"command\": \"pwd\"}"}),
            json!({"type": "function_call_output", "call_id": bad_id, "output": "/tmp"}),
        ];
        let claude = to_anthropic(&items);
        let tid = claude[0]["content"][0]["id"].as_str().unwrap();
        assert!(tid.len() <= 64);
        assert!(!tid.contains('|'));
        assert_eq!(claude[1]["content"][0]["tool_use_id"], tid);
    }

    #[test]
    fn convert_identity_when_same_provider() {
        let items = vec![json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}),];
        assert_eq!(convert(&items, RESPONSES, RESPONSES).unwrap(), items);
        assert_eq!(convert(&items, ANTHROPIC, ANTHROPIC).unwrap(), items);
        assert_eq!(convert(&items, CHAT, CHAT).unwrap(), items);
    }

    #[test]
    fn convert_unknown_provider_returns_none() {
        let items = vec![json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}),];
        assert!(convert(&items, "unknown", RESPONSES).is_none());
        assert!(convert(&items, RESPONSES, "unknown").is_none());
    }
}
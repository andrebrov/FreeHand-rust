//! One-turn adapter core for the official Copilot SDK (port of the pure parts of upstream
//! `copilot_bridge.py`): transcript history import, managed-settings policy, the streaming `Turn`
//! accumulator, and the disposable-session options. The SDK session calls themselves (`call` / `login`
//! / `serve` against the Python `copilot` package) stay in the upstream Python adapter process, which
//! the transport spawns with `python -m freehand.copilot_bridge`; there is no Rust Copilot SDK.

use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

/// Upstream `runtime/copilot.py:INSTALL`.
pub const INSTALL: &str =
    "Install Copilot support with Python 3.11+: uv tool install --python 3.12 \"freehand-ai[copilot]\".";

#[derive(Debug, Clone, PartialEq)]
pub struct CopilotError {
    pub message: String,
    pub status: u16,
}

impl CopilotError {
    pub fn new(message: impl Into<String>, status: u16) -> Self {
        Self { message: message.into(), status }
    }
}

impl std::fmt::Display for CopilotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for CopilotError {}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn get_str<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

/// `value or default`-style: the Python `or` chain treats null/false/0/"" as absent.
fn or_zero(value: Option<&Value>) -> Value {
    match value {
        Some(v) if truthy(v) => v.clone(),
        _ => json!(0),
    }
}

fn or_empty_str(value: Option<&Value>) -> String {
    match value {
        Some(v) if truthy(v) => v.as_str().unwrap_or("").to_string(),
        _ => String::new(),
    }
}

/// Import Freehand's current transcript into SDK history events. No tools execute here; the SDK's
/// pending tool calls are returned to Freehand by the caller.
pub fn history(items: &[Value]) -> Result<Vec<Value>, CopilotError> {
    let mut events: Vec<Value> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let role = item.get("role").and_then(Value::as_str).unwrap_or("");
        let raw_content = item.get("content").filter(|c| truthy(c));
        let mut attachments: Vec<Value> = Vec::new();
        let content: Value = match raw_content {
            Some(Value::Array(parts)) => {
                let mut text = String::new();
                for part in parts {
                    match part.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            text.push_str(part.get("text").and_then(Value::as_str).unwrap_or(""));
                        }
                        Some("image_url") => {
                            let url = part
                                .get("image_url")
                                .and_then(|iu| iu.get("url"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if !url.starts_with("data:") || !url.contains(";base64,") {
                                return Err(CopilotError::new(
                                    "Copilot image inputs must be inline data URLs, not remote URLs or paths.",
                                    400,
                                ));
                            }
                            let (head, data) = url.split_once(";base64,").unwrap();
                            attachments.push(json!({
                                "type": "blob",
                                "mimeType": head.get(5..).unwrap_or(""),
                                "data": data,
                                "displayName": "image",
                            }));
                        }
                        _ => {
                            return Err(CopilotError::new(
                                "Unsupported Copilot message content; use text or inline images.",
                                400,
                            ));
                        }
                    }
                }
                Value::String(text)
            }
            Some(other) => other.clone(),
            None => Value::String(String::new()),
        };
        match role {
            "user" => {
                events.push(json!({
                    "type": "user.message",
                    "data": {"content": content, "attachments": attachments},
                }));
            }
            "assistant" => {
                let mut calls: Vec<Value> = Vec::new();
                if let Some(tool_calls) = item.get("tool_calls").and_then(Value::as_array) {
                    for call in tool_calls {
                        let fn_obj = call.get("function");
                        let name = fn_obj.and_then(|f| f.get("name")).cloned().unwrap_or(Value::Null);
                        let arguments_raw = fn_obj
                            .and_then(|f| f.get("arguments"))
                            .filter(|a| truthy(a))
                            .cloned()
                            .unwrap_or_else(|| json!("{}"));
                        let arguments: Value = match arguments_raw {
                            Value::String(s) => serde_json::from_str(&s).map_err(|e| {
                                CopilotError::new(format!("Invalid tool call arguments: {e}"), 400)
                            })?,
                            other => other,
                        };
                        calls.push(json!({
                            "toolCallId": call.get("id").cloned().unwrap_or(Value::Null),
                            "name": name,
                            "arguments": arguments,
                        }));
                    }
                }
                events.push(json!({
                    "type": "assistant.message",
                    "data": {
                        "messageId": format!("freehand-{index}"),
                        "content": content,
                        "toolRequests": calls.clone(),
                    },
                }));
                for call in &calls {
                    events.push(json!({
                        "type": "tool.execution_start",
                        "data": {
                            "toolCallId": call.get("toolCallId").cloned().unwrap_or(Value::Null),
                            "toolName": call.get("name").cloned().unwrap_or(Value::Null),
                            "arguments": call.get("arguments").cloned().unwrap_or(Value::Null),
                        },
                    }));
                }
            }
            "tool" => {
                events.push(json!({
                    "type": "tool.execution_complete",
                    "data": {
                        "toolCallId": item.get("tool_call_id").cloned().unwrap_or(Value::Null),
                        "success": true,
                        "result": {"content": content},
                    },
                }));
            }
            _ => {
                return Err(CopilotError::new(
                    "Unsupported Copilot transcript role; expected user, assistant or tool.",
                    400,
                ));
            }
        }
    }
    Ok(events)
}

const POLICY_MESSAGE: &str = "This Copilot connection has managed settings or unresolved policy. \
Freehand's external tool loop cannot enforce those controls; use an approved Copilot client instead.";

/// Fail closed on any managed/unresolved policy snapshot. `snapshot` is None when the SDK reports
/// nothing (upstream passes the dict or a `.to_dict()` object in its place).
pub fn check_policy(snapshot: Option<&Value>) -> Result<(), CopilotError> {
    let fail = || CopilotError::new(POLICY_MESSAGE, 403);
    let data = match snapshot {
        Some(Value::Object(map)) if !map.is_empty() => map,
        _ => return Err(fail()),
    };
    let fail_closed = match data.get("failClosed") {
        Some(v) => truthy(v),
        None => true,
    };
    if fail_closed
        || data.get("managedKeys").is_some_and(truthy)
        || data.get("bypassPermissionsDisabled").is_some_and(truthy)
        || data.get("policyHelperFailure").is_some_and(truthy)
        || data.get("sandboxEnabledByUndeterminedPolicy").is_some_and(truthy)
    {
        return Err(fail());
    }
    Ok(())
}

/// Streaming accumulator for one SDK turn. `emit` receives the Responses-shaped events Freehand's
/// UI expects; `done` is the asyncio.Event upstream waits on (here a flag).
pub struct Turn {
    emit: Box<dyn FnMut(Value)>,
    pub done: bool,
    pub messages: Vec<Value>,
    pub usage: Option<Value>,
    pub error: Option<CopilotError>,
    pub finish: String,
    pub refusal: bool,
    pub reasoning: bool,
    pub active: bool,
    pub complete: bool,
}

impl Turn {
    pub fn new(emit: impl FnMut(Value) + 'static) -> Self {
        Self {
            emit: Box::new(emit),
            done: false,
            messages: Vec::new(),
            usage: None,
            error: None,
            finish: String::new(),
            refusal: false,
            reasoning: false,
            active: false,
            complete: false,
        }
    }

    pub fn is_done(&self) -> bool {
        self.done
    }

    pub fn event(&mut self, event: &Value) {
        let kind = get_str(event, "type").to_string();
        let data: Value = match event.get("data") {
            Some(v @ Value::Object(_)) => v.clone(),
            _ => json!({}),
        };
        if truthy(event.get("agentId").unwrap_or(&Value::Null)) || truthy(data.get("agentId").unwrap_or(&Value::Null)) {
            return;
        }
        if kind == "assistant.turn_start" {
            self.active = true;
        }
        if kind == "session.managed_settings_resolved" {
            if let Err(exc) = check_policy(Some(&data)) {
                self.error = Some(exc);
                self.done = true;
            }
        }
        if !self.active && kind != "session.error" {
            return;
        }
        match kind.as_str() {
            "assistant.message_delta" => {
                let delta = get_str(&data, "deltaContent").to_string();
                (self.emit)(json!({"event": "response.output_text.delta", "data": {"delta": delta}}));
            }
            "assistant.reasoning_delta" => {
                if !self.reasoning {
                    (self.emit)(json!({"event": "response.reasoning_summary_part.added", "data": {}}));
                    self.reasoning = true;
                }
                let delta = get_str(&data, "deltaContent").to_string();
                (self.emit)(json!({"event": "response.reasoning_summary_text.delta", "data": {"delta": delta}}));
            }
            "assistant.message" => {
                self.messages.push(data.clone());
            }
            "assistant.usage" => {
                self.usage = Some(json!({
                    "input_tokens": or_zero(data.get("inputTokens")),
                    "output_tokens": or_zero(data.get("outputTokens")),
                    "input_tokens_details": {
                        "cached_tokens": or_zero(data.get("cacheReadTokens")),
                        "cache_write_tokens": or_zero(data.get("cacheWriteTokens")),
                    },
                }));
                self.finish = or_empty_str(data.get("finishReason"));
                self.refusal =
                    truthy(data.get("contentFilterTriggered").unwrap_or(&Value::Null)) || self.finish == "content_filter";
            }
            "session.error" => {
                // The deliberate one-turn SDK limit is the handoff to Freehand, not a failed response.
                if get_str(&data, "errorType") == "max_tool_turns" && self.complete {
                    return;
                }
                let status = match data.get("statusCode") {
                    Some(Value::Number(n)) if truthy(&Value::Number(n.clone())) => {
                        n.as_u64().unwrap_or(400) as u16
                    }
                    Some(Value::String(s)) => s.parse().unwrap_or(400),
                    _ => 400,
                };
                // Service exceptions can contain headers, URLs or tokens. Only a fixed explanation crosses.
                self.error = Some(CopilotError::new(
                    "Copilot could not complete the request. Check the selected model, \
                     subscription, organization policies and network.",
                    status,
                ));
                self.done = true;
            }
            "session.idle" => {
                self.done = true;
            }
            _ => {}
        }
        if !self.messages.is_empty() && self.usage.is_some() {
            let last = self.messages.last().unwrap();
            let chunk_index = last.get("chunkIndex").and_then(Value::as_i64).unwrap_or(0);
            let chunk_count = {
                let v = last.get("chunkCount").and_then(Value::as_i64).unwrap_or(0);
                if v == 0 { 1 } else { v }
            };
            if chunk_index + 1 >= chunk_count {
                self.complete = true;
                self.done = true;
            }
        }
    }

    pub fn result(&mut self, model: &str) -> Result<Value, CopilotError> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        if self.refusal {
            return Ok(json!({
                "output": {},
                "usage": self.usage.clone().unwrap_or_else(|| json!({})),
                "status": "completed",
                "model": model,
                "refusal": {"type": "content_filter"},
            }));
        }
        if self.messages.is_empty() {
            return Err(CopilotError::new("Copilot ended the request without an assistant response.", 400));
        }
        let mut calls: Vec<Value> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for message in &self.messages {
            if let Some(requests) = message.get("toolRequests").and_then(Value::as_array) {
                for call in requests {
                    let id = call.get("toolCallId").cloned().unwrap_or(Value::Null);
                    let key = match &id {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    if seen.insert(key) {
                        let arguments = call
                            .get("arguments")
                            .filter(|a| truthy(a))
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        calls.push(json!({
                            "id": id,
                            "type": "function",
                            "function": {
                                "name": call.get("name").cloned().unwrap_or(Value::Null),
                                "arguments": serde_json::to_string(&arguments)
                                    .unwrap_or_else(|_| "{}".to_string()),
                            },
                        }));
                    }
                }
            }
        }
        let mut output = Map::new();
        output.insert("role".to_string(), json!("assistant"));
        let content: String = self
            .messages
            .iter()
            .map(|m| m.get("content").and_then(Value::as_str).unwrap_or(""))
            .collect::<Vec<_>>()
            .join("");
        output.insert("content".to_string(), json!(content));
        if !calls.is_empty() {
            output.insert("tool_calls".to_string(), json!(calls));
        }
        if self.reasoning {
            (self.emit)(json!({"event": "response.reasoning_summary_part.done", "data": {}}));
        }
        (self.emit)(json!({"event": "response.output_item.done", "data": {}}));
        (self.emit)(json!({"event": "response.completed", "data": {}}));
        let incomplete = matches!(self.finish.as_str(), "length" | "max_tokens");
        Ok(json!({
            "output": Value::Object(output),
            "usage": self.usage.clone().unwrap_or_else(|| json!({})),
            "model": model,
            "status": if incomplete { "incomplete" } else { "completed" },
            "incomplete_details": if incomplete {
                json!({"reason": "max_output_tokens"})
            } else {
                Value::Null
            },
        }))
    }
}

/// The disposable session's options. Disable all ambient instruction/tool discovery: the existing
/// Freehand prompt and tool schemas are authoritative.
pub fn options() -> Value {
    json!({
        "enable_config_discovery": false,
        "instructions": {"skip_custom_instructions": true},
        "hooks": {"enable_repository_hooks": false, "enable_host_hooks": false},
        "state": {
            "infinite_sessions": {"enabled": false},
            "memory": {"enabled": false},
            "enable_cross_session_store": false,
            "skip_embedding_retrieval": true,
        },
        "skills": {"enabled": false},
        "execution": {
            "max_tool_turns": 1,
            "autopilot": {"continuation_enabled": false, "max_continues": 0},
        },
        "github": {"fetch_managed_settings": true},
        "events": {"streaming": true},
    })
}

/// Options for the login session: no tool turns, no managed-settings fetch, no available tools (so no
/// extra storage/account decision is ever approved on the person's behalf).
pub fn login_options() -> Value {
    let mut params = options();
    params["execution"]["max_tool_turns"] = json!(0);
    params["github"] = json!({"fetch_managed_settings": false});
    params["tools"] = json!({"available_tools": []});
    params
}

/// The session params for one `call` request: prompt replacement, declaration-only tool definitions,
/// and the reasoning effort when the selected model supports it (`supports_reasoning_effort`: None
/// when the model is unknown to `list_models`, Some(true/false) from its capabilities).
pub fn call_params(request: &Value, supports_reasoning_effort: Option<bool>) -> Value {
    let mut params = options();
    let tools = request.get("tools").and_then(Value::as_array);
    let definitions: Vec<Value> = tools
        .map(|tools| {
            tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.get("name").cloned().unwrap_or(Value::Null),
                        "description": t.get("description").cloned().unwrap_or(Value::Null),
                        "parameters": t.get("parameters").cloned().unwrap_or(Value::Null),
                        "handler": Value::Null,
                        "defer": "never",
                        "overrides_built_in_tool": true,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let available_tools: Vec<Value> = tools
        .map(|tools| {
            tools
                .iter()
                .map(|t| json!(format!("custom:{}", get_str(t, "name"))))
                .collect()
        })
        .unwrap_or_default();
    params["model"] = request.get("model").cloned().unwrap_or(Value::Null);
    params["system_message"] = json!({
        "mode": "replace",
        "content": request.get("prompt").cloned().unwrap_or(Value::Null),
    });
    params["tools"] = json!({
        "definitions": definitions,
        "available_tools": available_tools,
    });
    if let Some(effort) = request.get("effort").filter(|e| truthy(e)) {
        if supports_reasoning_effort == Some(true) {
            params["inference"] = json!({"reasoning_effort": effort.clone()});
        }
    }
    params
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn recorder() -> (Rc<RefCell<Vec<Value>>>, impl FnMut(Value)) {
        let seen = Rc::new(RefCell::new(Vec::new()));
        let seen2 = seen.clone();
        (seen, move |v: Value| seen2.borrow_mut().push(v))
    }

    #[test]
    fn history_preserves_text_tools_images_and_edited_order() {
        let items = json!([
            {"role": "user", "content": [
                {"type": "text", "text": "look"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,aW1hZ2U="}}]},
            {"role": "assistant", "content": "working", "tool_calls": [
                {"id": "call1", "function": {"name": "bash", "arguments": "{\"command\":\"pwd\"}"}}]},
            {"role": "tool", "tool_call_id": "call1", "content": "edited result"},
            {"role": "user", "content": "[harness] unchanged"},
        ]);
        let original = items.clone();
        let events = history(items.as_array().unwrap()).unwrap();
        assert_eq!(items, original, "history must not mutate its input");
        let kinds: Vec<&str> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
        assert_eq!(
            kinds,
            vec!["user.message", "assistant.message", "tool.execution_start", "tool.execution_complete", "user.message"]
        );
        assert_eq!(events[0]["data"]["content"], "look");
        assert_eq!(events[0]["data"]["attachments"][0]["data"], "aW1hZ2U=");
        assert_eq!(events[0]["data"]["attachments"][0]["mimeType"], "image/png");
        assert_eq!(events[1]["data"]["messageId"], "freehand-1");
        assert_eq!(events[1]["data"]["toolRequests"][0]["arguments"], json!({"command": "pwd"}));
        assert_eq!(events[2]["data"]["toolCallId"], "call1");
        assert_eq!(events[2]["data"]["toolName"], "bash");
        assert_eq!(events[3]["data"]["result"]["content"], "edited result");
        assert_eq!(events[3]["data"]["success"], true);
        assert_eq!(
            history(&items.as_array().unwrap()[3..]).unwrap()[0]["data"]["content"],
            "[harness] unchanged"
        );
    }

    #[test]
    fn unsupported_image_url_and_role_and_part_are_errors() {
        let bad_url = json!([{"role": "user", "content": [
            {"type": "image_url", "image_url": {"url": "https://example.com/a.png"}}]}]);
        let err = history(bad_url.as_array().unwrap()).unwrap_err();
        assert!(err.message.contains("inline data URLs"), "{err}");
        assert_eq!(err.status, 400);

        let bad_role = json!([{"role": "system", "content": "x"}]);
        let err = history(bad_role.as_array().unwrap()).unwrap_err();
        assert!(err.message.contains("Unsupported Copilot transcript role"), "{err}");

        let bad_part = json!([{"role": "user", "content": [{"type": "audio"}]}]);
        let err = history(bad_part.as_array().unwrap()).unwrap_err();
        assert!(err.message.contains("Unsupported Copilot message content"), "{err}");
    }

    #[test]
    fn stream_accumulates_tool_calls_and_usage() {
        let (emitted, emit) = recorder();
        let mut turn = Turn::new(emit);
        // imported history events before turn_start are ignored
        turn.event(&json!({"type": "assistant.message", "data": {"content": "old imported answer"}}));
        assert!(turn.messages.is_empty());
        turn.event(&json!({"type": "assistant.turn_start"}));
        turn.event(&json!({"type": "assistant.usage", "data": {"inputTokens": 12, "outputTokens": 3, "cacheReadTokens": 4}}));
        turn.event(&json!({"type": "assistant.reasoning_delta", "data": {"deltaContent": "thinking"}}));
        turn.event(&json!({"type": "assistant.message_delta", "data": {"deltaContent": "hello"}}));
        turn.event(&json!({"type": "assistant.message", "data": {"content": "hello", "chunkIndex": 0, "chunkCount": 2}}));
        assert!(!turn.is_done());
        turn.event(&json!({"type": "assistant.message", "data": {"content": " world", "chunkIndex": 1, "chunkCount": 2,
            "toolRequests": [{"toolCallId": "c", "name": "bash", "arguments": {"command": "pwd"}}]}}));
        assert!(turn.is_done());
        let result = turn.result("test-model").unwrap();
        assert_eq!(result["output"]["content"], "hello world");
        let args: Value = serde_json::from_str(result["output"]["tool_calls"][0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args["command"], "pwd");
        assert_eq!(result["output"]["tool_calls"][0]["id"], "c");
        assert_eq!(result["usage"]["input_tokens"], 12);
        assert_eq!(result["usage"]["input_tokens_details"]["cached_tokens"], 4);
        assert_eq!(result["usage"]["input_tokens_details"]["cache_write_tokens"], 0);
        assert_eq!(result["status"], "completed");
        assert_eq!(result["incomplete_details"], Value::Null);
        let seen = emitted.borrow();
        assert_eq!(seen[0]["event"], "response.reasoning_summary_part.added");
        assert_eq!(seen[1]["event"], "response.reasoning_summary_text.delta");
        assert_eq!(seen[1]["data"]["delta"], "thinking");
        assert_eq!(seen[2]["event"], "response.output_text.delta");
        assert_eq!(seen[2]["data"]["delta"], "hello");
        assert_eq!(seen[seen.len() - 1]["event"], "response.completed");
        assert_eq!(seen[seen.len() - 2]["event"], "response.output_item.done");
        assert_eq!(seen[seen.len() - 3]["event"], "response.reasoning_summary_part.done");
    }

    #[test]
    fn service_errors_are_sanitized() {
        for error_type in ["service", "max_tool_turns"] {
            for response_state in ["absent", "missing_usage", "partial_chunk"] {
                let mut turn = Turn::new(|_| {});
                if response_state != "absent" {
                    turn.event(&json!({"type": "assistant.turn_start"}));
                    if response_state == "partial_chunk" {
                        turn.event(&json!({"type": "assistant.usage", "data": {"inputTokens": 2, "outputTokens": 1}}));
                    }
                    turn.event(&json!({"type": "assistant.message", "data": {
                        "content": "unfinished",
                        "chunkIndex": 0,
                        "chunkCount": if response_state == "partial_chunk" { 2 } else { 1 },
                    }}));
                }
                turn.event(&json!({"type": "session.error", "data": {
                    "message": "Bearer do-not-print", "statusCode": 403, "errorType": error_type}}));
                let err = turn.result("test").unwrap_err();
                assert_eq!(err.status, 403, "{error_type}/{response_state}");
                assert!(!err.message.contains("do-not-print"), "{err}");
                assert!(err.message.contains("could not complete"), "{err}");
            }
        }
    }

    #[test]
    fn completed_max_tool_turns_is_the_handoff_not_an_error() {
        let mut turn = Turn::new(|_| {});
        turn.event(&json!({"type": "assistant.turn_start"}));
        turn.event(&json!({"type": "assistant.usage", "data": {"inputTokens": 1, "outputTokens": 1}}));
        turn.event(&json!({"type": "assistant.message", "data": {"content": "done"}}));
        assert!(turn.is_done() && turn.complete);
        turn.event(&json!({"type": "session.error", "data": {"errorType": "max_tool_turns", "statusCode": 500}}));
        let result = turn.result("m").unwrap();
        assert_eq!(result["output"]["content"], "done");
    }

    #[test]
    fn refusal_does_not_release_tool_calls() {
        let mut turn = Turn::new(|_| {});
        turn.event(&json!({"type": "assistant.turn_start"}));
        turn.event(&json!({"type": "assistant.usage", "data": {"contentFilterTriggered": true}}));
        turn.event(&json!({"type": "assistant.message", "data": {"content": "", "toolRequests": [
            {"toolCallId": "c", "name": "bash", "arguments": {"command": "pwd"}}]}}));
        let result = turn.result("test").unwrap();
        assert_eq!(result["refusal"], json!({"type": "content_filter"}));
        assert_eq!(result["output"], json!({}));
        assert_eq!(result["status"], "completed");
    }

    #[test]
    fn result_without_messages_is_an_error() {
        let mut turn = Turn::new(|_| {});
        turn.event(&json!({"type": "assistant.turn_start"}));
        turn.event(&json!({"type": "session.idle"}));
        let err = turn.result("test").unwrap_err();
        assert!(err.message.contains("without an assistant response"), "{err}");
    }

    #[test]
    fn duplicate_tool_call_ids_are_reported_once() {
        let mut turn = Turn::new(|_| {});
        turn.event(&json!({"type": "assistant.turn_start"}));
        turn.event(&json!({"type": "assistant.usage", "data": {"inputTokens": 1}}));
        for content in ["a", "b"] {
            turn.event(&json!({"type": "assistant.message", "data": {"content": content, "toolRequests": [
                {"toolCallId": "dup", "name": "bash", "arguments": {"command": "pwd"}}]}}));
        }
        let result = turn.result("m").unwrap();
        assert_eq!(result["output"]["tool_calls"].as_array().unwrap().len(), 1);
        assert_eq!(result["output"]["content"], "ab");
    }

    #[test]
    fn length_finish_is_incomplete() {
        let mut turn = Turn::new(|_| {});
        turn.event(&json!({"type": "assistant.turn_start"}));
        turn.event(&json!({"type": "assistant.usage", "data": {"finishReason": "length"}}));
        turn.event(&json!({"type": "assistant.message", "data": {"content": "cut"}}));
        let result = turn.result("m").unwrap();
        assert_eq!(result["status"], "incomplete");
        assert_eq!(result["incomplete_details"], json!({"reason": "max_output_tokens"}));
    }

    #[test]
    fn events_with_agent_id_are_ignored() {
        let mut turn = Turn::new(|_| {});
        turn.event(&json!({"type": "assistant.turn_start", "agentId": "sub"}));
        assert!(!turn.active);
        turn.event(&json!({"type": "assistant.turn_start"}));
        turn.event(&json!({"type": "assistant.message", "agentId": "sub", "data": {"content": "no"}}));
        turn.event(&json!({"type": "assistant.message", "data": {"content": "yes", "agentId": "sub"}}));
        assert!(turn.messages.is_empty());
    }

    #[test]
    fn organization_controls_fail_closed() {
        let bad: Vec<Option<Value>> = vec![
            None,
            Some(json!({})),
            Some(json!({"failClosed": true})),
            Some(json!({"failClosed": false, "managedKeys": ["permissions"]})),
            Some(json!({"failClosed": false, "managedKeys": ["sandbox"]})),
            Some(json!({"failClosed": false, "managedKeys": ["model"]})),
            Some(json!({"failClosed": false, "managedKeys": [], "bypassPermissionsDisabled": true})),
            Some(json!({"failClosed": false, "policyHelperFailure": true})),
            Some(json!({"failClosed": false, "sandboxEnabledByUndeterminedPolicy": true})),
            Some(json!("not-a-dict")),
        ];
        for snapshot in &bad {
            let err = check_policy(snapshot.as_ref()).unwrap_err();
            assert!(err.message.contains("managed settings"), "snapshot={snapshot:?} err={err}");
            assert_eq!(err.status, 403);
        }
        assert!(check_policy(Some(&json!({
            "failClosed": false, "managedKeys": [], "bypassPermissionsDisabled": false}))).is_ok());
        // failClosed missing defaults to fail-closed
        assert!(check_policy(Some(&json!({"managedKeys": []}))).is_err());
    }

    #[test]
    fn policy_change_during_inference_does_not_release_tool_calls() {
        for limit_first in [false, true] {
            let mut turn = Turn::new(|_| {});
            turn.event(&json!({"type": "assistant.turn_start"}));
            turn.event(&json!({"type": "assistant.message", "data": {"toolRequests": [
                {"toolCallId": "c", "name": "bash", "arguments": {"command": "pwd"}}]}}));
            turn.event(&json!({"type": "assistant.usage", "data": {"inputTokens": 2, "outputTokens": 1}}));
            if limit_first {
                turn.event(&json!({"type": "session.error", "data": {"errorType": "max_tool_turns"}}));
            }
            turn.event(&json!({"type": "session.managed_settings_resolved", "data": {
                "failClosed": false, "managedKeys": ["permissions"]}}));
            if !limit_first {
                turn.event(&json!({"type": "session.error", "data": {"errorType": "max_tool_turns"}}));
            }
            assert!(turn.is_done(), "limit_first={limit_first}");
            let err = turn.result("test").unwrap_err();
            assert!(err.message.contains("managed settings"), "limit_first={limit_first}: {err}");
        }
    }

    #[test]
    fn session_options_are_disposable_and_discovery_free() {
        let o = options();
        assert_eq!(o["enable_config_discovery"], false);
        assert_eq!(o["instructions"]["skip_custom_instructions"], true);
        assert_eq!(o["hooks"]["enable_repository_hooks"], false);
        assert_eq!(o["hooks"]["enable_host_hooks"], false);
        assert_eq!(o["state"]["infinite_sessions"]["enabled"], false);
        assert_eq!(o["state"]["memory"]["enabled"], false);
        assert_eq!(o["state"]["enable_cross_session_store"], false);
        assert_eq!(o["state"]["skip_embedding_retrieval"], true);
        assert_eq!(o["skills"]["enabled"], false);
        assert_eq!(o["execution"]["max_tool_turns"], 1);
        assert_eq!(o["execution"]["autopilot"]["continuation_enabled"], false);
        assert_eq!(o["execution"]["autopilot"]["max_continues"], 0);
        assert_eq!(o["github"]["fetch_managed_settings"], true);
        assert_eq!(o["events"]["streaming"], true);

        let login = login_options();
        assert_eq!(login["execution"]["max_tool_turns"], 0);
        assert_eq!(login["github"], json!({"fetch_managed_settings": false}));
        assert_eq!(login["tools"], json!({"available_tools": []}));
    }

    #[test]
    fn call_params_build_declaration_only_tools_and_effort() {
        let request = json!({
            "prompt": "unchanged prompt", "model": "test", "effort": "low",
            "items": [{"role": "user", "content": "hello"}],
            "tools": [{"name": "bash", "description": "unchanged description",
                       "parameters": {"type": "object"}}],
        });
        for (supports, inference) in [
            (None, Value::Null),
            (Some(false), Value::Null),
            (Some(true), json!({"reasoning_effort": "low"})),
        ] {
            let params = call_params(&request, supports);
            assert_eq!(params.get("inference").cloned().unwrap_or(Value::Null), inference, "supports={supports:?}");
            assert_eq!(params["system_message"], json!({"mode": "replace", "content": "unchanged prompt"}));
            assert_eq!(params["model"], "test");
            assert_eq!(params["tools"]["available_tools"], json!(["custom:bash"]));
            let tool = &params["tools"]["definitions"][0];
            assert_eq!(tool["name"], "bash");
            assert_eq!(tool["description"], "unchanged description");
            assert_eq!(tool["parameters"], json!({"type": "object"}));
            assert_eq!(tool["handler"], Value::Null);
            assert_eq!(tool["defer"], "never");
            assert_eq!(tool["overrides_built_in_tool"], true);
            assert_eq!(params["execution"]["max_tool_turns"], 1);
        }
        // no effort requested: no inference block even when supported
        let mut no_effort = request.clone();
        no_effort.as_object_mut().unwrap().remove("effort");
        assert!(call_params(&no_effort, Some(true)).get("inference").is_none());
    }
}

//! Session-as-events helpers from upstream `control.py`: what a turn is doing, output clipping,
//! history reconstruction from the journal, and transcript item summaries. The `Controller` class
//! itself (a session driven by a program: worker thread, listeners, journal watching) is not yet
//! ported; it arrives with the runtime agent harness work.

use std::collections::HashSet;
use std::fmt;
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::export::{self, f64_or_zero, fmt_commas, int_or_zero, py_json_dumps, py_json_dumps_utf8, py_str_value, py_truthy};

pub const OUTPUT_MAX: usize = 20000;
pub const TAIL_EVERY_S: f64 = 0.2;
pub const WATCH_EVERY_S: f64 = 0.5;
pub const IMAGES_MAX: usize = 8;

/// Something the person has to know about before a turn can start; the message is for them,
/// `detail` (what a tool said) for a bug report.
#[derive(Debug, Clone, PartialEq)]
pub struct ControlError {
    pub message: String,
    pub detail: String,
}

impl ControlError {
    pub fn new(message: impl Into<String>) -> Self {
        ControlError { message: message.into(), detail: String::new() }
    }

    pub fn with_detail(message: impl Into<String>, detail: impl Into<String>) -> Self {
        ControlError { message: message.into(), detail: detail.into() }
    }
}

impl fmt::Display for ControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ControlError {}

fn char_len(s: &str) -> usize {
    s.chars().count()
}

fn take_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn tail_chars(s: &str, n: usize) -> String {
    // Python text[-n:] with n == 0 is the whole string.
    if n == 0 {
        return s.to_string();
    }
    let total = char_len(s);
    if n >= total {
        s.to_string()
    } else {
        s.chars().skip(total - n).collect()
    }
}

/// What a turn is at after `event`: thinking, writing, running a command (its first line) or
/// another tool, retrying, compacting; `None` once it ended. Events that say nothing new keep `was`.
///
/// `label` is the description of the turn's latest step, kept while the model thinks between
/// steps, as the conversation's own live line keeps it.
pub fn doing(event: &Value, was: Option<&Value>) -> Option<Value> {
    let label: Option<Value> = was
        .and_then(|w| w.get("label"))
        .filter(|v| py_truthy(v))
        .cloned();

    let thinking = |label: &Option<Value>| -> Option<Value> {
        let mut out = Map::new();
        out.insert("kind".to_string(), json!("thinking"));
        if let Some(l) = label {
            out.insert("label".to_string(), l.clone());
        }
        Some(Value::Object(out))
    };

    match event.get("type").and_then(Value::as_str) {
        Some("model_call") | Some("tool_end") | Some("retry_end") => thinking(&label),
        Some("reasoning") => {
            let was_thinking = was
                .and_then(|w| w.get("kind"))
                .and_then(Value::as_str)
                == Some("thinking");
            if was_thinking {
                was.cloned()
            } else {
                thinking(&label)
            }
        }
        Some("text") => {
            let was_writing = was
                .and_then(|w| w.get("kind"))
                .and_then(Value::as_str)
                == Some("writing");
            if was_writing {
                was.cloned()
            } else {
                let mut out = Map::new();
                out.insert("kind".to_string(), json!("writing"));
                if let Some(l) = &label {
                    out.insert("label".to_string(), l.clone());
                }
                Some(Value::Object(out))
            }
        }
        Some("tool_start") => {
            let empty = Map::new();
            let args = event.get("args").and_then(Value::as_object).unwrap_or(&empty);
            let description = match args.get("description") {
                Some(Value::String(s)) => {
                    let joined = s.split_whitespace().collect::<Vec<_>>().join(" ");
                    take_chars(&joined, 120)
                }
                _ => String::new(),
            };
            let command = match args.get("command") {
                Some(v) if py_truthy(v) => py_str_value(v),
                _ => String::new(),
            };
            let line = if !description.is_empty() {
                description.clone()
            } else {
                command
                    .lines()
                    .map(|ln| ln.trim())
                    .find(|ln| !ln.is_empty())
                    .unwrap_or("")
                    .to_string()
            };
            let mut lbl = label;
            if !description.is_empty() {
                lbl = Some(json!(description));
            }
            let mut out = Map::new();
            if event.get("name").and_then(Value::as_str) == Some("bash") {
                out.insert("kind".to_string(), json!("command"));
                out.insert("text".to_string(), json!(take_chars(&line, 160)));
            } else {
                out.insert("kind".to_string(), json!("tool"));
                let name = match event.get("name") {
                    Some(v) if py_truthy(v) => py_str_value(v),
                    _ => String::new(),
                };
                out.insert("text".to_string(), json!(name));
            }
            if let Some(l) = lbl {
                out.insert("label".to_string(), l);
            }
            Some(Value::Object(out))
        }
        Some("retry") => with_label("retrying", &label),
        Some("compaction_start") => with_label("compacting", &label),
        Some("turn_end") | Some("idle") | Some("interrupt") => None,
        _ => was.cloned(),
    }
}

fn with_label(kind: &str, label: &Option<Value>) -> Option<Value> {
    let mut out = Map::new();
    out.insert("kind".to_string(), json!(kind));
    if let Some(l) = label {
        out.insert("label".to_string(), l.clone());
    }
    Some(Value::Object(out))
}

pub fn clip(text: &str, limit: usize) -> String {
    let len = char_len(text);
    if len <= limit {
        return text.to_string();
    }
    let half = limit / 2;
    format!(
        "{}\n… {} characters …\n{}",
        take_chars(text, half),
        fmt_commas((len - limit) as i64),
        tail_chars(text, half)
    )
}

/// Default-limit `clip`.
pub fn clip_output(text: &str) -> String {
    clip(text, OUTPUT_MAX)
}

pub fn edit_event(data: &Value, you: bool) -> Value {
    if let Some(viewed) = data.get("viewed").filter(|v| py_truthy(v)) {
        let items: Vec<Value> = viewed.as_array().cloned().unwrap_or_default();
        return json!({
            "type": "context_edit",
            "viewed": true,
            "note": crate::ui::viewed_note(&items),
        });
    }
    json!({
        "type": "context_edit",
        "you": you,
        "note": crate::ui::edit_note(data),
        "tokens_before": data.get("tokens_before").cloned().unwrap_or(Value::Null),
        "tokens_after": data.get("tokens_after_est").cloned().unwrap_or(Value::Null),
    })
}

fn get_or_null<'a>(v: &'a Value, key: &str) -> Value {
    v.get(key).cloned().unwrap_or(Value::Null)
}

/// The session so far as the events an interface shows, from its journal. "at" is when each
/// happened, where the journal says: how long a turn took is read from it.
pub fn history(d: &Path) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut asked: i64 = 0;
    // The images sent with each message, stored in order: matched to the messages by when they
    // were sent (a rewound message keeps its images in the folder, so counting the messages
    // shown would go wrong after a rewind).
    let stored: Vec<String> = export::stored_images(d)
        .iter()
        .map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
        .collect();
    let mut stored_at = 0usize;
    let mut pictures: Vec<(Value, Vec<String>)> = Vec::new();
    for ev in export::journal(d) {
        let n_images = int_or_zero(ev.get("images"));
        if ev.get("kind").and_then(Value::as_str) == Some("user") && n_images != 0 {
            let mut names = Vec::new();
            for _ in 0..n_images {
                if let Some(name) = stored.get(stored_at) {
                    names.push(name.clone());
                }
                stored_at += 1;
            }
            pictures.push((ev.get("ts").cloned().unwrap_or(Value::Null), names));
        }
    }
    let pictures_of = |ts: &Value| -> Value {
        for (key, names) in &pictures {
            if key == ts {
                return json!(names);
            }
        }
        json!([])
    };

    for e in export::timeline(d) {
        let k = e.get("kind").and_then(Value::as_str).unwrap_or("");
        match k {
            "user" => {
                let queued = e.get("queued").map(py_truthy).unwrap_or(false);
                let mut entry = Map::new();
                entry.insert("type".to_string(), json!("user"));
                entry.insert("text".to_string(), get_or_null(&e, "text"));
                entry.insert("queued".to_string(), json!(queued));
                entry.insert("images".to_string(), get_or_null(&e, "images"));
                entry.insert("at".to_string(), get_or_null(&e, "ts"));
                let ts = e.get("ts").cloned().unwrap_or(Value::Null);
                entry.insert("pictures".to_string(), pictures_of(&ts));
                if !queued {
                    entry.insert("n".to_string(), json!(asked));
                    asked += 1;
                }
                out.push(Value::Object(entry));
            }
            "shared" => {
                let text = match e.get("text") {
                    Some(Value::String(s)) => clip_output(s),
                    Some(v) => clip_output(&py_str_value(v)),
                    None => clip_output(""),
                };
                out.push(json!({"type": "shared", "text": text}));
            }
            "assistant" => {
                out.push(json!({"type": "assistant", "text": get_or_null(&e, "text"), "at": get_or_null(&e, "ts")}));
            }
            "reasoning" => {
                out.push(json!({"type": "thought", "text": get_or_null(&e, "text"), "at": get_or_null(&e, "ts")}));
            }
            "finish" => {
                out.push(json!({"type": "finish", "summary": get_or_null(&e, "summary"), "at": get_or_null(&e, "ts")}));
            }
            "edit" => {
                let mut data = Map::new();
                for key in ["tokens_before", "tokens_after_est", "before", "after", "viewed", "images_before", "images_after"] {
                    data.insert(key.to_string(), get_or_null(&e, key));
                }
                let you = e.get("you").map(py_truthy).unwrap_or(false);
                out.push(edit_event(&Value::Object(data), you));
            }
            "compaction" | "compaction_failed" => {
                out.push(json!({"type": "compaction", "note": crate::ui::compaction_note(&e)}));
            }
            "interrupt" => {
                if matches!(out.last().and_then(|v| v.get("type")).and_then(Value::as_str), Some("assistant")) {
                    if let Some(last) = out.last_mut() {
                        if let Value::Object(m) = last {
                            m.insert("cut".to_string(), json!(true));
                        }
                    }
                }
                out.push(json!({"type": "interrupt", "at": get_or_null(&e, "ts")}));
            }
            "refusal" => {
                out.push(json!({"type": "turn_end", "status": "stopped_refusal", "summary": ""}));
            }
            "turn_end" => {
                out.push(json!({"type": "turn_end", "status": get_or_null(&e, "status"), "summary": get_or_null(&e, "summary"), "at": get_or_null(&e, "ts")}));
            }
            "changes" => {
                out.push(json!({"type": "changes", "files": get_or_null(&e, "files"), "commit": get_or_null(&e, "commit"), "to": get_or_null(&e, "to")}));
            }
            "bash" | "apply_patch" | "view_image" => {
                let r: Value = match e.get("result") {
                    Some(v) if py_truthy(v) => v.clone(),
                    _ => json!({}),
                };
                let args: Value = match e.get("args") {
                    Some(a) if a.get("_truncated").is_some() => {
                        json!({"command": a.get("_truncated").cloned().unwrap_or(Value::Null)})
                    }
                    Some(a) => a.clone(),
                    None => Value::Null,
                };
                let done = py_truthy(&r);
                let mut entry = Map::new();
                entry.insert("type".to_string(), json!("tool"));
                entry.insert("name".to_string(), json!(k));
                entry.insert("args".to_string(), args);
                entry.insert("done".to_string(), json!(done));
                entry.insert("ok".to_string(), json!(true));
                entry.insert("status".to_string(), json!(""));
                entry.insert("at".to_string(), r.get("ts").cloned().unwrap_or(Value::Null));
                if k == "bash" && done {
                    let took = format!("{:.1}s", f64_or_zero(r.get("duration_s")));
                    let killed = r.get("killed").map(py_truthy).unwrap_or(false);
                    let ok = r.get("exit_code").and_then(Value::as_i64) == Some(0) && !killed;
                    // Python: r.get("exit_code") == 0 — a float 0.0 also equals 0.
                    let ok = ok
                        || (r.get("exit_code").and_then(Value::as_f64) == Some(0.0) && !killed);
                    let output = export::bash_output(&e);
                    let output = output.trim_end_matches('\n');
                    entry.insert("output".to_string(), json!(clip_output(output)));
                    entry.insert("ok".to_string(), json!(ok));
                    let status = if killed {
                        format!("killed after {took}")
                    } else if ok {
                        took.clone()
                    } else {
                        let code = match r.get("exit_code") {
                            Some(v) => py_str_value(v),
                            None => "None".to_string(),
                        };
                        format!("exit {code} · {took}")
                    };
                    entry.insert("status".to_string(), json!(status));
                } else if !done {
                    entry.insert("ok".to_string(), json!(false));
                    let stopped = e.get("stopped").map(py_truthy).unwrap_or(false);
                    entry.insert("status".to_string(), json!(if stopped { "stopped" } else { "no result" }));
                }
                out.push(Value::Object(entry));
            }
            _ => {}
        }
    }
    out
}

fn first_truthy_str<'a>(values: &[Option<&'a Value>]) -> String {
    for v in values {
        if let Some(v) = v {
            if py_truthy(v) {
                return py_str_value(v);
            }
        }
    }
    String::new()
}

/// One item of the transcript for the context view: what it is, how big, and how it starts. The
/// three APIs keep different shapes; this reads all of them.
pub fn item_summary(item: &Value) -> Value {
    let size = char_len(&py_json_dumps_utf8(item));
    let mut kind = "note";
    let mut texts: Vec<String> = Vec::new();
    if let Value::Object(map) = item {
        let role = map.get("role");
        let typ = map.get("type");
        let content = map.get("content");
        let blocks: Vec<Value> = match content {
            Some(Value::Array(a)) => a.clone(),
            _ => Vec::new(),
        };
        let mut types: HashSet<String> = HashSet::new();
        for b in &blocks {
            if let Value::Object(bm) = b {
                if let Some(t) = bm.get("type").and_then(Value::as_str) {
                    types.insert(t.to_string());
                }
            }
        }
        let typ_s = typ.and_then(Value::as_str);
        let role_s = role.and_then(Value::as_str);
        let has_tool_calls = map.get("tool_calls").map(py_truthy).unwrap_or(false);
        if typ_s == Some("reasoning")
            || ((types.contains("thinking") || types.contains("redacted_thinking"))
                && !types.contains("text")
                && !types.contains("tool_use"))
        {
            kind = "reasoning";
        } else if typ_s == Some("function_call")
            || (role_s == Some("assistant") && (has_tool_calls || types.contains("tool_use")))
        {
            kind = "call";
        } else if typ_s == Some("function_call_output")
            || role_s == Some("tool")
            || types.contains("tool_result")
        {
            kind = "result";
        } else if role_s == Some("user") {
            kind = "user";
        } else if role_s == Some("assistant") {
            kind = "assistant";
        }
        if let Some(Value::String(s)) = content {
            texts.push(s.clone());
        }
        for b in &blocks {
            if let Value::Object(bm) = b {
                let input_command = bm
                    .get("input")
                    .filter(|v| py_truthy(v))
                    .and_then(|v| v.get("command"));
                texts.push(first_truthy_str(&[bm.get("text"), bm.get("content"), input_command]));
            }
        }
        texts.push(match map.get("output") {
            Some(v) if py_truthy(v) => py_str_value(v),
            _ => String::new(),
        });
        if let Some(Value::Array(parts)) = map.get("summary").filter(|v| py_truthy(v)) {
            for part in parts {
                if let Value::Object(pm) = part {
                    texts.push(match pm.get("text") {
                        Some(v) if py_truthy(v) => py_str_value(v),
                        _ => String::new(),
                    });
                }
            }
        }
        if typ_s == Some("function_call") {
            let arguments = map.get("arguments");
            let parsed: Option<Value> = match arguments {
                Some(v) if py_truthy(v) => match v {
                    Value::String(s) => serde_json::from_str(s).ok(),
                    _ => None,
                },
                _ => serde_json::from_str::<Value>("{}").ok(),
            };
            let text = match &parsed {
                Some(p) => match p.get("command") {
                    Some(v) if py_truthy(v) => py_str_value(v),
                    _ => match arguments {
                        Some(v) => py_str_value(v),
                        None => "None".to_string(),
                    },
                },
                None => match arguments {
                    Some(v) => py_str_value(v),
                    None => "None".to_string(),
                },
            };
            texts.push(text);
        }
        if let Some(Value::Array(calls)) = map.get("tool_calls").filter(|v| py_truthy(v)) {
            for call in calls {
                let args = call
                    .get("function")
                    .filter(|v| py_truthy(v))
                    .and_then(|f| f.get("arguments"));
                texts.push(match args {
                    Some(v) if py_truthy(v) => py_str_value(v),
                    _ => String::new(),
                });
            }
        }
    }
    let images = if size < 5_000_000 {
        let dumped = py_json_dumps(item);
        dumped.matches("\"input_image\"").count() + dumped.matches("\"image\"").count()
    } else {
        0
    };
    let joined = texts.iter().filter(|t| !t.is_empty()).cloned().collect::<Vec<_>>().join(" ");
    let preview = take_chars(&joined.split_whitespace().collect::<Vec<_>>().join(" "), 160);
    if kind == "user" && preview.starts_with("[harness]") {
        kind = "note";
    }
    json!({"kind": kind, "chars": size, "preview": preview, "images": images})
}

pub use crate::ui::said_item;

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn write_journal(dir: &Path, entries: &[Value]) {
        let log = dir.join("log");
        std::fs::create_dir_all(&log).unwrap();
        let mut f = std::fs::File::create(log.join("journal.jsonl")).unwrap();
        for e in entries {
            writeln!(f, "{}", py_json_dumps(e)).unwrap();
        }
    }

    #[test]
    fn doing_tracks_thinking_writing_tools_and_end() {
        assert_eq!(doing(&json!({"type": "model_call"}), None), Some(json!({"kind": "thinking"})));
        let thinking = json!({"kind": "thinking", "label": "step one"});
        assert_eq!(doing(&json!({"type": "reasoning"}), Some(&thinking)), Some(thinking.clone()));
        assert_eq!(
            doing(&json!({"type": "text"}), Some(&json!({"kind": "thinking", "label": "step one"}))),
            Some(json!({"kind": "writing", "label": "step one"}))
        );
        assert_eq!(
            doing(&json!({"type": "tool_start", "name": "bash", "args": {"command": "  ls -la\nsecond"}}), None),
            Some(json!({"kind": "command", "text": "ls -la"}))
        );
        assert_eq!(
            doing(&json!({"type": "tool_start", "name": "web_search", "args": {"description": "  look   it up  "}}), None),
            Some(json!({"kind": "tool", "text": "web_search", "label": "look it up"}))
        );
        assert_eq!(doing(&json!({"type": "turn_end"}), Some(&thinking)), None);
        assert_eq!(doing(&json!({"type": "mystery"}), Some(&thinking)), Some(thinking.clone()));
    }

    #[test]
    fn clip_keeps_short_and_summarises_long() {
        assert_eq!(clip("short", 10), "short");
        let long = "a".repeat(30);
        assert_eq!(clip(&long, 10), "aaaaa\n… 20 characters …\naaaaa");
        let with_commas = "b".repeat(2500);
        assert!(clip(&with_commas, 10).contains("… 2,490 characters …"));
        // Python text[-0:] is the whole string when limit is 0
        assert_eq!(clip("abcdef", 0), "\n… 6 characters …\nabcdef");
    }

    #[test]
    fn history_rebuilds_user_assistant_tools_and_interrupt() {
        let dir = tempfile::tempdir().unwrap();
        write_journal(dir.path(), &[
            json!({"kind": "user", "text": "hi there", "ts": 1}),
            json!({"kind": "assistant", "text": "hello", "ts": 2}),
            json!({"kind": "interrupt", "ts": 5}),
            json!({"kind": "tool_call", "tool": "bash", "args": "{\"command\": \"echo x\"}", "ts": 3}),
            json!({"kind": "tool_result", "tool": "bash", "exit_code": 0, "output": "", "duration_s": 0.4, "ts": 4}),
        ]);
        let hist = history(dir.path());
        assert_eq!(hist[0], json!({"type": "user", "text": "hi there", "queued": false, "images": 0, "at": 1, "pictures": [], "n": 0}));
        assert_eq!(hist[1]["type"], "assistant");
        assert_eq!(hist[1]["cut"], true, "interrupt cuts the partial assistant text");
        let tool = hist.iter().find(|e| e["type"] == "tool").expect("tool entry");
        assert_eq!(tool["name"], "bash");
        assert_eq!(tool["done"], true);
        assert_eq!(tool["ok"], true);
        assert_eq!(tool["status"], "0.4s");
        assert_eq!(hist[2], json!({"type": "interrupt", "at": 5}));
    }

    #[test]
    fn item_summary_classifies_and_previews() {
        let user = item_summary(&json!({"role": "user", "content": [{"type": "text", "text": "hello   wide world"}]}));
        assert_eq!(user["kind"], "user");
        assert_eq!(user["preview"], "hello wide world");
        let harness = item_summary(&json!({"role": "user", "content": "[harness] instructions"}));
        assert_eq!(harness["kind"], "note", "harness preamble is a note, not a user message");
        let call = item_summary(&json!({"type": "function_call", "name": "bash", "arguments": "{\"command\": \"ls\"}"}));
        assert_eq!(call["kind"], "call");
        assert_eq!(call["preview"], "ls", "command parsed out of the arguments JSON");
        let img = item_summary(&json!({"role": "user", "content": [{"type": "input_image", "image": "x"}]}));
        assert_eq!(img["images"], 2, "both input_image and image markers counted");
    }
}

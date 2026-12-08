//! A session's history from its journal, for the resume replay and the HTML export (port of
//! upstream `export.py`).
//!
//! The journal records everything that happened, including what the model later cut from its
//! own context. Attached images are stored in the session's `images/` directory in the order
//! they were sent; each user entry says how many it carried.

use base64::Engine;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const MAX_OUTPUT_LINES: usize = 400;
pub const OLD_TEXT_CUT: usize = 4000;

/// Python truthiness for JSON values.
pub fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python `str(value)`: None→"None", bools→True/False, numbers via their JSON spelling
/// (2.0 stays "2.0"), strings as-is.
pub fn py_str_value(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => py_json_dumps(other),
    }
}

/// Python `str(x)` where `x` comes from `dict.get(key, default)`: a missing key gives the
/// default; a present null is still "None".
pub fn py_str_or(v: Option<&Value>, default: &str) -> String {
    match v {
        None => default.to_string(),
        Some(value) => py_str_value(value),
    }
}

/// Python `str(x or "")`.
fn py_str_or_empty(v: Option<&Value>) -> String {
    match v {
        Some(value) if py_truthy(value) => py_str_value(value),
        _ => String::new(),
    }
}

/// Python `int(x or 0)` for the JSON shapes the journal holds.
pub fn int_or_zero(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64),
        Some(Value::String(s)) => s.trim().parse::<f64>().map(|f| f as i64).unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => 0,
    }
}

pub(crate) fn f64_or_zero(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// Python `len(str)` counts code points, not UTF-8 bytes.
fn char_len(s: &str) -> usize {
    s.chars().count()
}

fn take_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Python `json.dumps(value)` with defaults: `ensure_ascii=True`, `", "`/`": "` separators,
/// insertion-order keys. Needed so recovered old-journal keys match byte for byte.
pub fn py_json_dumps(value: &Value) -> String {
    let mut out = String::new();
    dump_into(value, &mut out, true);
    out
}

/// Python `json.dumps(value, ensure_ascii=False)` with default separators.
pub fn py_json_dumps_utf8(value: &Value) -> String {
    let mut out = String::new();
    dump_into(value, &mut out, false);
    out
}

fn dump_into(value: &Value, out: &mut String, ascii: bool) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => dump_string(s, out, ascii),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                dump_into(item, out, ascii);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                dump_string(k, out, ascii);
                out.push_str(": ");
                dump_into(v, out, ascii);
            }
            out.push('}');
        }
    }
}

fn dump_string(s: &str, out: &mut String, ascii: bool) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if !ascii && (c as u32) >= 0x20 => out.push(c),
            c if (' '..='~').contains(&c) => out.push(c),
            c if (c as u32) < 0x10000 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => {
                let n = c as u32 - 0x10000;
                out.push_str(&format!("\\u{:04x}\\u{:04x}", 0xd800 + (n >> 10), 0xdc00 + (n & 0x3ff)));
            }
        }
    }
    out.push('"');
}

/// `html.escape(s)` with the default `quote=True`.
pub fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(c),
        }
    }
    out
}

/// The journal entries of a session directory, oldest first. Unparseable lines are skipped;
/// a missing journal is an empty history.
pub fn journal(d: &Path) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(d.join("log").join("journal.jsonl")) else {
        return Vec::new();
    };
    text.lines().filter_map(|line| serde_json::from_str(line).ok()).collect()
}

/// A tool call's arguments from the journal. Before 0.1 the journal kept only the first 3000
/// characters of their JSON (with non-ASCII escaped, so a few hundred characters of Chinese);
/// such a call is found whole in transcript.json when it is still there (`known`), otherwise
/// its first string value is read as far as it goes ("_partial").
pub fn tool_args(raw: &str, known: &Map<String, Value>) -> Value {
    let source = if raw.is_empty() { "{}" } else { raw };
    match serde_json::from_str::<Value>(source) {
        Ok(v) => return if v.is_object() { v } else { json!({}) },
        Err(_) => {}
    }
    if let Some(found) = known.get(raw) {
        return found.clone();
    }
    if let Some((key, body)) = partial_string_arg(raw) {
        let body_chars: Vec<char> = body.chars().collect();
        let n = body_chars.len();
        for cut in 0..8usize {
            // Python's body[:len(body) - cut], including the wrap for cut > len.
            let keep = if cut <= n { n - cut } else { (2 * n).saturating_sub(cut) };
            let candidate: String = body_chars[..keep].iter().collect();
            if let Ok(Value::String(s)) = serde_json::from_str::<Value>(&format!("\"{candidate}\"")) {
                let mut out = Map::new();
                out.insert(key, json!(s));
                out.insert("_partial".to_string(), json!(true));
                return Value::Object(out);
            }
        }
    }
    json!({"_truncated": raw})
}

/// `\{"(\w+)": "` at the start of the (cut) JSON: the first key and the body after the quote.
fn partial_string_arg(raw: &str) -> Option<(String, String)> {
    let rest = raw.strip_prefix("{\"")?;
    let key_end = rest.find(|c: char| !(c.is_alphanumeric() || c == '_'))?;
    let key = &rest[..key_end];
    if key.is_empty() {
        return None;
    }
    let body = rest[key_end..].strip_prefix("\": \"")?;
    Some((key.to_string(), body.to_string()))
}

/// A message as the person wrote it: without the project context Freehand put before the first
/// one (only there; a "</context>" inside a pasted text stays).
pub fn user_text(text: &str) -> String {
    let text = if let Some(rest) = text.strip_prefix("<context>") {
        match rest.split_once("</context>") {
            Some((_, after)) => after,
            None => "",
        }
    } else {
        text
    };
    text.trim().to_string()
}

/// Tool calls and replies still in transcript.json, keyed the way the old journal cut them,
/// to restore them.
pub fn known_calls(d: &Path) -> Map<String, Value> {
    let Ok(text) = std::fs::read_to_string(d.join("transcript.json")) else {
        return Map::new();
    };
    let Ok(data) = serde_json::from_str::<Value>(&text) else {
        return Map::new();
    };
    let items: Vec<Value> = match &data {
        Value::Object(map) => match map.get("items") {
            Some(Value::Array(a)) => a.clone(),
            _ => Vec::new(),
        },
        Value::Array(a) => a.clone(),
        _ => Vec::new(),
    };
    let mut out = Map::new();
    for item in &items {
        if item.get("role").and_then(Value::as_str) == Some("assistant") {
            if let Some(content) = item.get("content").and_then(Value::as_array) {
                let text: String = content.iter()
                    .filter(|c| c.is_object())
                    .map(|c| py_str_or_empty(c.get("text")))
                    .collect();
                if char_len(&text) > OLD_TEXT_CUT {
                    out.insert(format!("text:{}", take_chars(&text, OLD_TEXT_CUT)), json!(text));
                }
            }
        }
        if let Some(arguments) = item.get("arguments").and_then(Value::as_str) {
            if let Ok(args) = serde_json::from_str::<Value>(arguments) {
                if args.is_object() {
                    out.insert(take_chars(&py_json_dumps(&args), 3000), args);
                }
            }
        }
    }
    out
}

/// Entries: user, shared, assistant, reasoning, bash, apply_patch, view_image, finish, edit,
/// interrupt, refusal, changes, step, turn_end. A rewind (Esc Esc) takes back everything from
/// the message it went back before.
pub fn timeline(d: &Path) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for e in timeline_raw(d) {
        if e.get("kind").and_then(Value::as_str) != Some("rewind") {
            out.push(e);
            continue;
        }
        let starts: Vec<usize> = out.iter().enumerate()
            .filter(|(_, x)| x.get("kind").and_then(Value::as_str) == Some("user")
                && !x.get("queued").is_some_and(py_truthy))
            .map(|(i, _)| i)
            .collect();
        let n = int_or_zero(e.get("users"));
        let cut = if n >= 0 {
            usize::try_from(n).ok().filter(|&n| n < starts.len()).map(|n| starts[n]).unwrap_or(out.len())
        } else {
            // Python indexes starts[n] from the end for a negative n.
            let idx = starts.len() as i64 + n;
            if idx >= 0 && (idx as usize) < starts.len() {
                starts[idx as usize]
            } else if idx < 0 {
                0
            } else {
                out.len()
            }
        };
        out.truncate(cut);
    }
    out
}

fn timeline_raw(d: &Path) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut pending: Option<Value> = None;
    let known = known_calls(d);
    for ev in journal(d) {
        if !ev.is_object() {
            continue;
        }
        let kind = ev.get("kind").and_then(Value::as_str).unwrap_or("").to_string();
        if matches!(kind.as_str(), "user" | "interrupt" | "assistant" | "rewind") && pending.is_some() {
            // a tool call that never got a result
            let mut p = pending.take().unwrap();
            p["stopped"] = json!(kind == "interrupt");
            out.push(p);
        }
        match kind.as_str() {
            "user" => {
                let text = py_str_or(ev.get("text"), "");
                if ev.get("context_only").is_some_and(py_truthy) {
                    out.push(json!({"kind": "shared", "text": text}));
                } else {
                    out.push(json!({
                        "kind": "user",
                        "text": user_text(&text),
                        "queued": ev.get("queued").is_some_and(py_truthy),
                        "images": int_or_zero(ev.get("images")),
                        "ts": ev.get("ts").cloned().unwrap_or(Value::Null),
                    }));
                }
            }
            "assistant" => {
                let text = py_str_or(ev.get("text"), "");
                let cut = char_len(&text) == OLD_TEXT_CUT;
                let whole = if cut { known.get(&format!("text:{text}")) } else { None };
                out.push(json!({
                    "kind": "assistant",
                    "text": whole.cloned().unwrap_or_else(|| json!(text)),
                    "partial": cut && whole.is_none(),
                    "ts": ev.get("ts").cloned().unwrap_or(Value::Null),
                }));
            }
            "tool_call" => {
                if let Some(p) = pending.take() {
                    out.push(p);
                }
                let args = tool_args(&py_str_or_empty(ev.get("args")), &known);
                if ev.get("tool").and_then(Value::as_str) == Some("finish") {
                    // sessions recorded while the model ended a task with finish
                    out.push(json!({
                        "kind": "finish",
                        "summary": py_str_or(args.get("summary"), ""),
                        "partial": args.get("_partial").is_some_and(py_truthy),
                        "ts": ev.get("ts").cloned().unwrap_or(Value::Null),
                    }));
                } else {
                    pending = Some(json!({
                        "kind": py_str_or(ev.get("tool"), "None"),
                        "args": args,
                        "result": Value::Null,
                    }));
                }
            }
            "tool_result" => {
                let matches_tool = pending.as_ref()
                    .is_some_and(|p| p.get("kind").and_then(Value::as_str) == ev.get("tool").and_then(Value::as_str));
                if matches_tool {
                    let mut p = pending.take().unwrap();
                    p["result"] = ev.clone();
                    out.push(p);
                }
            }
            "transcript_edit" => {
                out.push(json!({
                    "kind": "edit",
                    "you": ev.get("when").and_then(Value::as_str) == Some("between turns"),
                    "before": ev.get("items_before").cloned().unwrap_or(Value::Null),
                    "after": ev.get("items_after").cloned().unwrap_or(Value::Null),
                    "tokens_before": ev.get("tokens_before").cloned().unwrap_or(Value::Null),
                    "tokens_after_est": ev.get("tokens_after_est").cloned().unwrap_or(Value::Null),
                    "images_before": ev.get("images_before").cloned().unwrap_or(Value::Null),
                    "images_after": ev.get("images_after").cloned().unwrap_or(Value::Null),
                    "viewed": ev.get("viewed").cloned().unwrap_or(Value::Null),
                }));
            }
            "compaction" | "compaction_failed" => {
                out.push(json!({
                    "kind": kind,
                    "tokens_before": ev.get("tokens_before").cloned().unwrap_or(Value::Null),
                    "estimated_tokens_after": ev.get("estimated_tokens_after").cloned().unwrap_or(Value::Null),
                    "error": ev.get("error").cloned().unwrap_or(Value::Null),
                    "archive": ev.get("archive").cloned().unwrap_or(Value::Null),
                }));
            }
            "interrupt" => {
                out.push(json!({"kind": "interrupt", "ts": ev.get("ts").cloned().unwrap_or(Value::Null)}));
            }
            "reasoning" => {
                out.push(json!({
                    "kind": "reasoning",
                    "text": py_str_or(ev.get("text"), ""),
                    "ts": ev.get("ts").cloned().unwrap_or(Value::Null),
                }));
            }
            "changes" => {
                // the files a turn changed, as the web interface recorded them
                out.push(json!({
                    "kind": "changes",
                    "files": ev.get("files").filter(|f| py_truthy(f)).cloned().unwrap_or_else(|| json!([])),
                    "commit": ev.get("commit").cloned().unwrap_or(Value::Null),
                    "to": ev.get("to").cloned().unwrap_or(Value::Null),
                }));
            }
            "rewind" => {
                out.push(json!({"kind": "rewind", "users": ev.get("users").cloned().unwrap_or(Value::Null)}));
            }
            "refusal" => {
                out.push(json!({"kind": "refusal", "details": ev.get("details").cloned().unwrap_or(Value::Null)}));
            }
            "turn_end" => {
                out.push(json!({
                    "kind": "turn_end",
                    "status": ev.get("status").cloned().unwrap_or(Value::Null),
                    "summary": ev.get("summary").cloned().unwrap_or_else(|| json!("")),
                    "ts": ev.get("ts").cloned().unwrap_or(Value::Null),
                }));
            }
            "model_call" => {
                out.push(json!({
                    "kind": "step",
                    "model": ev.get("model").cloned().unwrap_or(Value::Null),
                    "input_tokens": ev.get("input_tokens").cloned().unwrap_or(Value::Null),
                    "cached_tokens": ev.get("cached_tokens").cloned().unwrap_or(Value::Null),
                    "output_tokens": ev.get("output_tokens").cloned().unwrap_or(Value::Null),
                }));
            }
            _ => {}
        }
    }
    if let Some(p) = pending {
        out.push(p);
    }
    out
}

/// The command's full output from its output file, without the "$ command" line the file
/// starts with.
pub fn bash_output(entry: &Value) -> String {
    let result = entry.get("result").filter(|r| py_truthy(r));
    let Some(path) = result.and_then(|r| r.get("output")).map(py_str_value) else {
        return String::new();
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return String::new();
    };
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let command = entry.get("args").and_then(|a| a.get("command")).and_then(Value::as_str);
    if let Some(command) = command {
        let prefix = format!("$ {command}\n");
        if let Some(rest) = text.strip_prefix(&prefix) {
            return rest.to_string();
        }
    }
    match text.split_once('\n') {
        Some((_, rest)) => rest.to_string(),
        None => text,
    }
}

/// The session's stored attachment images, in name order.
pub fn stored_images(d: &Path) -> Vec<PathBuf> {
    let folder = d.join("images");
    if !folder.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(&folder) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    paths
}

/// Save an attachment under the next free zero-padded number, so a new attachment never
/// replaces an existing saved image (even after one was removed).
pub fn store_image(d: &Path, data: &[u8]) -> Result<PathBuf, String> {
    let folder = d.join("images");
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let ext = match crate::inputs::image_mime(data) {
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        _ => ".bin",
    };
    let mut number: i64 = std::fs::read_dir(&folder).map_err(|e| e.to_string())?
        .flatten()
        .filter_map(|e| e.path().file_stem().and_then(|s| s.to_str()).map(String::from))
        .filter(|stem| !stem.is_empty() && stem.chars().all(|c| c.is_ascii_digit()))
        .filter_map(|stem| stem.parse::<i64>().ok())
        .max()
        .unwrap_or(0)
        + 1;
    loop {
        let path = folder.join(format!("{number:04}{ext}"));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut stream) => {
                stream.write_all(data).map_err(|e| e.to_string())?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => number += 1,
            Err(e) => return Err(e.to_string()),
        }
    }
}

// ---- HTML -------------------------------------------------------------------------------------------------------- #

pub const CSS: &str = r##"
:root { --bg:#ffffff; --fg:#1f2328; --dim:#6e7781; --card:#f6f8fa; --line:#d8dee4; --accent:#0e8a7e; --ok:#1a7f37;
  --err:#cf222e; --add:#dafbe1; --del:#ffebe9; --code:#eff1f3; --you:#eef6f5; }
@media (prefers-color-scheme: dark) { :root { --bg:#0d1117; --fg:#e6edf3; --dim:#8b949e; --card:#161b22; --line:#30363d;
  --accent:#4fd1c5; --ok:#4eba65; --err:#ff6b6b; --add:#12301d; --del:#3d1a20; --code:#1f242c; --you:#122624; } }
* { box-sizing:border-box; }
body { margin:0; background:var(--bg); color:var(--fg); font:15px/1.6 -apple-system,BlinkMacSystemFont,"Segoe UI",
  Helvetica,Arial,sans-serif; }
main { max-width:880px; margin:0 auto; padding:40px 20px 80px; }
header h1 { font-size:24px; line-height:1.3; margin:0 0 8px; }
.meta { color:var(--dim); font-size:13px; }
.stats { display:flex; flex-wrap:wrap; gap:8px; margin:16px 0 32px; }
.stat { background:var(--card); border:1px solid var(--line); border-radius:8px; padding:6px 12px; font-size:13px; }
.stat b { display:block; font-size:16px; }
.entry { margin:18px 0; }
.you { background:var(--you); border-left:3px solid var(--accent); border-radius:6px; padding:10px 14px;
  white-space:pre-wrap; overflow-wrap:anywhere; }
.label { font-size:12px; color:var(--dim); text-transform:uppercase; letter-spacing:.04em; margin-bottom:4px; }
.reply > :first-child { margin-top:0; } .reply > :last-child { margin-bottom:0; }
.reply pre, pre.out { background:var(--code); border-radius:6px; padding:10px 12px; overflow-x:auto; font-size:13px;
  line-height:1.45; }
code { font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace; font-size:.92em; }
.reply :not(pre) > code { background:var(--code); padding:1px 5px; border-radius:4px; }
.reply table { border-collapse:collapse; } .reply td, .reply th { border:1px solid var(--line); padding:4px 10px; }
details.tool { border:1px solid var(--line); border-radius:8px; background:var(--card); }
details.tool > summary { cursor:pointer; padding:8px 12px; list-style:none; display:flex; gap:8px; align-items:baseline;
  font-size:14px; }
details.tool > summary::-webkit-details-marker { display:none; }
details.tool[open] > summary { border-bottom:1px solid var(--line); }
.dot { color:var(--ok); } .bad .dot { color:var(--err); }
.name { font-weight:600; } .arg { font-family:ui-monospace,Menlo,monospace; font-size:13px; overflow:hidden;
  text-overflow:ellipsis; white-space:nowrap; flex:1; min-width:0; } .side { color:var(--dim); font-size:12px; white-space:nowrap; }
details.tool .body { padding:4px 12px 12px; }
pre.out { margin:8px 0 0; white-space:pre-wrap; overflow-wrap:anywhere; }
.diff { font-family:ui-monospace,Menlo,monospace; font-size:13px; line-height:1.45; overflow-x:auto; margin-top:8px; }
.diff div { white-space:pre; padding:0 8px; } .diff .a { background:var(--add); } .diff .d { background:var(--del); }
.diff .f { color:var(--dim); padding-top:6px; }
.note { color:var(--dim); font-size:13px; text-align:center; margin:22px 0; }
.note::before, .note::after { content:"—"; margin:0 8px; color:var(--line); }
.done { border-left:3px solid var(--ok); padding:2px 14px; }
img.att { max-width:100%; border-radius:6px; border:1px solid var(--line); margin-top:8px; display:block; }
footer { color:var(--dim); font-size:12px; margin-top:48px; text-align:center; }
"##;

/// CommonMark with tables and strikethrough; raw HTML in the source is shown as text
/// (upstream: markdown-it with `html: False`).
fn md_html(text: &str) -> String {
    use pulldown_cmark::{Event, Options, Parser};
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH;
    let events: Vec<Event<'_>> = Parser::new_ext(text, opts)
        .map(|e| match e {
            Event::Html(s) | Event::InlineHtml(s) => Event::Text(s.to_owned().into()),
            other => other,
        })
        .collect();
    let mut out = String::new();
    pulldown_cmark::html::push_html(&mut out, events.into_iter());
    out
}

fn img_tag(path: &Path) -> String {
    let Ok(data) = std::fs::read(path) else {
        return String::new();
    };
    let mime = crate::inputs::image_mime(&data);
    if mime.is_empty() || data.len() > 8_000_000 {
        return String::new();
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    format!(
        "<img class=\"att\" alt=\"{}\" src=\"data:{mime};base64,{}\">",
        html_escape(&name),
        base64::engine::general_purpose::STANDARD.encode(&data)
    )
}

fn tool_tag(cls: &str, name: &str, arg: &str, side: &str, body: &str, open: bool) -> String {
    format!(
        "<details class=\"tool {cls}\"{open_attr}><summary><span class=\"dot\">●</span><span class=\"name\">{}</span><span class=\"arg\">{}</span><span class=\"side\">{}</span></summary><div class=\"body\">{body}</div></details>",
        html_escape(name),
        html_escape(arg),
        html_escape(side),
        open_attr = if open { " open" } else { "" },
    )
}

fn diff_html(patch: &str) -> String {
    let mut rows = String::new();
    for line in patch.lines() {
        if matches!(line, "*** Begin Patch" | "*** End Patch") {
            continue;
        }
        let cls = if line.starts_with("***") || line.starts_with("@@") {
            "f"
        } else if line.starts_with('+') {
            "a"
        } else if line.starts_with('-') {
            "d"
        } else {
            ""
        };
        let escaped = html_escape(line);
        rows.push_str(&format!("<div class=\"{cls}\">{}</div>", if escaped.is_empty() { " ".to_string() } else { escaped }));
    }
    format!("<div class=\"diff\">{rows}</div>")
}

pub(crate) fn fmt_commas(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 { format!("-{out}") } else { out }
}

fn first_truthy<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    match (a, b) {
        (Some(v), _) if py_truthy(v) => Some(v),
        (_, Some(v)) if py_truthy(v) => Some(v),
        _ => None,
    }
}

/// The session's whole history as one self-contained HTML page.
pub fn export_html(d: &Path) -> String {
    let s = crate::session::info(d);
    let meta_map: BTreeMap<String, Value> = s.get("meta").and_then(Value::as_object)
        .map(|o| o.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    let meta_get = |key: &str| meta_map.get(key);
    let cfg: Value = std::fs::read_to_string(d.join("config.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({}));
    let title = match s.get("title").and_then(Value::as_str) {
        Some(t) if !t.is_empty() => t.to_string(),
        _ => d.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
    };
    let mut images = stored_images(d).into_iter();
    let cwd_string = match s.get("cwd").filter(|v| py_truthy(v)) {
        Some(v) => py_str_value(v),
        None => "/".to_string(),
    };
    let cwd = PathBuf::from(&cwd_string);
    let rel = |path: &str| -> String {
        let p = Path::new(path);
        if p.is_absolute() && p.starts_with(&cwd) {
            match p.strip_prefix(&cwd) {
                Ok(r) if r.as_os_str().is_empty() => ".".to_string(),
                Ok(r) => r.to_string_lossy().into_owned(),
                Err(_) => path.to_string(),
            }
        } else {
            path.to_string()
        }
    };

    let mut out: Vec<String> = Vec::new();
    for e in timeline(d) {
        let kind = e.get("kind").and_then(Value::as_str).unwrap_or("");
        match kind {
            "user" => {
                let count = int_or_zero(e.get("images"));
                let mut pics = String::new();
                for _ in 0..count.max(0) {
                    if let Some(p) = images.next() {
                        pics.push_str(&img_tag(&p));
                    }
                }
                let label = if e.get("queued").is_some_and(py_truthy) {
                    "You · sent while the model worked"
                } else {
                    "You"
                };
                let text = e.get("text").and_then(Value::as_str).unwrap_or("");
                out.push(format!(
                    "<div class=\"entry\"><div class=\"label\">{label}</div><div class=\"you\">{}</div>{pics}</div>",
                    html_escape(text)
                ));
            }
            "shared" => {
                let text = e.get("text").and_then(Value::as_str).unwrap_or("");
                out.push(format!(
                    "<div class=\"entry\"><div class=\"label\">You · shared output</div><pre class=\"out\">{}</pre></div>",
                    html_escape(text)
                ));
            }
            "assistant" => {
                let text = e.get("text").and_then(Value::as_str).unwrap_or("");
                out.push(format!("<div class=\"entry reply\">{}</div>", md_html(text)));
            }
            "bash" => {
                let r = e.get("result").and_then(Value::as_object).cloned().unwrap_or_default();
                let args = e.get("args").and_then(Value::as_object).cloned().unwrap_or_default();
                let command = first_truthy(args.get("command"), args.get("_truncated"))
                    .map(py_str_value).unwrap_or_default();
                let killed = r.get("killed").is_some_and(py_truthy);
                let exit_zero = match r.get("exit_code") {
                    Some(Value::Number(n)) => n.as_f64().map(|f| f == 0.0).unwrap_or(false),
                    Some(Value::Bool(false)) => true,
                    _ => false,
                };
                let ok = exit_zero && !killed;
                let side = if r.is_empty() {
                    "interrupted".to_string()
                } else {
                    let mut side = if killed {
                        "killed (timeout)".to_string()
                    } else {
                        format!("exit {}", py_str_or(r.get("exit_code"), "None"))
                    };
                    if let Some(duration) = r.get("duration_s").filter(|v| !v.is_null()) {
                        side += &format!(" · {}s", py_str_value(duration));
                    }
                    side
                };
                let output = bash_output(&e);
                let trimmed = output.trim_end_matches('\n');
                let mut lines: Vec<&str> = trimmed.lines().collect();
                if lines.len() > MAX_OUTPUT_LINES {
                    let half = MAX_OUTPUT_LINES / 2;
                    let cut = lines.len() - MAX_OUTPUT_LINES;
                    let mut kept: Vec<String> = lines[..half].iter().map(|s| s.to_string()).collect();
                    kept.push(format!("… {cut} lines …"));
                    kept.extend(lines[lines.len() - half..].iter().map(|s| s.to_string()));
                    let body_lines = kept.join("\n");
                    let body = format!(
                        "<pre class=\"out\"><code>$ {}</code></pre><pre class=\"out\">{}</pre>",
                        html_escape(&command), html_escape(&body_lines)
                    );
                    lines.clear();
                    out.push(format!(
                        "<div class=\"entry\">{}</div>",
                        tool_tag(if ok { "" } else { "bad" }, "Bash",
                            if command.is_empty() { "" } else { command.lines().next().unwrap_or("") },
                            &side, &body, false)
                    ));
                    continue;
                }
                let body = format!("<pre class=\"out\"><code>$ {}</code></pre>", html_escape(&command))
                    + &if lines.is_empty() {
                        String::new()
                    } else {
                        format!("<pre class=\"out\">{}</pre>", html_escape(&lines.join("\n")))
                    };
                out.push(format!(
                    "<div class=\"entry\">{}</div>",
                    tool_tag(if ok { "" } else { "bad" }, "Bash",
                        if command.is_empty() { "" } else { command.lines().next().unwrap_or("") },
                        &side, &body, false)
                ));
            }
            "apply_patch" => {
                let r = e.get("result").and_then(Value::as_object).cloned().unwrap_or_default();
                let args = e.get("args").and_then(Value::as_object).cloned().unwrap_or_default();
                let patch = first_truthy(args.get("patch"), args.get("_truncated"))
                    .map(py_str_value).unwrap_or_default();
                let files: Vec<String> = match r.get("files").filter(|f| py_truthy(f)) {
                    Some(Value::Array(arr)) => arr.iter().map(py_str_value).collect(),
                    Some(composed) => vec![py_str_value(composed)],
                    None => patch.lines()
                        .filter(|ln| ln.starts_with("*** Update File:") || ln.starts_with("*** Add File:") || ln.starts_with("*** Delete File:"))
                        .map(|ln| ln.split_once(':').map(|(_, rest)| rest.trim().to_string()).unwrap_or_default())
                        .collect(),
                };
                let adds = patch.lines().filter(|ln| ln.starts_with('+')).count();
                let dels = patch.lines().filter(|ln| ln.starts_with('-')).count();
                let ok = !matches!(r.get("ok"), Some(Value::Bool(false)));
                let body = diff_html(&patch)
                    + &if ok { String::new() } else {
                        format!("<pre class=\"out\">{}</pre>", html_escape(&py_str_or(r.get("error"), "")))
                    };
                let shown: Vec<String> = files.iter().map(|f| rel(f)).collect();
                out.push(format!(
                    "<div class=\"entry\">{}</div>",
                    tool_tag(if ok { "" } else { "bad" }, "Edit", &shown.join(", "),
                        &format!("+{adds} −{dels}"), &body, false)
                ));
            }
            "view_image" => {
                let r = e.get("result").and_then(Value::as_object).cloned().unwrap_or_default();
                let args = e.get("args").and_then(Value::as_object).cloned().unwrap_or_default();
                let path_string = first_truthy(r.get("path"), args.get("path"))
                    .map(py_str_value).unwrap_or_default();
                let path = PathBuf::from(&path_string);
                let ok = !matches!(r.get("ok"), Some(Value::Bool(false)));
                out.push(format!(
                    "<div class=\"entry\">{}</div>",
                    tool_tag(if ok { "" } else { "bad" }, "View", &rel(&path_string), "",
                        &if ok { img_tag(&path) } else { String::new() }, false)
                ));
            }
            "finish" => {
                let cut = if e.get("partial").is_some_and(py_truthy) {
                    "<p class=\"note\">… the rest of this reply was not kept in the log</p>"
                } else {
                    ""
                };
                let summary = e.get("summary").and_then(Value::as_str).unwrap_or("");
                out.push(format!("<div class=\"entry done reply\">{}{cut}</div>", md_html(summary)));
            }
            "edit" if e.get("viewed").is_some_and(py_truthy) => {
                let viewed: Vec<Value> = e.get("viewed").and_then(Value::as_array).cloned().unwrap_or_default();
                out.push(format!(
                    "<div class=\"entry\">{}</div>",
                    tool_tag("", "View", &crate::ui::viewed_note(&viewed), "", "", false)
                ));
            }
            "edit" => {
                let who = if e.get("you").is_some_and(py_truthy) {
                    "You edited the context"
                } else {
                    "The model edited its context"
                };
                out.push(format!(
                    "<div class=\"note\">✂ {who}: {}</div>",
                    html_escape(&crate::ui::edit_note(&e))
                ));
            }
            "compaction" | "compaction_failed" => {
                out.push(format!(
                    "<div class=\"note\">{}</div>",
                    html_escape(&crate::ui::compaction_note(&e))
                ));
            }
            "interrupt" => out.push("<div class=\"note\">Interrupted</div>".to_string()),
            "refusal" => out.push("<div class=\"note\">The model declined to continue</div>".to_string()),
            _ => {}
        }
    }

    let stats: Vec<(String, String)> = if !meta_map.is_empty() {
        let inp = int_or_zero(meta_get("input_tokens"));
        let cached = if inp != 0 {
            format!("{:.0}%", 100.0 * int_or_zero(meta_get("cached_tokens")) as f64 / inp as f64)
        } else {
            "–".to_string()
        };
        let cost_known = match meta_get("cost_known") {
            None => true,
            Some(v) => py_truthy(v),
        };
        let cost = if cost_known {
            let prefix = if meta_get("auth").and_then(Value::as_str) == Some("chatgpt") { "≈" } else { "" };
            format!("{prefix}${:.2}", f64_or_zero(meta_get("cost_usd")))
        } else {
            "unknown".to_string()
        };
        vec![
            ("Model calls".to_string(), py_str_or(meta_get("model_calls"), "0")),
            ("Tool calls".to_string(), py_str_or(meta_get("tool_calls"), "0")),
            ("Input tokens".to_string(), fmt_commas(inp)),
            ("Cached".to_string(), cached),
            ("Output tokens".to_string(), fmt_commas(int_or_zero(meta_get("output_tokens")))),
            (if meta_get("auth").and_then(Value::as_str) == Some("chatgpt") {
                "Cost at API prices".to_string()
            } else {
                "Cost".to_string()
            }, cost),
            ("Context edits".to_string(), py_str_or(meta_get("transcript_edits"), "0")),
        ]
    } else {
        Vec::new()
    };
    let started_raw = py_str_or(s.get("created"), "");
    let started: String = take_chars(&started_raw.replace('T', " "), 16);
    let head = format!(
        "<header><h1>{}</h1><div class=\"meta\">{} · {} · {} · started {}</div></header><div class=\"stats\">",
        html_escape(&title),
        html_escape(&py_str_or(cfg.get("model"), "")),
        html_escape(&py_str_or(cfg.get("reasoning_effort"), "")),
        html_escape(&py_str_or(s.get("cwd"), "")),
        html_escape(&started),
    ) + &stats.iter()
        .map(|(k, v)| format!("<div class=\"stat\"><b>{}</b>{}</div>", html_escape(v), html_escape(k)))
        .collect::<String>()
        + "</div>";
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M");
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>{} · Freehand</title><style>{CSS}</style></head><body><main>{head}{}<footer>Exported from Freehand {} on {now} · session {}</footer></main></body></html>\n",
        html_escape(&title),
        out.join("\n"),
        crate::VERSION,
        html_escape(&d.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";

    fn write_journal(dir: &Path, lines: &[Value]) {
        let log = dir.join("log");
        std::fs::create_dir_all(&log).unwrap();
        let text = lines.iter().map(|l| l.to_string()).collect::<Vec<_>>().join("\n") + "\n";
        std::fs::write(log.join("journal.jsonl"), text).unwrap();
    }

    #[test]
    fn saving_after_removal_keeps_every_remaining_attachment() {
        let dir = tempfile::tempdir().unwrap();
        let mut png = |suffix: &[u8]| { let mut v = PNG.to_vec(); v.extend_from_slice(suffix); v };
        let first = store_image(dir.path(), &png(b"first")).unwrap();
        let second = store_image(dir.path(), &png(b"second")).unwrap();
        let third = store_image(dir.path(), &png(b"third")).unwrap();
        std::fs::remove_file(&second).unwrap();
        let newest = store_image(dir.path(), &png(b"newest")).unwrap();
        assert_eq!(std::fs::read(&first).unwrap(), png(b"first"));
        assert_eq!(std::fs::read(&third).unwrap(), png(b"third"));
        assert_eq!(std::fs::read(&newest).unwrap(), png(b"newest"));
        assert_eq!(newest.file_name().unwrap(), "0004.png");
    }

    #[test]
    fn numbering_continues_across_image_formats() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("images");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("0007.jpg"), b"saved jpeg").unwrap();
        std::fs::write(folder.join("notes.txt"), b"ignore me").unwrap();
        let image = store_image(dir.path(), PNG).unwrap();
        assert_eq!(image.file_name().unwrap(), "0008.png");
        assert_eq!(std::fs::read(folder.join("0007.jpg")).unwrap(), b"saved jpeg");
    }

    #[test]
    fn user_text_strips_only_a_leading_context_block() {
        assert_eq!(user_text("<context>ctx</context>\nhello Adventure"), "hello Adventure");
        assert_eq!(user_text("<context>nothing after"), "");
        assert_eq!(user_text("  plain  "), "plain");
        // a "</context>" inside a pasted text stays (upstream replay test)
        let pasted = "这啥\n{\"input\": \"<context>x</context>\\n\\n本机有个项目\"}";
        assert_eq!(user_text(pasted), pasted);
        assert_eq!(user_text("</context>leading closer stays"), "</context>leading closer stays");
    }

    #[test]
    fn tool_args_recovers_valid_known_partial_and_truncated() {
        let known = Map::new();
        assert_eq!(tool_args("{\"a\": 1}", &known), json!({"a": 1}));
        assert_eq!(tool_args("[1, 2]", &known), json!({}));
        assert_eq!(tool_args("", &known), json!({}));
        // partial first string value, cut mid-text
        let raw = "{\"command\": \"echo hello world";
        assert_eq!(tool_args(raw, &known), json!({"command": "echo hello world", "_partial": true}));
        // cut mid-escape: the back-off loop drops the half-written escape
        let raw = "{\"command\": \"echo \\u4e";
        assert_eq!(tool_args(raw, &known), json!({"command": "echo ", "_partial": true}));
        // no recoverable first string
        assert_eq!(tool_args("{\"command\": 12", &known), json!({"_truncated": "{\"command\": 12"}));
        // known whole args win over the cut journal copy
        let mut known2 = Map::new();
        known2.insert("{\"command\": \"echo he".to_string(), json!({"command": "echo hello"}));
        assert_eq!(tool_args("{\"command\": \"echo he", &known2), json!({"command": "echo hello"}));
    }

    #[test]
    fn timeline_restores_cut_finish_from_transcript_and_marks_partial_without_it() {
        let dir = tempfile::tempdir().unwrap();
        let long_reply = "很长的回答。".repeat(400);
        // the old journal's cut: JSON with non-ASCII escaped (ensure_ascii), first 3000 chars
        let escaped: String = long_reply.chars().map(|c| {
            if c.is_ascii() { c.to_string() } else { format!("\\u{:04x}", c as u32) }
        }).collect();
        let cut = take_chars(&format!("{{\"summary\": \"{escaped}\"}}"), 3000);
        write_journal(dir.path(), &[json!({"kind": "tool_call", "tool": "finish", "args": cut, "ts": 0, "turn": 1})]);
        std::fs::write(dir.path().join("transcript.json"), json!({"items": [
            {"type": "function_call", "call_id": "c1", "name": "finish",
             "arguments": py_json_dumps(&json!({"summary": long_reply}))},
        ]}).to_string()).unwrap();
        let entries = timeline(dir.path());
        let finish = entries.iter().find(|e| e["kind"] == "finish").unwrap();
        assert_eq!(finish["summary"], long_reply, "still whole in transcript.json");
        assert_eq!(finish["partial"], false);

        std::fs::write(dir.path().join("transcript.json"), "{\"items\": []}").unwrap();
        let entries = timeline(dir.path());
        let finish = entries.iter().find(|e| e["kind"] == "finish").unwrap();
        assert_eq!(finish["partial"], true, "edited away by the model");
        let summary = finish["summary"].as_str().unwrap();
        assert!(long_reply.starts_with(summary));
        assert!(summary.chars().count() > 400);
    }

    #[test]
    fn timeline_keeps_long_assistant_replies_and_rewinds() {
        let dir = tempfile::tempdir().unwrap();
        let long_reply = "很长的回答。".repeat(400);
        write_journal(dir.path(), &[
            json!({"kind": "user", "text": "<context>ctx</context>first", "ts": 1}),
            json!({"kind": "assistant", "text": long_reply, "ts": 2}),
            json!({"kind": "user", "text": "second", "ts": 3}),
            json!({"kind": "assistant", "text": "two", "ts": 4}),
            json!({"kind": "user", "text": "third", "ts": 5}),
            json!({"kind": "rewind", "users": 1}),
        ]);
        let entries = timeline(dir.path());
        let kinds: Vec<&str> = entries.iter().map(|e| e["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, vec!["user", "assistant"], "rewind to before the 2nd user takes the rest back");
        assert_eq!(entries[0]["text"], "first");
        assert_eq!(entries[1]["text"], long_reply);
    }

    #[test]
    fn timeline_pending_tool_call_stopped_and_matched_results() {
        let dir = tempfile::tempdir().unwrap();
        write_journal(dir.path(), &[
            json!({"kind": "tool_call", "tool": "bash", "args": "{\"command\": \"sleep 1\"}"}),
            json!({"kind": "interrupt", "ts": 7}),
            json!({"kind": "tool_call", "tool": "bash", "args": "{\"command\": \"pwd\"}"}),
            json!({"kind": "tool_result", "tool": "bash", "exit_code": 0}),
            json!({"kind": "tool_call", "tool": "bash", "args": "{\"command\": \"ls\"}"}),
        ]);
        let entries = timeline(dir.path());
        assert_eq!(entries[0]["kind"], "bash");
        assert_eq!(entries[0]["stopped"], true);
        assert_eq!(entries[0]["result"], Value::Null);
        assert_eq!(entries[1]["kind"], "interrupt");
        assert_eq!(entries[2]["result"]["exit_code"], 0);
        assert_eq!(entries[3]["kind"], "bash");
        assert_eq!(entries[3]["result"], Value::Null);
    }

    #[test]
    fn bash_output_strips_the_command_line() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.txt");
        std::fs::write(&out, "$ echo hi\nhello\n").unwrap();
        let entry = json!({"args": {"command": "echo hi"}, "result": {"output": out.to_string_lossy()}});
        assert_eq!(bash_output(&entry), "hello\n");
        let missing = json!({"args": {"command": "x"}, "result": {"output": "/nonexistent/out"}});
        assert_eq!(bash_output(&missing), "");
        let no_command = json!({"args": {}, "result": {"output": out.to_string_lossy()}});
        assert_eq!(bash_output(&no_command), "hello\n", "falls back to dropping the first line");
    }

    #[test]
    fn html_export_has_messages_commands_output_and_images() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("session.json"), json!({
            "title": "What is here", "cwd": "/work/project", "created": "2026-01-02T03:04:05"}).to_string()).unwrap();
        std::fs::write(dir.path().join("config.json"), json!({"model": "m1", "reasoning_effort": "high"}).to_string()).unwrap();
        std::fs::create_dir_all(dir.path().join(".state")).unwrap();
        std::fs::write(dir.path().join(".state").join("meta.json"), json!({
            "model_calls": 2, "tool_calls": 1, "input_tokens": 1234, "cached_tokens": 617,
            "output_tokens": 42, "cost_usd": 0.5, "transcript_edits": 0}).to_string()).unwrap();
        let output = dir.path().join("bash-out.txt");
        std::fs::write(&output, "$ echo from-the-command\nfrom-the-command\n").unwrap();
        store_image(dir.path(), PNG).unwrap();
        write_journal(dir.path(), &[
            json!({"kind": "user", "text": "what is <here>?", "images": 1, "ts": 1}),
            json!({"kind": "assistant", "text": "Let me check.", "ts": 2}),
            json!({"kind": "tool_call", "tool": "bash", "args": "{\"command\": \"echo from-the-command\"}"}),
            json!({"kind": "tool_result", "tool": "bash", "exit_code": 0, "output": output.to_string_lossy(), "duration_s": 0.5}),
            json!({"kind": "compaction", "tokens_before": 120000, "estimated_tokens_after": 9000, "archive": "a.tgz"}),
            json!({"kind": "assistant", "text": "All **good**.", "ts": 3}),
        ]);
        let page = export_html(dir.path());
        assert!(page.starts_with("<!doctype html>"));
        assert!(page.contains("what is &lt;here&gt;?"), "user text escaped");
        assert!(page.contains("Let me check."));
        assert!(page.contains("<strong>good</strong>"), "markdown rendered");
        assert!(page.contains("echo from-the-command"));
        assert!(page.contains("<pre class=\"out\">from-the-command</pre>"), "bash output without the $ line");
        assert!(page.contains("data:image/png;base64,"), "attachment embedded");
        assert!(page.contains("Model calls"), "stats rendered from meta");
        assert!(page.contains("1,234"), "token counts comma-formatted");
        assert!(page.contains("Context compacted: 120,000 → ~9,000 tokens"), "compaction note");
        assert!(page.contains("started 2026-01-02 03:04"));
        assert!(page.contains("m1 · high · /work/project"));
    }

    #[test]
    fn html_export_escapes_raw_html_in_markdown() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("session.json"), json!({"title": "t", "cwd": "/w"}).to_string()).unwrap();
        write_journal(dir.path(), &[json!({"kind": "assistant", "text": "a <script>alert(1)</script> b"})]);
        let page = export_html(dir.path());
        assert!(!page.contains("<script>alert(1)</script>"), "raw html not rendered");
        assert!(page.contains("&lt;script&gt;"));
    }
}

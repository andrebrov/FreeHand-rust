//! Session-as-events helpers from upstream `control.py`: what a turn is doing, output clipping,
//! history reconstruction from the journal, transcript item summaries, and the `Controller`
//! itself (a session driven by a program: worker thread, listeners, journal watching).

use std::collections::VecDeque;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, Weak};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;

use crate::agent::{Agent, CancelState, Observer};
use crate::snapshots::Snapshots;
use crate::suggestions::Suggestions;
use crate::util;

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

// ---- the Controller ----------------------------------------------------------------------------------------------- //

/// Python's round() is half-to-even; used where upstream rounds (elapsed_s, context token shares).
fn py_round(x: f64) -> f64 {
    let t = x.trunc();
    let f = (x - t).abs();
    let step = if x < 0.0 { -1.0 } else { 1.0 };
    if f > 0.5 {
        t + step
    } else if f < 0.5 {
        t
    } else if (t as i64) % 2 == 0 {
        t
    } else {
        t + step
    }
}

fn py_round1(x: f64) -> f64 {
    py_round(x * 10.0) / 10.0
}

fn py_round_i64(x: f64) -> i64 {
    py_round(x) as i64
}

fn uuid_hex() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn wait_flag(flag: &AtomicBool) {
    while !flag.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn expanduser(s: &str) -> String {
    if s == "~" {
        if let Some(h) = std::env::home_dir() {
            return h.display().to_string();
        }
    } else if let Some(rest) = s.strip_prefix("~/") {
        if let Some(h) = std::env::home_dir() {
            return h.join(rest).display().to_string();
        }
    }
    s.to_string()
}

fn resolve_path(p: &Path) -> PathBuf {
    if let Ok(c) = p.canonicalize() {
        return c;
    }
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        use std::path::Component;
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_tree(&from, &to)?;
        } else {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

fn files_listing(done: &[(String, String)]) -> String {
    let names: Vec<&str> = done.iter().take(20).map(|(_, p)| p.as_str()).collect();
    let mut s = names.join(", ");
    if done.len() > 20 {
        s += &format!(" and {} more", done.len() - 20);
    }
    s
}

fn image_b64_of(part: &Value) -> Option<String> {
    if let Some(s) = part.get("image_url").and_then(Value::as_str) {
        if let Some((_, rest)) = s.split_once(',') {
            return Some(rest.to_string());
        }
        return Some(s.to_string());
    }
    if let Some(s) = part.get("image_url").and_then(|v| v.get("url")).and_then(Value::as_str) {
        if let Some((_, rest)) = s.split_once(',') {
            return Some(rest.to_string());
        }
        return Some(s.to_string());
    }
    if let Some(s) = part.get("source").and_then(|v| v.get("data")).and_then(Value::as_str) {
        return Some(s.to_string());
    }
    None
}

#[derive(Default)]
struct Inner {
    listeners: Vec<(u64, Arc<dyn Fn(&Value) + Send + Sync>)>,
    seq: u64,
    buffer: VecDeque<Value>,
    retry: Option<Value>,
    doing: Option<Value>,
    transport_notice: Option<Value>,
    suggestion_turn: Option<String>,
    busy: bool,
    stopping: bool,
    queued: Vec<String>,
    waiting: Vec<Value>,
    deferred: Vec<(String, Vec<(String, Vec<u8>)>)>,
    pending: Map<String, Value>,
    interrupted_event: Option<Value>,
    turn_tools: usize,
    titling: bool,
    asked_at: f64,
    said: String,
    said_at: usize,
    elsewhere: bool,
    elsewhere_since: Option<f64>,
    journal_size: u64,
    closed: bool,
    mcp_names: Option<Vec<String>>,
    mcp_refresh: Option<String>,
    fresh: bool,
    tail: Option<Arc<AtomicBool>>,
    last_snap: Option<Arc<AtomicBool>>,
    shell_cancel: Option<Arc<AtomicBool>>,
    shell_handle: Option<crate::inputs::ShellHandle>,
    shell_running: bool,
}

/// The shared state behind every `Controller` clone/thread. Lock ordering: the agent mutex is
/// never held while the state mutex is taken for long, and the state guard is always dropped
/// before locking the agent (the observer runs on the agent's thread while a turn holds the
/// agent lock, and must still be able to emit).
struct Shared {
    dir: PathBuf,
    cwd: PathBuf,
    agent: Arc<Mutex<Agent>>,
    snaps: Mutex<Snapshots>,
    state: Mutex<Inner>,
    suggestions: Arc<Suggestions>,
    inbox: Arc<Mutex<Vec<(String, Vec<Value>)>>>,
    cancel_state: Arc<CancelState>,
    out_dir: PathBuf,
    state_dir: PathBuf,
    send_lock: Mutex<()>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    cfg_cache: Mutex<Value>,
    state_cache: Mutex<Value>,
    self_weak: Mutex<Option<Weak<Shared>>>,
    messages_lock: Mutex<()>,
}

impl Shared {
    fn arc(&self) -> Option<Arc<Shared>> {
        self.self_weak.lock().unwrap().clone().and_then(|w| w.upgrade())
    }

    fn cfg_value_now(&self) -> Value {
        if let Ok(agent) = self.agent.try_lock() {
            let v = agent.cfg.merged_value();
            *self.cfg_cache.lock().unwrap() = v.clone();
            v
        } else {
            self.cfg_cache.lock().unwrap().clone()
        }
    }

    fn journal_size_now(&self) -> u64 {
        std::fs::metadata(self.dir.join("log/journal.jsonl")).map(|m| m.len()).unwrap_or(0)
    }

    fn mine(&self) {
        let size = self.journal_size_now();
        self.state.lock().unwrap().journal_size = size;
    }

    fn emit(&self, mut event: Value) {
        if event.get("type").and_then(Value::as_str) == Some("turn_end") {
            let status = event.get("status").and_then(Value::as_str).unwrap_or("").to_string();
            let turn_id = if status == "replied" || status == "done" {
                Some(uuid_hex())
            } else {
                None
            };
            self.state.lock().unwrap().suggestion_turn = turn_id.clone();
            let summary = event.get("summary").and_then(Value::as_str).unwrap_or("");
            let _ = crate::session::atomic_write_json(
                &self.dir.join(".state/workbench.json"),
                &json!({
                    "outcome": status,
                    "time": util::now(),
                    "turn_id": turn_id,
                    "summary": take_chars(summary, 300),
                }),
            );
        }
        let listeners: Vec<Arc<dyn Fn(&Value) + Send + Sync>> = {
            let mut st = self.state.lock().unwrap();
            let kind = event.get("type").and_then(Value::as_str).unwrap_or("").to_string();
            match kind.as_str() {
                "retry" => st.retry = Some(event.clone()),
                "model_call" | "text" | "reasoning" | "tool_start" | "retry_end" | "turn_end"
                | "transport_fallback" => st.retry = None,
                _ => {}
            }
            st.doing = doing(&event, st.doing.as_ref());
            if kind == "transport_fallback" {
                st.transport_notice = Some(event.clone());
            } else if kind == "model_call" || kind == "turn_end" {
                st.transport_notice = None;
            }
            st.seq += 1;
            let seq = st.seq;
            if let Some(o) = event.as_object_mut() {
                o.insert("seq".to_string(), json!(seq));
            }
            st.buffer.push_back(event.clone());
            while st.buffer.len() > 500 {
                st.buffer.pop_front();
            }
            st.listeners.iter().map(|(_, l)| l.clone()).collect()
        };
        for listener in listeners {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| listener(&event)));
        }
    }

    fn replay_after(&self, last_seq: i64) -> Option<Vec<Value>> {
        let st = self.state.lock().unwrap();
        if last_seq < 0 || last_seq > st.seq as i64 {
            return None;
        }
        if last_seq as u64 == st.seq {
            return Some(vec![]);
        }
        match st.buffer.front() {
            None => None,
            Some(first) => {
                let first_seq = first.get("seq").and_then(Value::as_i64).unwrap_or(0);
                if first_seq > last_seq + 1 {
                    None
                } else {
                    Some(
                        st.buffer
                            .iter()
                            .filter(|ev| ev.get("seq").and_then(Value::as_i64).unwrap_or(0) > last_seq)
                            .cloned()
                            .collect(),
                    )
                }
            }
        }
    }

    fn subscribe(&self, after: Option<i64>) -> (Option<Vec<Value>>, mpsc::Receiver<Value>, u64, u64) {
        static NEXT_LISTENER: AtomicU64 = AtomicU64::new(1);
        let (tx, rx) = mpsc::channel::<Value>();
        let id = NEXT_LISTENER.fetch_add(1, Ordering::SeqCst);
        let mut st = self.state.lock().unwrap();
        let missed = after.and_then(|last| {
            if last < 0 || last > st.seq as i64 {
                None
            } else if last as u64 == st.seq {
                Some(Vec::new())
            } else {
                match st.buffer.front() {
                    None => None,
                    Some(first) => {
                        let first_seq = first.get("seq").and_then(Value::as_i64).unwrap_or(0);
                        if first_seq > last + 1 {
                            None
                        } else {
                            Some(
                                st.buffer
                                    .iter()
                                    .filter(|ev| ev.get("seq").and_then(Value::as_i64).unwrap_or(0) > last)
                                    .cloned()
                                    .collect(),
                            )
                        }
                    }
                }
            }
        });
        let hello_seq = st.seq;
        st.listeners.push((
            id,
            Arc::new(move |event: &Value| {
                let _ = tx.send(event.clone());
            }) as Arc<dyn Fn(&Value) + Send + Sync>,
        ));
        (missed, rx, hello_seq, id)
    }

    fn account_with(&self, agent: &Agent, cfgv: &Value) -> String {
        let text = crate::ui::plan_text(agent);
        if crate::session::credentials_problem(cfgv).is_none()
            && (text.starts_with("Not signed in") || text.ends_with("no API key"))
        {
            let base = cfgv
                .get("api_base")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("the configured service");
            return format!("Using {base}");
        }
        text.replace("/login, or set", "sign in under Settings, or set")
            .replace("no key: freehand login anthropic", "no key: add one under Settings")
    }

    fn build_state(&self, agent: &Agent, cfgv: &Value, info: &Value) -> Value {
        let (queued, waiting, pending, busy, stopping, retry, transport_notice, elsewhere, elsewhere_since, asked_at, suggestion_turn) = {
            let st = self.state.lock().unwrap();
            (
                st.queued.clone(),
                st.waiting.clone(),
                Value::Object(st.pending.clone()),
                st.busy,
                st.stopping,
                st.retry.clone(),
                st.transport_notice.clone(),
                st.elsewhere,
                st.elsewhere_since,
                st.asked_at,
                st.suggestion_turn.clone(),
            )
        };
        let pending_model = pending
            .as_object()
            .and_then(|p| p.get("model"))
            .and_then(Value::as_str)
            .map(|s| s.to_string());
        let model_for_efforts = pending_model.as_deref().or(Some(agent.cfg.model.as_str()));
        let cfg_str = |key: &str| -> Value {
            match cfgv.get(key) {
                Some(Value::String(s)) if !s.is_empty() => json!(s),
                _ => Value::Null,
            }
        };
        let connection = cfgv
            .get("connection_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "current".to_string());
        let provider = cfgv
            .get("provider")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "openai-responses".to_string());
        let since: Value = if busy {
            json!(asked_at)
        } else if elsewhere {
            elsewhere_since.map(|t| json!(t)).unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        let undo_off = self.snaps.lock().unwrap().disabled.clone();
        json!({
            "id": self.dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            "title": info.get("title").and_then(Value::as_str).unwrap_or(""),
            "cwd": self.cwd.display().to_string(),
            "busy": busy,
            "project": crate::session::project_path(info),
            "stopping": stopping,
            "retry": retry,
            "transport_notice": transport_notice,
            "elsewhere": elsewhere && !busy,
            "pinned": py_truthy(&info.get("pinned").cloned().unwrap_or(Value::Null)),
            "archived": py_truthy(&info.get("archived").cloned().unwrap_or(Value::Null)),
            "model": cfg_str("model"),
            "reasoning_effort": cfg_str("reasoning_effort"),
            "efforts": crate::session::model_efforts(cfgv, model_for_efforts),
            "compaction": cfgv.get("compaction").cloned().unwrap_or(Value::Null),
            "progress_updates": cfgv.get("progress_updates") == Some(&json!(true)),
            "next_question": cfgv.get("next_question") == Some(&json!(true)),
            "suggestion_turn": suggestion_turn,
            "provider": provider,
            "models_scope": crate::ui::models_scope(cfgv),
            "connection": connection,
            "account": self.account_with(agent, cfgv),
            "service": crate::ui::service_text(cfgv, agent.meta.auth.as_deref().unwrap_or("")),
            "context_tokens": agent.meta.last_context_tokens,
            "context_window": agent.cfg.context_window,
            "context_share": crate::ui::context_share(agent),
            "cost": crate::ui::cost_text(agent, false),
            "model_calls": agent.meta.model_calls,
            "since": since,
            "steer": agent.steerable,
            "commands": agent.meta.bash_calls,
            "items": agent.items.len(),
            "undo_off": undo_off,
            "queued": queued,
            "queued_messages": waiting,
            "pending": pending,
        })
    }

    fn state(&self) -> Value {
        if let Ok(agent) = self.agent.try_lock() {
            let cfgv = agent.cfg.merged_value();
            let info = crate::session::info(&self.dir);
            let v = self.build_state(&agent, &cfgv, &info);
            *self.cfg_cache.lock().unwrap() = cfgv;
            *self.state_cache.lock().unwrap() = v.clone();
            v
        } else {
            // Mid-turn: the agent lock is held by the worker, so agent-derived fields come from
            // the last snapshot while everything the state mutex owns stays live.
            let mut v = self.state_cache.lock().unwrap().clone();
            if !v.as_object().is_some_and(|o| !o.is_empty()) {
                let cfgv = self.cfg_cache.lock().unwrap().clone();
                let info = crate::session::info(&self.dir);
                v = json!({
                    "id": self.dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                    "title": info.get("title").and_then(Value::as_str).unwrap_or(""),
                    "cwd": self.cwd.display().to_string(),
                    "project": crate::session::project_path(&info),
                    "provider": cfgv.get("provider").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("openai-responses"),
                    "model": cfgv.get("model").cloned().unwrap_or(Value::Null),
                    "reasoning_effort": cfgv.get("reasoning_effort").cloned().unwrap_or(Value::Null),
                    "context_window": cfgv.get("context_window").cloned().unwrap_or(Value::Null),
                });
            }
            let (busy, stopping, retry, transport_notice, elsewhere, elsewhere_since, asked_at, suggestion_turn, queued, waiting, pending) = {
                let st = self.state.lock().unwrap();
                (
                    st.busy,
                    st.stopping,
                    st.retry.clone(),
                    st.transport_notice.clone(),
                    st.elsewhere,
                    st.elsewhere_since,
                    st.asked_at,
                    st.suggestion_turn.clone(),
                    st.queued.clone(),
                    st.waiting.clone(),
                    Value::Object(st.pending.clone()),
                )
            };
            if let Some(o) = v.as_object_mut() {
                o.insert("busy".to_string(), json!(busy));
                o.insert("stopping".to_string(), json!(stopping));
                o.insert("retry".to_string(), retry.unwrap_or(Value::Null));
                o.insert("transport_notice".to_string(), transport_notice.unwrap_or(Value::Null));
                o.insert("elsewhere".to_string(), json!(elsewhere && !busy));
                o.insert(
                    "since".to_string(),
                    if busy {
                        json!(asked_at)
                    } else if elsewhere {
                        elsewhere_since.map(|t| json!(t)).unwrap_or(Value::Null)
                    } else {
                        Value::Null
                    },
                );
                o.insert("suggestion_turn".to_string(), suggestion_turn.map(|t| json!(t)).unwrap_or(Value::Null));
                o.insert("queued".to_string(), json!(queued));
                o.insert("queued_messages".to_string(), json!(waiting));
                o.insert("pending".to_string(), pending);
            }
            v
        }
    }

    fn invalidate_suggestion(&self, persist: bool) {
        self.suggestions.cancel(None);
        self.state.lock().unwrap().suggestion_turn = None;
        if !persist {
            return;
        }
        let path = self.dir.join(".state/workbench.json");
        if let Ok(Some(marker)) = util::read_json(&path) {
            if let Some(obj) = marker.as_object() {
                let mut cleaned = obj.clone();
                cleaned.remove("turn_id");
                let _ = crate::session::atomic_write_json(&path, &Value::Object(cleaned));
            }
        }
    }

    fn suggest(&self, turn: &str, cancel: bool) -> Value {
        {
            let st = self.state.lock().unwrap();
            if turn.is_empty() || st.suggestion_turn.as_deref() != Some(turn) {
                return json!({"turn": turn, "status": "stale", "text": ""});
            }
            if cancel {
                drop(st);
                self.suggestions.cancel(Some(turn));
                return json!({"turn": turn, "status": "cancelled", "text": ""});
            }
            if st.closed || st.busy || st.elsewhere {
                return json!({"turn": turn, "status": "disabled", "text": ""});
            }
        }
        let cfgv = self.cfg_value_now();
        if cfgv.get("next_question") != Some(&json!(true)) {
            return json!({"turn": turn, "status": "disabled", "text": ""});
        }
        let entries = history(&self.dir);
        self.suggestions.request(turn, &cfgv, &entries)
    }

    fn publish_suggestion(&self, result: Value) {
        let turn = result.get("turn").and_then(Value::as_str).unwrap_or("").to_string();
        let ok = {
            let st = self.state.lock().unwrap();
            !st.closed && !st.busy && st.suggestion_turn.as_deref() == Some(turn.as_str())
        };
        if !ok {
            return;
        }
        if self.cfg_value_now().get("next_question") != Some(&json!(true)) {
            return;
        }
        let mut ev = json!({"type": "suggestion"});
        if let Some(obj) = result.as_object() {
            for (k, v) in obj {
                ev.as_object_mut().unwrap().insert(k.clone(), v.clone());
            }
        }
        self.emit(ev);
    }

    fn locked_elsewhere(&self) -> bool {
        #[cfg(unix)]
        {
            if self.state.lock().unwrap().busy {
                return false;
            }
            let path = self.state_dir.join("session.lock");
            let file = match std::fs::File::open(&path) {
                Ok(f) => f,
                Err(_) => return false,
            };
            use std::os::unix::io::AsRawFd;
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
            if rc == 0 {
                unsafe {
                    libc::flock(file.as_raw_fd(), libc::LOCK_UN);
                }
                false
            } else {
                true
            }
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    fn watch_loop(&self) {
        loop {
            std::thread::sleep(Duration::from_secs_f64(WATCH_EVERY_S));
            let (closed, busy, elsewhere, journal_size) = {
                let st = self.state.lock().unwrap();
                (st.closed, st.busy, st.elsewhere, st.journal_size)
            };
            if closed {
                return;
            }
            if busy {
                continue;
            }
            let size = self.journal_size_now();
            if size == journal_size && !elsewhere {
                continue;
            }
            let was = elsewhere;
            let now = self.locked_elsewhere();
            if size == journal_size && now == was {
                continue;
            }
            {
                let st = self.state.lock().unwrap();
                if st.busy || st.closed {
                    continue;
                }
            }
            let shown = history(&self.dir);
            self.invalidate_suggestion(false);
            let items_empty = if now {
                false
            } else {
                let mut agent = self.agent.lock().unwrap();
                agent.sync();
                agent.items.is_empty()
            };
            let elsewhere_since: Option<f64> = if now {
                let last_at = shown
                    .iter()
                    .rev()
                    .find(|e| {
                        e.get("type").and_then(Value::as_str) == Some("user")
                            && !py_truthy(&e.get("queued").cloned().unwrap_or(Value::Null))
                    })
                    .and_then(|e| e.get("at").and_then(Value::as_f64));
                Some(last_at.unwrap_or_else(util::now))
            } else {
                None
            };
            {
                let mut st = self.state.lock().unwrap();
                if st.busy || st.closed {
                    continue;
                }
                st.journal_size = size;
                st.elsewhere = now;
                if !now {
                    st.fresh = st.fresh && items_empty;
                }
                st.elsewhere_since = elsewhere_since;
            }
            let st_val = self.state();
            self.emit(json!({"type": "external", "state": st_val, "history": shown, "done": was && !now}));
        }
    }
}

impl Shared {
    fn observe(&self, kind: &str, data: &Value) {
        match kind {
            "model_call" => {
                {
                    let mut st = self.state.lock().unwrap();
                    st.said.clear();
                    st.said_at = data.get("items").and_then(Value::as_u64).unwrap_or(0) as usize;
                }
                self.emit(json!({"type": "model_call", "turn": data.get("turn").cloned().unwrap_or(Value::Null)}));
            }
            "stream" => {
                if self.state.lock().unwrap().retry.is_some() {
                    self.emit(json!({"type": "retry_end"}));
                }
                let event = data.get("event").and_then(Value::as_str).unwrap_or("");
                let d = data.get("data").cloned().unwrap_or(Value::Null);
                match event {
                    "response.output_text.delta" => {
                        let delta = d.get("delta").and_then(Value::as_str).unwrap_or("").to_string();
                        self.state.lock().unwrap().said.push_str(&delta);
                        self.emit(json!({"type": "text", "delta": delta}));
                    }
                    "response.reasoning_summary_text.delta" => {
                        self.emit(json!({"type": "reasoning", "delta": d.get("delta").cloned().unwrap_or(Value::Null)}));
                    }
                    "response.output_item.done" | "response.completed"
                    | "response.reasoning_summary_part.done" => {
                        self.emit(json!({"type": "block_end"}));
                    }
                    _ => {}
                }
            }
            "tool_start" => {
                self.state.lock().unwrap().turn_tools += 1;
                let name = data.get("name").cloned().unwrap_or(Value::Null);
                self.emit(json!({"type": "tool_start", "name": name, "args": data.get("args").cloned().unwrap_or(Value::Null)}));
                if data.get("name").and_then(Value::as_str) == Some("bash") {
                    self.follow_output();
                }
            }
            "tool_end" => {
                if let Some(t) = self.state.lock().unwrap().tail.clone() {
                    t.store(true, Ordering::SeqCst);
                }
                let result = data
                    .get("result")
                    .map(|v| crate::export::py_str_value(v))
                    .unwrap_or_default();
                let (output, ok, status) = if data.get("name").and_then(Value::as_str) == Some("bash") {
                    let (o, ok, s) = crate::ui::bash_parts(&result);
                    (o, ok, s)
                } else {
                    (result, true, String::new())
                };
                self.emit(json!({
                    "type": "tool_end",
                    "name": data.get("name").cloned().unwrap_or(Value::Null),
                    "output": clip_output(&output),
                    "ok": ok,
                    "status": status,
                }));
            }
            "compaction_start" => self.emit(json!({"type": "compaction_start"})),
            "compaction" | "compaction_failed" => {
                let st_val = self.state();
                self.emit(json!({"type": "compaction", "note": crate::ui::compaction_note(data), "state": st_val}));
            }
            "transcript_edit" => {
                let you = data.get("when").and_then(Value::as_str) == Some("between turns");
                let mut ev = edit_event(data, you);
                let st_val = self.state();
                if let Some(o) = ev.as_object_mut() {
                    o.insert("state".to_string(), st_val);
                }
                self.emit(ev);
            }
            "delivered" => {
                let text = data.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                let entry = self.forget_waiting(&text, "steer", false);
                let mut pictures: Vec<Value> = vec![];
                if let Some(arr) = data.get("images").and_then(Value::as_array) {
                    for part in arr {
                        if let Some(b64) = image_b64_of(part) {
                            if let Ok(bytes) = B64.decode(b64.trim()) {
                                if let Ok(path) = crate::export::store_image(&self.dir, &bytes) {
                                    if let Some(name) = path.file_name() {
                                        pictures.push(json!(name.to_string_lossy()));
                                    }
                                }
                            }
                        }
                    }
                }
                let count = pictures.len();
                self.emit(json!({
                    "type": "user",
                    "text": text,
                    "queued": true,
                    "queue_id": entry.as_ref().and_then(|e| e.get("id")).cloned().unwrap_or(Value::Null),
                    "images": count,
                    "pictures": pictures,
                }));
            }
            "retry" => {
                self.state.lock().unwrap().said.clear();
                let mut ev = json!({"type": "retry"});
                if let Some(obj) = data.as_object() {
                    for (k, v) in obj {
                        ev.as_object_mut().unwrap().insert(k.clone(), v.clone());
                    }
                }
                self.emit(ev);
            }
            "transport_fallback" => {
                self.state.lock().unwrap().said.clear();
                let mut ev = json!({"type": "transport_fallback"});
                if let Some(obj) = data.as_object() {
                    for (k, v) in obj {
                        ev.as_object_mut().unwrap().insert(k.clone(), v.clone());
                    }
                }
                self.emit(ev);
            }
            _ => {}
        }
    }

    fn follow_output(&self) {
        let out_dir = self.out_dir.clone();
        let before: std::collections::HashSet<String> = match std::fs::read_dir(&out_dir) {
            Ok(rd) => rd
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect(),
            Err(_) => return,
        };
        let stop = Arc::new(AtomicBool::new(false));
        self.state.lock().unwrap().tail = Some(stop.clone());
        let shared = self.arc();
        let _ = std::thread::Builder::new()
            .name("freehand-tail".to_string())
            .spawn(move || {
                let shared = match shared {
                    Some(s) => s,
                    None => return,
                };
                let mut path: Option<PathBuf> = None;
                let mut sent: usize = 0;
                let mut skipped = false;
                let mut hold: Vec<u8> = Vec::new();
                let mut pos: u64 = 0;
                loop {
                    std::thread::sleep(Duration::from_secs_f64(TAIL_EVERY_S));
                    let done = stop.load(Ordering::SeqCst);
                    if path.is_none() {
                        if let Ok(rd) = std::fs::read_dir(&out_dir) {
                            let mut names: Vec<String> = rd
                                .flatten()
                                .filter_map(|e| e.file_name().into_string().ok())
                                .filter(|n| !before.contains(n))
                                .collect();
                            names.sort();
                            if let Some(n) = names.last() {
                                path = Some(out_dir.join(n));
                            }
                        }
                    }
                    if let Some(p) = &path {
                        use std::io::{Read as _, Seek as _, SeekFrom};
                        let raw: Vec<u8> = match std::fs::File::open(p) {
                            Ok(mut f) => {
                                if f.seek(SeekFrom::Start(pos)).is_ok() {
                                    let mut buf = vec![0u8; OUTPUT_MAX * 4];
                                    match f.read(&mut buf) {
                                        Ok(n) => {
                                            buf.truncate(n);
                                            buf
                                        }
                                        Err(_) => Vec::new(),
                                    }
                                } else {
                                    Vec::new()
                                }
                            }
                            Err(_) => Vec::new(),
                        };
                        pos += raw.len() as u64;
                        hold.extend_from_slice(&raw);
                        let (text_now, rest) = decode_utf8_holdback(&hold);
                        hold = rest;
                        let mut text = text_now;
                        if !skipped {
                            if let Some(idx) = text.find('\n') {
                                text = text[idx + 1..].to_string();
                                skipped = true;
                            } else {
                                text = String::new();
                            }
                        }
                        if !text.is_empty() && !done {
                            sent += text.chars().count();
                            shared.emit(json!({"type": "tool_output", "delta": text}));
                        }
                    }
                    if done || sent >= OUTPUT_MAX {
                        return;
                    }
                }
            });
    }

    fn forget_waiting(&self, text: &str, mode: &str, latest: bool) -> Option<Value> {
        let mut st = self.state.lock().unwrap();
        let idx = if latest {
            st.waiting.iter().rposition(|e| {
                e.get("text").and_then(Value::as_str) == Some(text)
                    && e.get("mode").and_then(Value::as_str) == Some(mode)
            })
        } else {
            st.waiting.iter().position(|e| {
                e.get("text").and_then(Value::as_str) == Some(text)
                    && e.get("mode").and_then(Value::as_str) == Some(mode)
            })
        }?;
        let entry = st.waiting.remove(idx);
        if let Some(pos) = st.queued.iter().position(|q| q == text) {
            st.queued.remove(pos);
        }
        Some(entry)
    }

    fn send(&self, text: &str, images: &[(String, Vec<u8>)], mode: &str) -> Result<String, ControlError> {
        if mode != "steer" && mode != "queue" {
            return Err(ControlError::new("Message mode must be steer or queue."));
        }
        let trimmed = text.trim().to_string();
        if trimmed.is_empty() && images.is_empty() {
            return Err(ControlError::new("The message is empty."));
        }
        let text = if trimmed.is_empty() {
            "(see the image)".to_string()
        } else {
            trimmed
        };
        let _send_guard = self.send_lock.lock().unwrap();
        if self.state.lock().unwrap().busy {
            let parts: Vec<Value> = images
                .iter()
                .filter_map(|(_, data)| crate::inputs::image_part(data))
                .collect();
            let mut attachments: Vec<Value> = vec![];
            for (name, data) in images {
                let picture = crate::export::store_image(&self.dir.join(".state/queue"), data)
                    .map(|p| {
                        p.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    })
                    .unwrap_or_default();
                attachments.push(json!({"name": name, "picture": picture}));
            }
            {
                let mut st = self.state.lock().unwrap();
                st.queued.push(text.clone());
                st.waiting.push(json!({
                    "id": uuid_hex(),
                    "text": text,
                    "mode": mode,
                    "images": attachments,
                }));
                if mode == "queue" {
                    st.deferred.push((text.clone(), images.to_vec()));
                }
            }
            if mode != "queue" {
                // Agent::queue_message inlined on the shared inbox: the agent mutex is held by
                // the running turn, so it cannot be locked from here.
                self.inbox.lock().unwrap().push((text.clone(), parts));
            }
            let st_val = self.state();
            self.emit(json!({"type": "queue_changed", "state": st_val}));
            return Ok("queued".to_string());
        }
        if self.locked_elsewhere() {
            self.state.lock().unwrap().elsewhere = true;
            return Err(ControlError::new(
                "The model is working on this session in another Freehand window or terminal. \
                 Your message stays in the input: send it once that turn is done.",
            ));
        }
        if let Some(problem) = crate::session::credentials_problem(&self.cfg_value_now()) {
            return Err(ControlError::new(problem));
        }
        self.invalidate_suggestion(true);
        self.agent.lock().unwrap().reset_cancel();
        {
            let mut st = self.state.lock().unwrap();
            st.stopping = false;
            st.busy = true;
            st.asked_at = util::now();
        }
        let n = self.asked().len();
        self.emit(json!({"type": "user", "text": text, "images": images.len(), "n": n}));
        let shared = self.arc().ok_or_else(|| ControlError::new("the controller is gone"))?;
        let imgs: Vec<(String, Vec<u8>)> = images.to_vec();
        let handle = std::thread::Builder::new()
            .name("freehand-turn".to_string())
            .spawn(move || shared.work(text, imgs))
            .map_err(|e| ControlError::new(e.to_string()))?;
        *self.worker.lock().unwrap() = Some(handle);
        Ok("started".to_string())
    }

    fn unqueue(&self, text: &str, queue_id: &str) -> Result<(), ControlError> {
        let entry: Option<Value> = if !queue_id.is_empty() {
            let st = self.state.lock().unwrap();
            st.waiting
                .iter()
                .find(|e| e.get("id").and_then(Value::as_str) == Some(queue_id))
                .cloned()
        } else {
            None
        };
        if !queue_id.is_empty() && entry.is_none() {
            return Err(ControlError::new("The model has read it already."));
        }
        let text: String = entry
            .as_ref()
            .and_then(|e| e.get("text"))
            .and_then(Value::as_str)
            .map(|s| s.to_string())
            .unwrap_or_else(|| text.to_string());
        let entry_is_queue = entry
            .as_ref()
            .and_then(|e| e.get("mode"))
            .and_then(Value::as_str)
            == Some("queue");
        if entry.is_none() || entry_is_queue {
            let removed_id: Option<Value>;
            let unqueued: bool;
            {
                let mut st = self.state.lock().unwrap();
                let q_entries: Vec<Value> = st
                    .waiting
                    .iter()
                    .filter(|e| e.get("mode").and_then(Value::as_str) == Some("queue"))
                    .cloned()
                    .collect();
                let index: Option<usize> = if !queue_id.is_empty() {
                    q_entries
                        .iter()
                        .position(|e| e.get("id").and_then(Value::as_str) == Some(queue_id))
                } else {
                    st.deferred.iter().rposition(|(t, _)| t == &text)
                };
                match index {
                    Some(index) => {
                        if index < st.deferred.len() {
                            st.deferred.remove(index);
                        }
                        let removed: Option<Value> = if index < q_entries.len() {
                            Some(q_entries[index].clone())
                        } else {
                            None
                        };
                        if let Some(r) = &removed {
                            if let Some(pos) = st.waiting.iter().position(|e| e == r) {
                                st.waiting.remove(pos);
                            }
                        }
                        if let Some(pos) = st.queued.iter().position(|q| q == &text) {
                            st.queued.remove(pos);
                        }
                        removed_id = Some(
                            removed
                                .as_ref()
                                .and_then(|e| e.get("id"))
                                .cloned()
                                .unwrap_or(Value::Null),
                        );
                        unqueued = true;
                    }
                    None => {
                        removed_id = None;
                        unqueued = false;
                    }
                }
            }
            if unqueued {
                let st_val = self.state();
                self.emit(json!({
                    "type": "unqueued",
                    "text": text,
                    "queue_id": removed_id.unwrap_or(Value::Null),
                    "state": st_val,
                }));
                return Ok(());
            }
        }
        if let Some(entry) = &entry {
            let st = self.state.lock().unwrap();
            let last_steer = st.waiting.iter().rev().find(|e| {
                e.get("mode").and_then(Value::as_str) == Some("steer")
                    && e.get("text").and_then(Value::as_str) == Some(text.as_str())
            });
            if last_steer.map(|x| x != entry).unwrap_or(false) {
                return Err(ControlError::new("Take back the newest matching message first."));
            }
        }
        if !self.state.lock().unwrap().queued.iter().any(|q| q == &text) {
            return Err(ControlError::new("The model has read it already."));
        }
        // Agent::unqueue inlined on the shared inbox (the agent mutex is held by the turn).
        let removed_from_inbox = {
            let mut inbox = self.inbox.lock().unwrap();
            match inbox.iter().rposition(|(t, _)| t == &text) {
                Some(pos) => {
                    inbox.remove(pos);
                    true
                }
                None => false,
            }
        };
        if !removed_from_inbox {
            return Err(ControlError::new("The model has read it already."));
        }
        let removed = self.forget_waiting(&text, "steer", true);
        let st_val = self.state();
        self.emit(json!({
            "type": "unqueued",
            "text": text,
            "queue_id": removed.as_ref().and_then(|e| e.get("id")).cloned().unwrap_or(Value::Null),
            "state": st_val,
        }));
        Ok(())
    }

    fn name(&self) {
        if let Some(title) = crate::session::auto_title(&self.dir) {
            self.emit(json!({"type": "title", "title": title}));
        }
    }

    fn asked(&self) -> Vec<Value> {
        crate::export::timeline(&self.dir)
            .into_iter()
            .filter(|e| {
                e.get("kind").and_then(Value::as_str) == Some("user")
                    && !py_truthy(&e.get("queued").cloned().unwrap_or(Value::Null))
            })
            .collect()
    }

    fn work(&self, text_in: String, images_in: Vec<(String, Vec<u8>)>) {
        let mut message: Option<String> = Some(text_in);
        let mut images: Vec<(String, Vec<u8>)> = images_in;
        while let Some(msg) = message.take() {
            if !self.turn(msg, std::mem::take(&mut images)) {
                break;
            }
            // Leftovers the running turn took in but did not deliver yet, then deferred follow-ups.
            let mut leftover: Vec<(String, Vec<Value>)> = {
                let mut inbox = self.inbox.lock().unwrap();
                let n = 1usize.min(inbox.len());
                inbox.drain(..n).collect()
            };
            let (mut next_text, mut parts): (Option<String>, Vec<Value>) = match leftover.pop() {
                Some((t, p)) => (Some(t), p),
                None => (None, Vec::new()),
            };
            let mut mode = "steer";
            let mut next_images: Vec<(String, Vec<u8>)> = Vec::new();
            for part in &parts {
                if let Some(b64) = image_b64_of(part) {
                    if let Ok(bytes) = B64.decode(b64.trim()) {
                        next_images.push(("image".to_string(), bytes));
                    }
                }
            }
            if next_text.is_none() {
                let deferred = {
                    let mut st = self.state.lock().unwrap();
                    if st.deferred.is_empty() {
                        None
                    } else {
                        Some(st.deferred.remove(0))
                    }
                };
                if let Some((t, imgs)) = deferred {
                    next_text = Some(t);
                    next_images = imgs;
                    mode = "queue";
                    parts = next_images
                        .iter()
                        .filter_map(|(_, data)| crate::inputs::image_part(data))
                        .collect();
                }
            }
            match next_text {
                Some(mtext) => {
                    let entry = self.forget_waiting(&mtext, mode, false);
                    let pics: Vec<Value> = parts
                        .iter()
                        .filter_map(|p| p.get("image_url"))
                        .cloned()
                        .collect();
                    self.emit(json!({
                        "type": "user",
                        "text": mtext,
                        "images": next_images.len(),
                        "queue_id": entry.as_ref().and_then(|e| e.get("id")).cloned().unwrap_or(Value::Null),
                        "pics": pics,
                        "n": self.asked().len(),
                    }));
                    message = Some(mtext);
                    images = next_images;
                }
                None => break,
            }
        }
        if let Some(tail) = self.state.lock().unwrap().tail.clone() {
            tail.store(true, Ordering::SeqCst);
        }
        let (deferred, stopped) = {
            let mut st = self.state.lock().unwrap();
            st.journal_size = self.journal_size_now();
            st.busy = false;
            st.stopping = false;
            let deferred = std::mem::take(&mut st.deferred);
            st.queued.clear();
            st.waiting.clear();
            let stopped = st.interrupted_event.take();
            (deferred, stopped)
        };
        if !deferred.is_empty() {
            // A failed turn must not silently discard the follow-ups it never started.
            let texts: Vec<Value> = deferred.iter().map(|(t, _)| json!(t)).collect();
            let mut imgs: Vec<Value> = Vec::new();
            for (_, images) in &deferred {
                for (name, data) in images {
                    let url = crate::inputs::image_part(data)
                        .and_then(|p| p.get("image_url").cloned());
                    imgs.push(json!({"name": name, "data": B64.encode(data), "url": url}));
                }
            }
            self.emit(json!({"type": "returned", "texts": texts, "images": imgs}));
        }
        let problem = self.apply_pending();
        let state_val = self.state();
        if let Some(mut ev) = stopped {
            if let Some(o) = ev.as_object_mut() {
                o.insert("state".to_string(), state_val.clone());
            }
            self.emit(ev);
        }
        let mut idle_ev = json!({"type": "idle", "state": state_val});
        if let Some(problem) = problem {
            idle_ev
                .as_object_mut()
                .unwrap()
                .insert("problem".to_string(), json!(problem));
        }
        self.emit(idle_ev);
    }

    fn apply_pending(&self) -> Option<String> {
        let pending = {
            let mut st = self.state.lock().unwrap();
            std::mem::take(&mut st.pending)
        };
        let mut keys: Vec<String> = pending.keys().cloned().collect();
        // the effort is the model's: "model" applies first (upstream's stable sort key).
        keys.sort_by_key(|k| k != "model");
        for key in keys {
            let mut value = pending[&key].clone();
            if key == "reasoning_effort" {
                let effort = value.as_str().map(|s| s.to_string());
                let cfgv = self.cfg_value_now();
                let offered = crate::session::model_efforts(&cfgv, None);
                value = json!(crate::session::fit_effort(effort.as_deref(), &offered));
            }
            if let Err(e) = self.configure(&key, value) {
                return Some(e.message);
            }
        }
        None
    }

    fn turn(&self, text_in: String, images: Vec<(String, Vec<u8>)>) -> bool {
        {
            let mut agent = self.agent.lock().unwrap();
            agent.sync(); // turns run meanwhile by another Freehand on this session come first
        }
        let asked = text_in.clone();
        let at = self.agent.lock().unwrap().items.len();
        let sent = util::now();
        self.state.lock().unwrap().turn_tools = 0;

        let commit_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let record = {
            let dir = self.dir.clone();
            let slot = commit_slot.clone();
            let asked_rec = asked.clone();
            let messages_lock = Arc::new(Mutex::new(()));
            move |commit: Option<String>| {
                *slot.lock().unwrap() = commit.clone();
                let _g = messages_lock.lock().unwrap();
                let path = dir.join("messages.json");
                let mut records: Vec<Value> = util::read_json(&path)
                    .ok()
                    .flatten()
                    .and_then(|v| v.as_array().cloned())
                    .unwrap_or_default();
                records.push(json!({
                    "items": at,
                    "commit": commit,
                    "text": take_chars(&asked_rec, 4000),
                    "time": sent,
                }));
                let _ = crate::session::atomic_write_json(&path, &Value::Array(records));
            }
        };
        let ready = {
            let snaps = self.snaps.lock().unwrap().clone();
            let label: String = asked.lines().next().unwrap_or("").chars().take(80).collect();
            snaps.checkpoint_async(&label, record)
        };
        self.state.lock().unwrap().last_snap = Some(ready.clone());
        self.agent.lock().unwrap().tools_gate = Some(ready.clone());

        let mut parts: Vec<Value> = Vec::new();
        for (_, data) in &images {
            let _ = crate::export::store_image(&self.dir, data);
            if let Some(p) = crate::inputs::image_part(data) {
                parts.push(p);
            }
        }
        let mut text = text_in;
        let refresh = self.state.lock().unwrap().mcp_refresh.take();
        let fresh = {
            let mut st = self.state.lock().unwrap();
            let f = st.fresh;
            if f {
                st.fresh = false;
            }
            f
        };
        if fresh {
            let trusted = self
                .agent
                .lock()
                .unwrap()
                .cfg
                .get("project_instructions")
                .map(|v| v != json!(false))
                .unwrap_or(true);
            let mcp_names = self.state.lock().unwrap().mcp_names.clone();
            text = crate::session::context_block(&self.cwd, trusted, mcp_names.as_deref()) + &text;
        } else if let Some(refresh) = refresh {
            text = format!("{refresh}\n\n{text}");
        }

        let t0 = util::now();
        let result = {
            let mut agent = self.agent.lock().unwrap();
            agent.submit(&text, parts.clone(), false)
        };
        self.agent.lock().unwrap().tools_gate = None;

        match result {
            Err(crate::agent::SessionBusy(_)) => {
                wait_flag(&ready);
                self.state.lock().unwrap().elsewhere = true;
                self.emit(json!({
                    "type": "turn_end",
                    "status": "error",
                    "not_sent": [asked.clone()],
                    "give_back": [asked],
                    "summary": "The model is working on this session in another Freehand window or terminal; your message was not sent.",
                }));
                false
            }
            Ok((status, _summary)) if status == "cancelled" => {
                // The part of a reply on screen when it was stopped stays in the conversation,
                // for the model too (upstream raises Cancelled here; Rust surfaces the status).
                let (said, said_at) = {
                    let st = self.state.lock().unwrap();
                    (st.said.clone(), st.said_at)
                };
                let kept: bool;
                {
                    let mut agent = self.agent.lock().unwrap();
                    let cut = if agent.items.len() == said_at {
                        said.trim().to_string()
                    } else {
                        String::new()
                    };
                    let kept_item = if cut.is_empty() {
                        None
                    } else {
                        said_item(agent.provider.name(), &cut)
                    };
                    kept = kept_item.is_some();
                    if kept {
                        agent.journal("assistant", json!({"text": cut}));
                    }
                    agent.interrupted();
                    if let Some(item) = kept_item {
                        agent.items.push(item);
                        agent.save_transcript(true);
                        agent.save_meta();
                    }
                }
                self.state.lock().unwrap().said.clear();
                let mut pending: Vec<(String, Vec<Value>)> = {
                    let mut inbox = self.inbox.lock().unwrap();
                    inbox.drain(..).collect()
                };
                let deferred_here = {
                    let mut st = self.state.lock().unwrap();
                    std::mem::take(&mut st.deferred)
                };
                for (t, imgs) in &deferred_here {
                    let ps: Vec<Value> = imgs
                        .iter()
                        .filter_map(|(_, data)| crate::inputs::image_part(data))
                        .collect();
                    pending.push((t.clone(), ps));
                }
                let dropped: Vec<String> = pending.iter().map(|(t, _)| t.clone()).collect();
                let mut returned_images: Vec<Value> = Vec::new();
                for (_, ps) in &pending {
                    for p in ps {
                        if let Some(url) = p.get("image_url").and_then(Value::as_str) {
                            let data = url.split_once(',').map(|x| x.1).unwrap_or("");
                            returned_images
                                .push(json!({"name": "image", "data": data, "url": url}));
                        }
                    }
                }
                // Never block stop on an unfinished initial snapshot, and skip diffing when no tool ran.
                let turn_tools = self.state.lock().unwrap().turn_tools;
                if ready.load(Ordering::SeqCst) && turn_tools > 0 {
                    let commit = commit_slot.lock().unwrap().clone();
                    self.report_changes(commit.as_deref());
                }
                let give_back = self.state.lock().unwrap().queued.clone();
                self.state.lock().unwrap().interrupted_event = Some(json!({
                    "type": "turn_end",
                    "status": "interrupted",
                    "summary": "",
                    "not_sent": dropped,
                    "give_back": give_back,
                    "returned_images": returned_images,
                    "kept": kept,
                }));
                false
            }
            Ok((status, summary)) => {
                wait_flag(&ready);
                let commit = commit_slot.lock().unwrap().clone();
                self.report_changes(commit.as_deref());
                let elapsed_s = py_round1(util::now() - t0);
                self.emit(json!({
                    "type": "turn_end",
                    "status": status,
                    "summary": if status != "replied" { summary.clone() } else { String::new() },
                    "elapsed_s": elapsed_s,
                }));
                crate::hooks::run_event(
                    "post_turn",
                    json!({
                        "session": self.dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                        "cwd": self.cwd.display().to_string(),
                        "status": status,
                        "elapsed_s": elapsed_s,
                    }),
                    Some(&self.cwd),
                    false,
                );
                if status == "replied" || status == "done" {
                    let start_title = {
                        let mut st = self.state.lock().unwrap();
                        if !st.titling && crate::session::auto_titles() {
                            st.titling = true;
                            true
                        } else {
                            false
                        }
                    };
                    if start_title {
                        if let Some(shared) = self.arc() {
                            let _ = std::thread::Builder::new()
                                .name("freehand-title".to_string())
                                .spawn(move || shared.name());
                        }
                    }
                }
                status == "replied" || status == "done"
            }
        }
    }

    fn report_changes(&self, commit: Option<&str>) {
        let commit = match commit {
            Some(c) if !c.is_empty() => c.to_string(),
            _ => return,
        };
        if self.snaps.lock().unwrap().disabled.is_some() {
            return;
        }
        let found = {
            let mut snaps = self.snaps.lock().unwrap();
            match snaps.diff(&commit, None, 0, "", None) {
                Ok(f) => f,
                Err(_) => return,
            }
        };
        let to = found.to.clone();
        self.snaps.lock().unwrap().finish(&commit, &to);
        if !found.files.is_empty() {
            let files: Vec<Value> = found
                .files
                .iter()
                .take(200)
                .map(|f| serde_json::to_value(f).unwrap_or(Value::Null))
                .collect();
            self.agent.lock().unwrap().journal(
                "changes",
                json!({"files": files, "commit": commit, "to": to}),
            );
            self.emit(json!({"type": "changes", "files": files, "commit": commit, "to": to}));
        }
    }

    fn messages(&self) -> Vec<Value> {
        util::read_json(&self.dir.join("messages.json"))
            .ok()
            .flatten()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
    }

    fn save_messages(&self, records: &[Value]) {
        let _g = self.messages_lock.lock().unwrap();
        let _ = crate::session::atomic_write_json(
            &self.dir.join("messages.json"),
            &Value::Array(records.to_vec()),
        );
    }

    fn interrupt(&self) {
        let (shell_cancel, shell_handle) = {
            let st = self.state.lock().unwrap();
            if st.shell_running {
                (st.shell_cancel.clone(), st.shell_handle.clone())
            } else {
                (None, None)
            }
        };
        if let Some(cancel) = shell_cancel {
            cancel.store(true, Ordering::SeqCst);
            if let Some(handle) = shell_handle {
                handle.stop();
            }
            return;
        }
        let first = {
            let mut st = self.state.lock().unwrap();
            if !st.busy {
                return;
            }
            let f = !st.stopping;
            st.stopping = true;
            f
        };
        if first {
            self.emit(json!({"type": "stopping"}));
        }
        self.cancel_state.set();
    }

    fn wait_snapshot(&self) {
        let flag = self.state.lock().unwrap().last_snap.clone();
        if let Some(flag) = flag {
            wait_flag(&flag);
        }
    }

    fn idle_check(&self) -> Result<(), ControlError> {
        if self.state.lock().unwrap().busy {
            Err(ControlError::new("This waits until the model is done."))
        } else {
            Ok(())
        }
    }
}

fn decode_utf8_holdback(buf: &[u8]) -> (String, Vec<u8>) {
    match std::str::from_utf8(buf) {
        Ok(s) => (s.to_string(), Vec::new()),
        Err(e) => {
            if e.error_len().is_none() {
                let valid = e.valid_up_to();
                (
                    String::from_utf8_lossy(&buf[..valid]).into_owned(),
                    buf[valid..].to_vec(),
                )
            } else {
                (String::from_utf8_lossy(buf).into_owned(), Vec::new())
            }
        }
    }
}

impl Shared {
    fn shell(&self, command: &str, share: bool) -> Result<Value, ControlError> {
        let command = command.trim().to_string();
        if command.is_empty() {
            return Err(ControlError::new("There is no command."));
        }
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut st = self.state.lock().unwrap();
            if st.shell_running {
                return Err(ControlError::new(
                    "A shell command is already running. Stop it before starting another.",
                ));
            }
            st.shell_running = true;
            st.shell_cancel = Some(cancel.clone());
            st.shell_handle = None;
        }
        self.invalidate_suggestion(true);
        let weak = self.self_weak.lock().unwrap().clone();
        let cancel2 = cancel.clone();
        let started = move |handle: &crate::inputs::ShellHandle| {
            if let Some(w) = &weak {
                if let Some(sh) = w.upgrade() {
                    sh.state.lock().unwrap().shell_handle = Some(handle.clone());
                }
            }
            if cancel2.load(Ordering::SeqCst) {
                handle.stop();
            }
        };
        self.emit(json!({"type": "shell_start", "command": command}));
        let max_chars = {
            let agent = self.agent.lock().unwrap();
            if agent.cfg.tool_output_max_chars == 0 {
                40000
            } else {
                agent.cfg.tool_output_max_chars
            }
        };
        let result = crate::inputs::run_shell(
            &command,
            &self.cwd,
            max_chars,
            Some(&started),
            None,
        );
        {
            let mut st = self.state.lock().unwrap();
            st.shell_running = false;
            st.shell_cancel = None;
            st.shell_handle = None;
        }
        let (rc, mut output) = result.map_err(|e| ControlError::new(e.to_string()))?;
        if rc < 0 {
            output.push_str("\n[stopped]");
        }
        if share {
            let shared_text = format!(
                "I ran this command myself:\n$ {command}\n{}\n[exit {rc}]",
                output.trim_end()
            );
            if self.state.lock().unwrap().busy {
                self.inbox.lock().unwrap().push((shared_text, Vec::new()));
            } else {
                self.agent.lock().unwrap().add_user_context(&shared_text);
                self.mine();
            }
        }
        let event = json!({
            "type": "shell",
            "command": command,
            "rc": rc,
            "output": clip_output(output.trim_end_matches('\n')),
            "shared": share,
        });
        self.emit(event.clone());
        Ok(event)
    }

    fn changes(&self, commit: Option<&str>, to: Option<&str>) -> Result<Value, ControlError> {
        self.wait_snapshot();
        if let Some(off) = self.snaps.lock().unwrap().disabled.clone() {
            return Ok(json!({"off": off, "files": [], "patch": "", "label": ""}));
        }
        let mut label = String::new();
        let commit_s: String = match commit {
            Some(c) => c.to_string(),
            None => {
                let entries = self.snaps.lock().unwrap().entries();
                match entries.last() {
                    Some(e) => {
                        label = e.label.clone();
                        e.commit.clone()
                    }
                    None => return Ok(json!({"files": [], "patch": "", "label": ""})),
                }
            }
        };
        let mut snaps = self.snaps.lock().unwrap();
        match snaps.diff(&commit_s, to, crate::snapshots::MAX_CHARS, "", None) {
            Ok(d) => {
                let mut v = serde_json::to_value(&d).unwrap_or(json!({}));
                if let Some(o) = v.as_object_mut() {
                    o.insert("label".to_string(), json!(label));
                }
                Ok(v)
            }
            Err(e) => Err(ControlError::with_detail(
                "The saved checkpoint for these changes could not be read, so they cannot be shown \
                 here. The Git panel still shows the folder's uncommitted changes.",
                format!("{e}"),
            )),
        }
    }

    fn undo(&self) -> Result<Value, ControlError> {
        self.idle_check()?;
        self.invalidate_suggestion(true);
        self.wait_snapshot();
        let (disabled, entries) = {
            let snaps = self.snaps.lock().unwrap();
            (snaps.disabled.clone(), snaps.entries())
        };
        if let Some(d) = disabled {
            return Err(ControlError::new(d));
        }
        if entries.is_empty() {
            return Err(ControlError::new("Nothing to undo in this session."));
        }
        let result = {
            let mut snaps = self.snaps.lock().unwrap();
            snaps.undo(true, false)
        };
        let (last, done) = match result {
            Ok(Some(pair)) => pair,
            Ok(None) => (entries.last().unwrap().clone(), Vec::new()),
            Err(e) => {
                return Err(ControlError::new(format!(
                    "The files could not be restored: {e}"
                )))
            }
        };
        if !done.is_empty() {
            let files = files_listing(&done);
            self.agent.lock().unwrap().notes.push(format!(
                "[harness] the user undid the file changes made since their message “{}”; \
                 these files are back to their earlier state: {files}.",
                last.label
            ));
        }
        Ok(json!({
            "label": last.label,
            "files": done.iter().map(|(s, p)| json!({"status": s, "path": p})).collect::<Vec<_>>(),
        }))
    }

    fn revert_files(&self, paths: &[String]) -> Result<Value, ControlError> {
        self.idle_check()?;
        self.invalidate_suggestion(true);
        self.wait_snapshot();
        let (disabled, entries) = {
            let snaps = self.snaps.lock().unwrap();
            (snaps.disabled.clone(), snaps.entries())
        };
        if let Some(d) = disabled {
            return Err(ControlError::new(d));
        }
        if entries.is_empty() {
            return Err(ControlError::new(
                "There is no checkpoint to put these files back to.",
            ));
        }
        let last = entries.last().unwrap().clone();
        let done = {
            let mut snaps = self.snaps.lock().unwrap();
            match snaps.restore_paths(&last.commit, paths) {
                Ok(d) => d,
                Err(e) => {
                    return Err(ControlError::new(format!(
                        "The files could not be restored: {e}"
                    )))
                }
            }
        };
        if !done.is_empty() {
            let files = files_listing(&done);
            self.agent.lock().unwrap().notes.push(format!(
                "[harness] the user undid the file changes made since their message “{}”; \
                 these files are back to their earlier state: {files}.",
                last.label
            ));
        }
        Ok(json!({
            "label": last.label,
            "files": done.iter().map(|(s, p)| json!({"status": s, "path": p})).collect::<Vec<_>>(),
        }))
    }

    fn cut_point(&self, record: Option<&Value>, text: &str, nth: usize) -> Option<usize> {
        let snippet: String = text.trim().chars().take(200).collect();
        let found: Vec<usize> = {
            let agent = self.agent.lock().unwrap();
            agent
                .items
                .iter()
                .enumerate()
                .filter(|(_, item)| {
                    !snippet.is_empty() && crate::ui::user_item_text(item).contains(snippet.as_str())
                })
                .map(|(i, _)| i)
                .collect()
        };
        if let Some(record) = record {
            let at = record.get("items").and_then(Value::as_i64).unwrap_or(0);
            if at >= 0 && found.iter().any(|&i| (i as i64) >= at && (i as i64) <= at + 2) {
                return Some(at as usize);
            }
        }
        if found.is_empty() {
            None
        } else {
            Some(found[nth.min(found.len() - 1)])
        }
    }

    fn rewind_preview(&self, n: usize) -> Result<Value, ControlError> {
        self.idle_check()?;
        let shown = self.asked();
        let records = self.messages();
        if n >= shown.len() {
            return Err(ControlError::new("There is no such message to go back to."));
        }
        let at = n as i64 - (shown.len() as i64 - records.len() as i64);
        let record = if at >= 0 && (at as usize) < records.len() {
            Some(records[at as usize].clone())
        } else {
            None
        };
        let last_snap = self.state.lock().unwrap().last_snap.clone();
        if let Some(flag) = &last_snap {
            if !flag.load(Ordering::SeqCst) {
                return Ok(json!({
                    "files": [],
                    "off": "The file checkpoint is still being saved. Only the conversation will be undone.",
                }));
            }
        }
        let disabled = self.snaps.lock().unwrap().disabled.clone();
        let commit = record
            .as_ref()
            .and_then(|r| r.get("commit"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if disabled.is_some() || commit.is_empty() {
            let off = disabled
                .unwrap_or_else(|| "No saved file checkpoint for this message.".to_string());
            return Ok(json!({"files": [], "off": off}));
        }
        let mut snaps = self.snaps.lock().unwrap();
        match snaps.preview_restore_to(&commit) {
            Ok(rows) => Ok(json!({
                "files": serde_json::to_value(&rows).unwrap_or(json!([])),
            })),
            Err(e) => Ok(json!({"files": [], "off": format!("{e}")})),
        }
    }

    fn rewind(&self, n: usize, what: &str, force: bool) -> Result<Value, ControlError> {
        self.idle_check()?;
        self.invalidate_suggestion(true);
        self.wait_snapshot();
        let shown = self.asked();
        if n >= shown.len() || !matches!(what, "conversation" | "code" | "both") {
            return Err(ControlError::new("There is no such message to go back to."));
        }
        let records = self.messages();
        let offset = shown.len() as i64 - records.len() as i64;
        let rec_idx = n as i64 - offset;
        let record = if rec_idx >= 0 && (rec_idx as usize) < records.len() {
            Some(records[rec_idx as usize].clone())
        } else {
            None
        };
        let firsts: Vec<String> = shown
            .iter()
            .map(|e| {
                let t = e.get("text").and_then(Value::as_str).unwrap_or("");
                t.trim().lines().next().unwrap_or("").to_string()
            })
            .collect();
        let text = shown[n]
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let nth = firsts[..n].iter().filter(|f| *f == &firsts[n]).count();
        let cut = self.cut_point(record.as_ref(), &text, nth);
        let rec_commit = record
            .as_ref()
            .and_then(|r| r.get("commit"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut changes: Vec<(String, String)> = Vec::new();
        if !rec_commit.is_empty() && self.snaps.lock().unwrap().disabled.is_none() {
            let mut snaps = self.snaps.lock().unwrap();
            changes = snaps.changes_since(&rec_commit).unwrap_or_default();
        }
        let code = what == "code" || what == "both";
        let talk = what == "conversation" || what == "both";
        if talk && cut.is_none() {
            return Err(ControlError::new(
                "A context edit took this message out of the transcript; only the files can go back.",
            ));
        }
        if code && !talk && changes.is_empty() {
            return Err(ControlError::new(
                "The files have not changed since this message.",
            ));
        }
        let mut overwritten: Vec<String> = Vec::new();
        if code && !rec_commit.is_empty() && !changes.is_empty() {
            let mut snaps = self.snaps.lock().unwrap();
            match snaps.restore_to(&rec_commit, true, force) {
                Ok(done) => {
                    changes = done;
                    overwritten = snaps
                        .overwritten
                        .as_ref()
                        .map(|(_, paths)| paths.clone())
                        .unwrap_or_default();
                }
                Err(e) => {
                    return Err(ControlError::new(format!(
                        "The files could not be restored: {e}"
                    )))
                }
            }
        }
        let listing = files_listing(&changes);
        if talk {
            let cut = cut.unwrap();
            {
                let mut agent = self.agent.lock().unwrap();
                agent.items.truncate(cut);
                agent.save_transcript(true);
                agent.journal("rewind", json!({"users": n}));
                agent.save_meta();
            }
            self.mine();
            let keep = {
                let k = n as i64 - offset;
                if k > 0 { k as usize } else { 0 }
            };
            self.save_messages(&records[..keep.min(records.len())]);
            {
                let mut st = self.state.lock().unwrap();
                st.fresh = st.fresh || cut == 0;
            }
            if !code && !changes.is_empty() {
                self.agent.lock().unwrap().notes.push(format!(
                    "[harness] the user rewound the conversation to before one of their messages; \
                     the files kept the changes made after it: {listing}."
                ));
            }
        } else if code && !changes.is_empty() {
            let first80: String = firsts[n].chars().take(80).collect();
            self.agent.lock().unwrap().notes.push(format!(
                "[harness] the user put the files back as they were before their message \
                 “{first80}”: {listing}."
            ));
        }
        Ok(json!({
            "text": if talk { text } else { String::new() },
            "files": if code { changes.len() } else { 0 },
            "conversation": talk,
            "overwritten": overwritten,
        }))
    }

    fn put_back(&self) -> Result<Value, ControlError> {
        self.idle_check()?;
        self.invalidate_suggestion(true);
        self.wait_snapshot();
        let overwritten = self.snaps.lock().unwrap().overwritten.clone();
        let (before, paths) = overwritten.ok_or_else(|| {
            ControlError::new("There are no overwritten changes to put back.")
        })?;
        let done = {
            let mut snaps = self.snaps.lock().unwrap();
            match snaps.restore_paths(&before, &paths) {
                Ok(d) => d,
                Err(e) => {
                    return Err(ControlError::new(format!(
                        "The files could not be restored: {e}"
                    )))
                }
            }
        };
        self.snaps.lock().unwrap().overwritten = None;
        if !done.is_empty() {
            let files = files_listing(&done);
            self.agent.lock().unwrap().notes.push(format!(
                "[harness] the user put back their own changes to these files: {files}."
            ));
        }
        Ok(json!({
            "files": done.iter().map(|(s, p)| json!({"status": s, "path": p})).collect::<Vec<_>>(),
        }))
    }

    fn branch(&self, n: usize) -> Result<PathBuf, ControlError> {
        if self.state.lock().unwrap().busy {
            return Err(ControlError::new("This waits until the model is done."));
        }
        self.wait_snapshot();
        let shown = self.asked();
        if n >= shown.len() {
            return Err(ControlError::new("There is no such reply to branch from."));
        }
        let records = self.messages();
        let offset = shown.len() as i64 - records.len() as i64;
        let mut items = self.agent.lock().unwrap().items.clone();
        let keep = {
            let k = n as i64 + 1 - offset;
            if k > 0 { k as usize } else { 0 }
        };
        let kept: Vec<Value> = records.iter().take(keep).cloned().collect();
        if n + 1 < shown.len() {
            let nxt = n + 1;
            let rec_idx = nxt as i64 - offset;
            let record = if rec_idx >= 0 && (rec_idx as usize) < records.len() {
                Some(records[rec_idx as usize].clone())
            } else {
                None
            };
            let firsts: Vec<String> = shown
                .iter()
                .map(|e| {
                    let t = e.get("text").and_then(Value::as_str).unwrap_or("");
                    t.trim().lines().next().unwrap_or("").to_string()
                })
                .collect();
            let nth = firsts[..nxt].iter().filter(|f| *f == &firsts[nxt]).count();
            let next_text = shown[nxt]
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            match self.cut_point(record.as_ref(), &next_text, nth) {
                Some(c) => items.truncate(c),
                None => {
                    return Err(ControlError::new(
                        "A context edit took the next message out of the transcript, so the \
                         conversation cannot be cut after this reply.",
                    ))
                }
            }
        }
        let info = crate::session::info(&self.dir);
        let project = crate::session::project_path(&info).is_some();
        let d = crate::session::create(Some(&self.cwd), true, None, project, None)
            .map_err(|e| ControlError::new(format!("{e}")))?;
        for name in ["config.json", "prompt.md", "snapshots.json"] {
            let src = self.dir.join(name);
            if src.exists() {
                let _ = std::fs::copy(&src, d.join(name));
            }
        }
        for name in ["images", "snapshots.git"] {
            let src = self.dir.join(name);
            if src.is_dir() {
                let _ = copy_tree(&src, &d.join(name));
            }
        }
        let _ = std::fs::create_dir_all(d.join("log"));
        let journal_src = self.dir.join("log/journal.jsonl");
        if journal_src.exists() {
            let _ = std::fs::copy(&journal_src, d.join("log/journal.jsonl"));
        }
        if n + 1 < shown.len() {
            let turn_no = self.agent.lock().unwrap().meta.turn;
            let line = json!({
                "ts": (util::now() * 1000.0).round() / 1000.0,
                "turn": turn_no,
                "kind": "rewind",
                "users": n + 1,
            });
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .append(true)
                .open(d.join("log/journal.jsonl"))
            {
                let _ = f.write_all(serde_json::to_string(&line).unwrap_or_default().as_bytes());
                let _ = f.write_all(b"\n");
            }
        }
        crate::session::atomic_write_json(&d.join("messages.json"), &Value::Array(kept))
            .map_err(|e| ControlError::new(format!("{e}")))?;
        let _ = std::fs::create_dir_all(d.join(".state"));
        let mut meta_val: Value = {
            let agent = self.agent.lock().unwrap();
            serde_json::to_value(&agent.meta).unwrap_or_else(|_| json!({}))
        };
        if let Some(o) = meta_val.as_object_mut() {
            o.insert("status".to_string(), json!("idle"));
            o.insert("finish_summary".to_string(), Value::Null);
        }
        crate::session::atomic_write_json(&d.join(".state/meta.json"), &meta_val)
            .map_err(|e| ControlError::new(format!("{e}")))?;
        let mut copy_agent = Agent::new(&d);
        copy_agent.log_to_stderr = false;
        copy_agent.start();
        copy_agent.items = items;
        copy_agent.save_transcript(true);
        copy_agent.save_meta();
        let title = crate::session::info(&self.dir)
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("Untitled")
            .to_string();
        let new_title = if title.ends_with("(branch)") {
            title
        } else {
            format!("{title} (branch)")
        };
        crate::session::set_title(&d, &new_title)
            .map_err(|e| ControlError::new(format!("{e}")))?;
        Ok(d)
    }

    fn image_file(&self, raw: &str) -> Result<(Vec<u8>, String), String> {
        let workdir = {
            let agent = self.agent.lock().unwrap();
            if agent.cfg.workdir.is_empty() {
                self.cwd.clone()
            } else {
                PathBuf::from(expanduser(&agent.cfg.workdir))
            }
        };
        let workdir = resolve_path(&workdir);
        let raw = raw.strip_prefix("file://").unwrap_or(raw);
        let p = PathBuf::from(expanduser(raw));
        let path = resolve_path(&if p.is_absolute() { p } else { workdir.join(p) });
        let roots = [
            workdir.clone(),
            resolve_path(&self.dir),
            resolve_path(&std::env::temp_dir()),
            resolve_path(Path::new("/tmp")),
        ];
        let inside = roots.iter().any(|r| path == *r || path.starts_with(r));
        if !path.is_file()
            || (!inside && !crate::workbench::in_related_worktree(&workdir, &path))
        {
            return Err("No such image here.".to_string());
        }
        let len = std::fs::metadata(&path)
            .map(|m| m.len())
            .map_err(|_| "No such image here.".to_string())?;
        if len > 20_000_000 {
            return Err("The image is too large to show.".to_string());
        }
        let data =
            std::fs::read(&path).map_err(|_| "No such image here.".to_string())?;
        let kind = crate::inputs::image_mime(&data);
        if kind.is_empty() {
            return Err("That is not an image.".to_string());
        }
        Ok((data, kind.to_string()))
    }

    fn context(&self) -> Value {
        let agent = self.agent.lock().unwrap();
        let mut rows: Vec<Value> = agent.items.iter().map(|item| item_summary(item)).collect();
        let total: i64 = rows
            .iter()
            .map(|r| r.get("chars").and_then(Value::as_i64).unwrap_or(0))
            .sum();
        let total = if total == 0 { 1 } else { total };
        let tokens = agent.meta.last_context_tokens as i64;
        for r in &mut rows {
            let chars = r.get("chars").and_then(Value::as_i64).unwrap_or(0) as f64;
            let t = if tokens != 0 {
                py_round_i64(tokens as f64 * chars / total as f64)
            } else {
                py_round_i64(chars / 4.0)
            };
            if let Some(o) = r.as_object_mut() {
                o.insert("tokens".to_string(), json!(t));
            }
        }
        json!({
            "items": rows,
            "tokens": tokens,
            "window": agent.cfg.context_window,
            "path": self.dir.join("transcript.json").display().to_string(),
        })
    }

    fn configure(&self, key: &str, mut value: Value) -> Result<(), ControlError> {
        if key == "reasoning_effort" {
            let pending_model = self
                .state
                .lock()
                .unwrap()
                .pending
                .get("model")
                .and_then(Value::as_str)
                .map(|s| s.to_string());
            let cfgv = self.cfg_value_now();
            let model = pending_model.unwrap_or_else(|| {
                cfgv.get("model")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            });
            let offered = crate::session::model_efforts(&cfgv, Some(&model));
            let ok = value
                .as_str()
                .map(|v| offered.iter().any(|o| o == v))
                .unwrap_or(false);
            if !ok {
                return Err(ControlError::new(if offered.is_empty() {
                    format!("The reasoning effort of {model} cannot be set.")
                } else {
                    format!(
                        "{model} takes the effort {}.",
                        crate::ui::efforts_text(&offered)
                    )
                }));
            }
        }
        if key == "progress_updates" || key == "next_question" {
            if !value.is_boolean() {
                return Err(ControlError::new(format!("{key} must be true or false.")));
            }
        } else if key == "compaction" {
            match crate::compaction::validate(&value) {
                Ok(validated) => value = validated,
                Err(msg) => return Err(ControlError::new(msg)),
            }
        } else if key != "model"
            && key != "reasoning_effort"
            || !value.as_str().map(|s| !s.is_empty()).unwrap_or(false)
        {
            return Err(ControlError::new(format!("{key} cannot be set here.")));
        }
        if self.state.lock().unwrap().busy {
            self.state
                .lock()
                .unwrap()
                .pending
                .insert(key.to_string(), value);
            return Ok(());
        }
        self.suggestions.cancel(None);
        let mut changes: Map<String, Value> = Map::new();
        changes.insert(key.to_string(), value.clone());
        if key == "model" {
            let model_str = value.as_str().unwrap().to_string();
            let cfgv = self.cfg_value_now();
            let gw = cfgv.get("gateway").cloned();
            let route = if gw.as_ref().map(|g| py_truthy(g)).unwrap_or(false) {
                crate::session::gateway_route(&model_str, gw.as_ref().unwrap())
            } else {
                Value::Null
            };
            let route_provider = route
                .get("provider")
                .and_then(Value::as_str)
                .map(|s| s.to_string());
            if let Some(rp) = &route_provider {
                let current = self.agent.lock().unwrap().provider.name().to_string();
                if *rp != current {
                    match self.agent.lock().unwrap().switch_api(&model_str, rp, &route) {
                        Ok(()) => {}
                        Err(message) => return Err(ControlError::new(message)),
                    }
                }
                if let Some(ro) = route.as_object() {
                    for (k, v) in ro {
                        changes.insert(k.clone(), v.clone());
                    }
                }
            }
            let mc = crate::session::model_changes(&cfgv, &model_str);
            if let Some(o) = mc.as_object() {
                for (k, v) in o {
                    changes.insert(k.clone(), v.clone());
                }
            }
        }
        let cfg_path = self.dir.join("config.json");
        let mut cfg_obj: Map<String, Value> = util::read_json(&cfg_path)
            .ok()
            .flatten()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        for (k, v) in &changes {
            cfg_obj.insert(k.clone(), v.clone());
        }
        crate::session::atomic_write_json(&cfg_path, &Value::Object(cfg_obj))
            .map_err(|e| ControlError::new(format!("{e}")))?;
        {
            let mut agent = self.agent.lock().unwrap();
            for (k, v) in &changes {
                agent.cfg.set(k, v.clone());
            }
            if key == "progress_updates" {
                agent.load_prompt();
            }
            *self.cfg_cache.lock().unwrap() = agent.cfg.merged_value();
        }
        self.mine();
        if key == "model" || key == "reasoning_effort" {
            let cfgv = self.cfg_value_now();
            crate::session::save_session_setting(&cfgv, key, value)
                .map_err(|e| ControlError::new(format!("{e}")))?;
        } else {
            crate::session::save_setting(key, value)
                .map_err(|e| ControlError::new(format!("{e}")))?;
        }
        Ok(())
    }
}

/// A session driven by a program instead of the terminal interface (upstream `control.Controller`):
/// one session's Agent, each turn in its own thread, reporting plain events to listeners.
pub struct Controller {
    inner: Arc<Shared>,
}

impl Controller {
    pub fn new(session_dir: &Path, cwd: &Path) -> Result<Controller, ControlError> {
        let mut agent = Agent::new(session_dir);
        agent.log_to_stderr = false;
        agent.steerable = true;
        crate::hooks::attach(&mut agent, session_dir, cwd);
        let resumed = agent.start();
        let fresh = !resumed || agent.items.is_empty();
        let workdir = if agent.cfg.workdir.is_empty() {
            cwd.to_path_buf()
        } else {
            PathBuf::from(&agent.cfg.workdir)
        };
        let snaps = Snapshots::new(session_dir, &workdir);
        let inbox = agent.inbox.clone();
        let cancel_state = agent.cancel_state.clone();
        let out_dir = agent.out_dir.clone();
        let state_dir = agent.state_dir.clone();
        let cfg_cache0 = agent.cfg.merged_value();

        let slot: Arc<Mutex<Option<Weak<Shared>>>> = Arc::new(Mutex::new(None));
        let slot_publish = slot.clone();
        let publish = move |result: Value| {
            if let Some(w) = slot_publish.lock().unwrap().clone() {
                if let Some(sh) = w.upgrade() {
                    sh.publish_suggestion(result);
                }
            }
        };
        let suggestions = Arc::new(Suggestions::new(
            session_dir.join(".state/suggestion.json"),
            publish,
        ));
        let mut inner = Inner::default();
        inner.fresh = fresh;
        let agent_arc = Arc::new(Mutex::new(agent));
        let slot_observe = slot.clone();
        {
            let mut a = agent_arc.lock().unwrap();
            a.observer = Some(Arc::new(move |kind: &str, data: Value| {
                if let Some(w) = slot_observe.lock().unwrap().clone() {
                    if let Some(sh) = w.upgrade() {
                        sh.observe(kind, &data);
                    }
                }
            }) as Observer);
        }
        let shared = Arc::new(Shared {
            dir: session_dir.to_path_buf(),
            cwd: cwd.to_path_buf(),
            agent: agent_arc,
            snaps: Mutex::new(snaps),
            state: Mutex::new(inner),
            suggestions,
            inbox,
            cancel_state,
            out_dir,
            state_dir,
            send_lock: Mutex::new(()),
            worker: Mutex::new(None),
            cfg_cache: Mutex::new(cfg_cache0),
            state_cache: Mutex::new(json!({})),
            self_weak: Mutex::new(None),
            messages_lock: Mutex::new(()),
        });
        *slot.lock().unwrap() = Some(Arc::downgrade(&shared));
        *shared.self_weak.lock().unwrap() = Some(Arc::downgrade(&shared));
        let elsewhere = shared.locked_elsewhere();
        {
            let mut st = shared.state.lock().unwrap();
            st.elsewhere = elsewhere;
            st.journal_size = shared.journal_size_now();
        }
        if let Ok(Some(marker)) = util::read_json(&session_dir.join(".state/workbench.json")) {
            if marker.as_object().is_some() {
                let outcome = marker.get("outcome").and_then(Value::as_str).unwrap_or("");
                if outcome == "replied" || outcome == "done" {
                    if let Some(t) = marker.get("turn_id").and_then(Value::as_str) {
                        shared.state.lock().unwrap().suggestion_turn = Some(t.to_string());
                    }
                }
            }
        }
        let _ = shared.state();
        let watch_shared = shared.clone();
        let _ = std::thread::Builder::new()
            .name("freehand-watch".to_string())
            .spawn(move || watch_shared.watch_loop());
        Ok(Controller { inner: shared })
    }

    pub fn session_dir(&self) -> &Path {
        &self.inner.dir
    }

    pub fn dir(&self) -> &Path {
        &self.inner.dir
    }

    pub fn cwd(&self) -> &Path {
        &self.inner.cwd
    }

    pub fn cfg_value(&self) -> Value {
        self.inner.cfg_value_now()
    }

    pub fn workdir(&self) -> PathBuf {
        let cfgv = self.inner.cfg_value_now();
        match cfgv.get("workdir").and_then(Value::as_str) {
            Some(w) if !w.is_empty() => PathBuf::from(w),
            _ => self.inner.cwd.clone(),
        }
    }

    pub fn busy(&self) -> bool {
        self.inner.state.lock().unwrap().busy
    }

    pub fn elsewhere(&self) -> bool {
        self.inner.state.lock().unwrap().elsewhere
    }

    pub fn asked_at(&self) -> f64 {
        self.inner.state.lock().unwrap().asked_at
    }

    pub fn elsewhere_since(&self) -> Option<f64> {
        self.inner.state.lock().unwrap().elsewhere_since
    }

    pub fn doing(&self) -> Option<Value> {
        self.inner.state.lock().unwrap().doing.clone()
    }

    pub fn listeners_count(&self) -> usize {
        self.inner.state.lock().unwrap().listeners.len()
    }

    pub fn seq(&self) -> u64 {
        self.inner.state.lock().unwrap().seq
    }

    pub fn emit(&self, event: Value) {
        self.inner.emit(event);
    }

    pub fn idle(&self) -> Result<(), ControlError> {
        self.inner.idle_check()
    }

    pub fn locked_elsewhere(&self) -> bool {
        self.inner.locked_elsewhere()
    }

    pub fn set_closed(&self) {
        self.inner.state.lock().unwrap().closed = true;
    }

    pub fn cancel_suggestions(&self) {
        self.inner.suggestions.cancel(None);
    }

    pub fn subscribe(&self, after: Option<i64>) -> (Option<Vec<Value>>, mpsc::Receiver<Value>, u64, u64) {
        self.inner.subscribe(after)
    }

    pub fn add_listener(&self, id: u64, listener: Arc<dyn Fn(&Value) + Send + Sync>) {
        self.inner.state.lock().unwrap().listeners.push((id, listener));
    }

    pub fn remove_listener(&self, id: u64) {
        self.inner
            .state
            .lock()
            .unwrap()
            .listeners
            .retain(|(i, _)| *i != id);
    }

    pub fn state(&self) -> Value {
        self.inner.state()
    }

    pub fn send(
        &self,
        text: &str,
        images: &[(String, Vec<u8>)],
        mode: &str,
    ) -> Result<String, ControlError> {
        self.inner.send(text, images, mode)
    }

    pub fn unqueue(&self, text: &str, queue_id: &str) -> Result<(), ControlError> {
        self.inner.unqueue(text, queue_id)
    }

    pub fn interrupt(&self) {
        self.inner.interrupt();
    }

    pub fn shell(&self, command: &str, share: bool) -> Result<Value, ControlError> {
        self.inner.shell(command, share)
    }

    pub fn changes(
        &self,
        commit: Option<&str>,
        to: Option<&str>,
    ) -> Result<Value, ControlError> {
        self.inner.changes(commit, to)
    }

    pub fn undo(&self) -> Result<Value, ControlError> {
        self.inner.undo()
    }

    pub fn revert_files(&self, paths: &[String]) -> Result<Value, ControlError> {
        self.inner.revert_files(paths)
    }

    pub fn rewind_preview(&self, n: usize) -> Result<Value, ControlError> {
        self.inner.rewind_preview(n)
    }

    pub fn rewind(&self, n: usize, what: &str, force: bool) -> Result<Value, ControlError> {
        self.inner.rewind(n, what, force)
    }

    pub fn put_back(&self) -> Result<Value, ControlError> {
        self.inner.put_back()
    }

    pub fn branch(&self, n: usize) -> Result<PathBuf, ControlError> {
        self.inner.branch(n)
    }

    pub fn image_file(&self, raw: &str) -> Result<(Vec<u8>, String), String> {
        self.inner.image_file(raw)
    }

    pub fn context(&self) -> Value {
        self.inner.context()
    }

    pub fn configure(&self, key: &str, value: Value) -> Result<(), ControlError> {
        self.inner.configure(key, value)
    }

    pub fn suggest(&self, turn: &str, cancel: bool) -> Value {
        self.inner.suggest(turn, cancel)
    }

    pub fn replay_after(&self, last_seq: i64) -> Option<Vec<Value>> {
        self.inner.replay_after(last_seq)
    }

    pub fn join_worker(&self) {
        let handle = self.inner.worker.lock().unwrap().take();
        if let Some(h) = handle {
            let _ = h.join();
        }
    }
}

impl crate::acp::Controller for Controller {
    fn session_dir(&self) -> &Path {
        &self.inner.dir
    }

    fn add_listener(&self, id: u64, listener: Arc<dyn Fn(&Value) + Send + Sync>) {
        self.add_listener(id, listener)
    }

    fn remove_listener(&self, id: u64) {
        self.remove_listener(id)
    }

    fn send(&self, text: &str, images: &[(String, Vec<u8>)]) -> Result<(), crate::acp::CreateError> {
        match self.inner.send(text, images, "steer") {
            Ok(_) => Ok(()),
            Err(e) => Err(
                if e.message.starts_with("The model is working on this session in another") {
                    crate::acp::CreateError::Busy
                } else {
                    crate::acp::CreateError::Other
                },
            ),
        }
    }

    fn interrupt(&self) {
        self.inner.interrupt()
    }

    fn join_worker(&self) {
        Controller::join_worker(self)
    }

    fn credentials_problem(&self) -> bool {
        crate::session::credentials_problem(&self.inner.cfg_value_now()).is_some()
    }

    fn locked_elsewhere(&self) -> bool {
        self.inner.locked_elsewhere()
    }

    fn fresh(&self) -> bool {
        self.inner.state.lock().unwrap().fresh
    }

    fn set_mcp_names(&self, names: Vec<String>) {
        self.inner.state.lock().unwrap().mcp_names = Some(names);
    }

    fn set_mcp_refresh(&self, note: String) {
        self.inner.state.lock().unwrap().mcp_refresh = Some(note);
    }

    fn set_closed(&self) {
        self.inner.state.lock().unwrap().closed = true;
    }

    fn suggestions_cancel(&self) {
        self.inner.suggestions.cancel(None);
    }

    fn stop_tail(&self) {
        if let Some(t) = self.inner.state.lock().unwrap().tail.clone() {
            t.store(true, Ordering::SeqCst);
        }
    }

    fn image_file(&self, path: &str) -> Result<(Vec<u8>, String), String> {
        self.inner.image_file(path)
    }
}

/// The ACP factory backed by the real Controller (upstream `acp.run`'s default constructor).
pub struct RealControllerFactory;

impl crate::acp::ControllerFactory for RealControllerFactory {
    fn create(
        &self,
        directory: &Path,
        cwd: &Path,
    ) -> Result<Arc<dyn crate::acp::Controller>, crate::acp::CreateError> {
        Controller::new(directory, cwd)
            .map(|c| Arc::new(c) as Arc<dyn crate::acp::Controller>)
            .map_err(|_| crate::acp::CreateError::Other)
    }
}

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

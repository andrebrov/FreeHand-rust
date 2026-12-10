use crate::config::{self, Config};
use crate::config::Pricing;
use crate::pricing::{self, Usage};
use crate::provider::{self, ProviderError, ProviderKind};
use crate::session;
use crate::tools;
use crate::util;
use crate::VERSION;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const NO_RESULT: &str = "[harness] this tool call has no result: the agent process stopped before it returned";
const RETRY_DELAY_S: f64 = 0.2;
const CONNECTION_RETRY_DELAY_S: f64 = 5.0;

/// The turn was stopped from another thread (`cancel()`): raised through the running call, the tool, and
/// the backoff sleep, and turned into the "cancelled" status at the loop's edge. Upstream raises it out
/// of `submit()`; the Controller's cancelled path (`interrupted()`) is the same either way.
#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// Another Freehand process holds this session's lock and is running its turn.
#[derive(Debug)]
pub struct SessionBusy(pub String);

impl std::fmt::Display for SessionBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for SessionBusy {}

/// The cancel flag and the running command's process group, shared with whoever stops the turn
/// (upstream's `_cancel` event + `_proc` under `_cancel_lock`). `cancel()` sets the flag and kills the
/// registered group; a command registering after the flag is set is killed at once. Cutting an in-flight
/// model response is upstream's socket abort, which the buffered provider here cannot do: the flag is
/// honored at the next step instead.
pub struct CancelState {
    flag: AtomicBool,
    pid: Mutex<Option<i32>>,
}

impl CancelState {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { flag: AtomicBool::new(false), pid: Mutex::new(None) })
    }

    pub fn is_set(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    pub fn clear(&self) {
        self.flag.store(false, Ordering::SeqCst);
    }

    pub fn set(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.kill_proc();
    }

    pub fn set_pid(&self, pid: Option<i32>) {
        *self.pid.lock().unwrap() = pid;
        if pid.is_some() && self.is_set() {
            self.kill_proc();
        }
    }

    pub fn clear_pid(&self, pid: i32) {
        let mut slot = self.pid.lock().unwrap();
        if *slot == Some(pid) {
            *slot = None;
        }
    }

    pub fn kill_proc(&self) {
        let pid = *self.pid.lock().unwrap();
        #[cfg(unix)]
        if let Some(pid) = pid {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        #[cfg(not(unix))]
        let _ = pid;
    }
}

/// Sees what the agent does, for a display: model calls, tools, retries, edits, logs (upstream `observer`).
pub type Observer = Arc<dyn Fn(&str, Value) + Send + Sync>;

/// Sees every streamed provider event (upstream `stream_listener`).
pub type StreamListener = Arc<dyn Fn(&str, &Value) + Send + Sync>;

/// The session lock: held for one `submit()`/`run()`, so two Freehand processes (terminal and browser)
/// cannot run a turn of the same session at once. Upstream's `_session_lock`.
pub struct SessionLock {
    file: Option<fs::File>,
}

impl SessionLock {
    pub fn acquire(state_dir: &Path) -> Result<Self, SessionBusy> {
        let _ = fs::create_dir_all(state_dir);
        let file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(state_dir.join("session.lock"))
            .map_err(|e| SessionBusy(format!("could not open the session lock: {e}")))?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc != 0 {
                let name = state_dir
                    .parent()
                    .and_then(|p| p.file_name())
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                return Err(SessionBusy(format!(
                    "session {name} is already running in another Freehand process"
                )));
            }
        }
        Ok(Self { file: Some(file) })
    }
}

#[cfg(unix)]
impl Drop for SessionLock {
    fn drop(&mut self) {
        if let Some(file) = &self.file {
            use std::os::unix::io::AsRawFd;
            unsafe {
                libc::flock(file.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Meta {
    pub turn: u64,
    pub t0: f64,
    pub status: String,
    pub finish_summary: Option<String>,
    pub model_calls: u64,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cost_usd: f64,
    pub last_context_tokens: u64,
    pub model_latency_s: f64,
    pub throttle_waits: u64,
    pub throttle_wait_s: f64,
    pub tool_calls: u64,
    pub bash_calls: u64,
    pub patches: u64,
    pub images: u64,
    pub restarts: u64,
    pub crashes: u64,
    pub transcript_edits: u64,
    pub config_reloads: u64,
    pub prompt_reloads: u64,
    pub src_hash: String,
    pub transcript_sha: String,
    pub transcript_edit_pending: bool,
    pub version: String,
    pub cost_known: bool,
    pub session_id: String,
    pub auth: Option<String>,
    pub elapsed_s: f64,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Default for Meta {
    fn default() -> Self {
        Self {
            turn: 0,
            t0: util::now(),
            status: "running".into(),
            finish_summary: None,
            model_calls: 0,
            input_tokens: 0,
            cached_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 0,
            reasoning_tokens: 0,
            cost_usd: 0.0,
            last_context_tokens: 0,
            model_latency_s: 0.0,
            throttle_waits: 0,
            throttle_wait_s: 0.0,
            tool_calls: 0,
            bash_calls: 0,
            patches: 0,
            images: 0,
            restarts: 0,
            crashes: 0,
            transcript_edits: 0,
            config_reloads: 0,
            prompt_reloads: 0,
            src_hash: String::new(),
            transcript_sha: String::new(),
            transcript_edit_pending: false,
            version: VERSION.into(),
            cost_known: true,
            session_id: uuid::Uuid::new_v4().simple().to_string(),
            auth: None,
            elapsed_s: 0.0,
            extra: Default::default(),
        }
    }
}

pub struct Agent {
    pub h: PathBuf,
    pub log_dir: PathBuf,
    pub state_dir: PathBuf,
    pub out_dir: PathBuf,
    pub cfg: Config,
    pub prompt: String,
    pub items: Vec<Value>,
    pub transcript_sha: String,
    pub saved_len: usize,
    pub saved_bytes: usize,
    pub edited_pending: bool,
    pub context_est: Option<u64>,
    pub notes: Vec<String>,
    pub meta: Meta,
    pub provider: ProviderKind,
    pub api_key_override: Option<String>,
    pub last_response_was_edited: bool,
    pub max_turns_override: Option<u64>,
    pub pre_bash_hook: Option<std::sync::Arc<dyn Fn(&str) -> Option<String> + Send + Sync>>,
    pub post_bash_hook: Option<std::sync::Arc<dyn Fn(&str, i32, f64) + Send + Sync>>,
    pub observer: Option<Observer>,
    /// Sees every streamed event (upstream `stream_listener`); the display usually rides `observer` instead.
    pub stream_listener: Option<StreamListener>,
    /// The reasoning summary part being streamed (upstream `_summary`).
    pub summary: String,
    /// Summaries finished during the current call, journaled once it succeeds (upstream `_pending_summaries`).
    pub pending_summaries: Vec<String>,
    pub cancel_state: Arc<CancelState>,
    pub inbox: Arc<Mutex<Vec<(String, Vec<Value>)>>>,
    pub steerable: bool,
    pub tools_gate: Option<Arc<AtomicBool>>,
    pub log_to_stderr: bool,
}

impl Agent {
    pub fn new(root: &Path) -> Self {
        let h = root.to_path_buf();
        let log_dir = h.join("log");
        let state_dir = h.join(".state");
        let out_dir = log_dir.join("outputs");
        for dir in [&log_dir, &state_dir, &out_dir] {
            let _ = fs::create_dir_all(dir);
        }
        Self {
            h,
            log_dir,
            state_dir,
            out_dir,
            cfg: Config::default(),
            prompt: String::new(),
            items: vec![],
            transcript_sha: String::new(),
            saved_len: 0,
            saved_bytes: 0,
            edited_pending: false,
            context_est: None,
            notes: vec![],
            meta: Meta::default(),
            provider: ProviderKind::Responses,
            api_key_override: None,
            last_response_was_edited: false,
            max_turns_override: None,
            pre_bash_hook: None,
            post_bash_hook: None,
            observer: None,
            stream_listener: None,
            summary: String::new(),
            pending_summaries: Vec::new(),
            cancel_state: CancelState::new(),
            inbox: Arc::new(Mutex::new(vec![])),
            steerable: false,
            tools_gate: None,
            log_to_stderr: true,
        }
    }

    /// Tell the display what just happened; a display's problem must never stop the agent.
    pub fn observe(&self, kind: &str, data: Value) {
        if let Some(observer) = &self.observer {
            observer(kind, data);
        }
    }

    /// One streamed provider event (upstream `_on_stream`): cancellation is checked first (it raises
    /// out of the stream read), reasoning summaries are gathered for the journal, then the event goes
    /// to the stream listener and the observer as a `stream` event.
    pub fn on_stream(&mut self, kind: &str, data: &Value) -> Result<()> {
        self.check_cancel().map_err(anyhow::Error::from)?;
        if kind == "response.reasoning_summary_text.delta" {
            self.summary.push_str(data.get("delta").and_then(Value::as_str).unwrap_or(""));
        } else if kind == "response.reasoning_summary_part.done" && !self.summary.is_empty() {
            self.pending_summaries.push(self.summary.chars().take(20_000).collect());
            self.summary.clear();
        }
        if let Some(listener) = &self.stream_listener {
            listener(kind, data);
        }
        self.observe("stream", json!({"event": kind, "data": data}));
        Ok(())
    }

    // ---- control from another thread (interactive UI) ------------------------------------------------------------ #

    pub fn reset_cancel(&self) {
        self.cancel_state.clear();
    }

    /// Stop the running turn: kill the running command; the flag is checked at every step of the loop.
    pub fn cancel(&self) {
        self.cancel_state.set();
    }

    pub fn check_cancel(&self) -> std::result::Result<(), Cancelled> {
        if self.cancel_state.is_set() {
            Err(Cancelled)
        } else {
            Ok(())
        }
    }

    fn sleep(&self, seconds: f64) -> std::result::Result<(), Cancelled> {
        let deadline = Instant::now() + Duration::from_secs_f64(seconds.max(0.0));
        loop {
            self.check_cancel()?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(());
            }
            std::thread::sleep(remaining.min(Duration::from_millis(50)));
        }
    }

    /// Keep a whole message for the next model call, with its image parts. Only text-only messages use the
    /// live steering transport upstream; the buffered provider here has none, so everything waits in the
    /// inbox for the next step of the loop.
    pub fn queue_message(&self, text: &str, images: Vec<Value>) {
        self.inbox.lock().unwrap().push((text.to_string(), images));
    }

    /// Messages the running response took in mid-turn: out of the inbox, into the journal where they went in.
    pub fn steered(&self, texts: Vec<String>) {
        {
            let mut inbox = self.inbox.lock().unwrap();
            for text in &texts {
                if let Some(pos) = inbox.iter().position(|(t, parts)| t == text && parts.is_empty()) {
                    inbox.remove(pos);
                }
            }
        }
        for text in &texts {
            self.journal("user", json!({"text": text, "queued": true, "steered": true}));
            self.observe("delivered", json!({"text": text, "steered": true}));
        }
    }

    /// Take back the latest matching queued message. False when it was already delivered (or may already
    /// have been taken by the live transport, which the buffered provider does not have).
    pub fn unqueue(&self, text: &str) -> bool {
        let mut inbox = self.inbox.lock().unwrap();
        match inbox.iter().rposition(|(t, _)| t == text) {
            Some(pos) => {
                inbox.remove(pos);
                true
            }
            None => false,
        }
    }

    /// Take queued messages with their image parts, in delivery order.
    pub fn take_pending(&self, limit: Option<usize>) -> Vec<(String, Vec<Value>)> {
        let mut inbox = self.inbox.lock().unwrap();
        let n = limit.map(|l| l.min(inbox.len())).unwrap_or(inbox.len());
        inbox.drain(..n).collect()
    }

    pub fn take_inbox(&self) -> Vec<String> {
        self.take_pending(None).into_iter().map(|(t, _)| t).collect()
    }

    /// Between turns: take up what another Freehand process did with this session since this one last
    /// saved it (its transcript and, with it, its hash in meta.json).
    pub fn sync(&mut self) -> bool {
        let disk = util::read_json(&self.state_dir.join("meta.json")).ok().flatten();
        let theirs = disk
            .as_ref()
            .and_then(|d| d.get("transcript_sha"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        let Some(theirs) = theirs else { return false };
        if theirs == self.transcript_sha {
            return false;
        }
        match fs::read(self.h.join("transcript.json")) {
            Ok(raw) if util::sha(&raw) == theirs => {}
            _ => return false,
        }
        self.load_state();
        self.context_est = None;
        true
    }

    pub fn load_config(&mut self) {
        let path = self.h.join("config.json");
        match Config::load(&path) {
            Ok(cfg) => {
                self.max_turns_override = cfg.max_turns;
                self.cfg = cfg;
                // Upstream fills the model's context window at session start (`model_changes`).
                if self.cfg.context_window.is_none() {
                    self.cfg.context_window = crate::session::context_window(&self.cfg.model, None);
                }
                self.provider = ProviderKind::from_config(&self.cfg);
            }
            Err(e) => {
                self.notes.push(format!("[harness] config.json is not valid JSON ({e}); the previous settings stay in effect."));
            }
        }
    }

    pub fn load_prompt(&mut self) {
        let path = self.h.join("prompt.md");
        let raw = fs::read_to_string(&path).unwrap_or_else(|_| {
            let default = if path.exists() { "" } else { "You are a coding agent.\n" };
            if !path.exists() {
                let _ = fs::write(&path, default);
            }
            default.to_string()
        });
        self.prompt = raw
            .replace("{transcript_path}", &self.h.join("transcript.json").display().to_string())
            .replace("{image_part}", self.provider.image_part());
    }

    pub fn start(&mut self) -> bool {
        let resumed = self.load_state();
        self.load_config();
        self.provider = ProviderKind::from_config(&self.cfg);
        self.load_prompt();
        if resumed {
            self.repair_tool_pairs();
        }
        resumed
    }

    pub fn load_state(&mut self) -> bool {
        let meta_path = self.state_dir.join("meta.json");
        let mut resumed = false;
        if let Ok(Some(value)) = util::read_json(&meta_path) {
            if let Ok(meta) = serde_json::from_value::<Meta>(value) {
                self.meta = meta;
                resumed = true;
            }
        }
        if let Ok(Some(value)) = util::read_json(&self.h.join("transcript.json")) {
            if let Some(items) = value.get("items").and_then(Value::as_array) {
                self.items = items.clone();
                resumed = true;
            }
        } else if let Ok(Some(value)) = util::read_json(&self.h.join("transcript.last_good.json")) {
            if let Some(items) = value.get("items").and_then(Value::as_array) {
                self.items = items.clone();
            }
        }
        self.saved_len = self.items.len();
        if let Ok(raw) = fs::read(self.h.join("transcript.json")) {
            self.transcript_sha = util::sha(&raw);
            self.saved_bytes = raw.len();
        }
        if self.meta.session_id.is_empty() {
            self.meta.session_id = uuid::Uuid::new_v4().simple().to_string();
        }
        resumed
    }

    pub fn save_meta(&mut self) {
        self.meta.transcript_edit_pending = self.edited_pending;
        self.meta.transcript_sha = self.transcript_sha.clone();
        self.meta.elapsed_s = ((util::now() - self.meta.t0) * 10.0).round() / 10.0;
        let _ = util::write_json(&self.state_dir.join("meta.json"), &serde_json::to_value(&self.meta).unwrap_or_else(|_| json!({})));
    }

    pub fn save_transcript(&mut self, good: bool) {
        self.meta.transcript_edit_pending = self.edited_pending;
        let value = json!({"items": self.items});
        if let Ok(raw) = util::write_json(&self.h.join("transcript.json"), &value) {
            self.saved_bytes = raw.len();
            self.transcript_sha = util::sha(&raw);
            self.saved_len = self.items.len();
            self.meta.transcript_sha = self.transcript_sha.clone();
            if good && !self.edited_pending {
                let _ = util::atomic_copy(&self.h.join("transcript.json"), &self.state_dir.join("transcript.last_good.json"));
            }
        }
    }

    pub fn load_transcript_if_edited(&mut self, when: &str) {
        let path = self.h.join("transcript.json");
        let raw = match fs::read(&path) {
            Ok(raw) => raw,
            Err(_) => return,
        };
        if util::sha(&raw) == self.transcript_sha {
            return;
        }
        let tail: Vec<Value> = self.items.iter().skip(self.saved_len).cloned().collect();
        let parsed: Result<Value, _> = serde_json::from_slice(&raw);
        let items = match parsed {
            Ok(data) => match data.get("items").and_then(Value::as_array) {
                Some(items) if items.iter().all(Value::is_object) => items.clone(),
                _ => {
                    self.notes.push("[harness] transcript.json was edited but could not be loaded; the previous transcript is used.".into());
                    self.transcript_sha = util::sha(&raw);
                    return;
                }
            },
            Err(e) => {
                self.notes.push(format!("[harness] transcript.json was edited but could not be loaded ({e}); the previous transcript is used."));
                self.transcript_sha = util::sha(&raw);
                return;
            }
        };
        let before = self.saved_len;
        let old: Vec<Value> = self.items.iter().take(before).cloned().collect();
        let t0 = self.context_est.or(Some(self.meta.last_context_tokens)).filter(|t| *t > 0);
        let t1 = util::estimate_tokens(&old, &items, t0);
        self.context_est = t1;
        self.items = items.clone();
        self.items.extend(tail.clone());
        let bytes_before = self.saved_bytes;
        self.transcript_sha = util::sha(&raw);
        self.saved_bytes = raw.len();
        self.edited_pending = true;
        self.meta.transcript_edits += 1;
        self.journal("transcript_edit", json!({
            "when": when, "items_before": before, "items_after": items.len(), "tail": tail.len(),
            "bytes_before": bytes_before, "bytes_after": raw.len(),
            "tokens_before": t0, "tokens_after_est": t1,
            "images_before": Value::Null, "images_after": Value::Null, "viewed": Value::Null,
        }));
        self.observe("transcript_edit", json!({
            "when": when, "before": before, "after": items.len(),
            "bytes_before": bytes_before, "bytes_after": raw.len(),
            "tokens_before": t0, "tokens_after_est": t1,
            "images_before": Value::Null, "images_after": Value::Null, "viewed": Value::Null,
        }));
        let kept = if tail.is_empty() { String::new() } else { format!("; the {} items of the current turn were appended after them", tail.len()) };
        self.notes.push(format!("[harness] loaded your edited transcript.json ({before} -> {} items{kept}).", items.len()));
    }

    pub fn append_note(&mut self, text: &str) {
        self.items.push(provider::note(self.provider, text));
    }

    pub fn flush_notes(&mut self) {
        if !self.notes.is_empty() {
            let joined = self.notes.join("\n");
            self.notes.clear();
            self.append_note(&joined);
        }
    }

    pub fn repair_tool_pairs(&mut self) -> usize {
        let added = provider::pair_calls(self.provider, &mut self.items, NO_RESULT);
        if added > 0 {
            self.notes.push(format!("[harness] {added} tool call(s) had no result because the agent process stopped before they returned; each got an error result. Re-run them if still needed."));
            self.journal("tool_result_repair", json!({"added": added}));
            self.save_transcript(true);
            self.save_meta();
        }
        added
    }

    /// A response a safety classifier stopped ends the turn: none of it is kept in the transcript
    /// or run, and the request is not retried or sent to another model. Returns what the person
    /// is told, or `None` when the response is not a refusal (upstream `handle_refusal`; the
    /// call-trace note has no counterpart yet — this agent writes no call traces).
    pub fn handle_refusal(&self, resp: &Value) -> Option<String> {
        let mut details = resp.get("refusal").filter(|v| !v.is_null()).cloned();
        if details.is_none() {
            if let Some(output) = resp.get("output").and_then(Value::as_array) {
                for item in output {
                    if item.get("type").and_then(Value::as_str) == Some("message")
                        && item
                            .get("content")
                            .and_then(Value::as_array)
                            .map(|parts| parts.iter().any(|p| p.get("type").and_then(Value::as_str) == Some("refusal")))
                            .unwrap_or(false)
                    {
                        details = Some(json!({"type": "refusal"}));
                        break;
                    }
                }
            }
        }
        let details = details?;
        let category = details
            .get("category")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
            .map(str::to_string);
        let discarded = resp.get("output").and_then(Value::as_array).map(|o| o.len()).unwrap_or(0);
        self.journal("refusal", json!({"details": details, "discarded_blocks": discarded}));
        self.log(&format!(
            "classifier refusal [{}] on {}: stopped",
            category.as_deref().unwrap_or("unknown"),
            self.cfg.model
        ));
        let mut told = "the model's safety classifier declined this turn".to_string();
        if let Some(category) = &category {
            told.push_str(&format!(" ({category})"));
        }
        told.push_str("; nothing from that response was kept or run");
        Some(told)
    }

    pub fn journal(&self, kind: &str, fields: Value) {
        let mut entry = serde_json::Map::new();
        entry.insert("ts".into(), json!((util::now() * 1000.0).round() / 1000.0));
        entry.insert("turn".into(), json!(self.meta.turn));
        entry.insert("kind".into(), json!(kind));
        if let Some(obj) = fields.as_object() {
            for (k, v) in obj {
                entry.insert(k.clone(), v.clone());
            }
        }
        let line = serde_json::to_string(&Value::Object(entry)).unwrap_or_else(|_| "{}".into()) + "\n";
        let _ = fs::OpenOptions::new().create(true).append(true).open(self.log_dir.join("journal.jsonl"))
            .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
    }

    pub fn status_line(&self) -> String {
        let m = &self.meta;
        let cost = if m.cost_known { format!(" | ${:.2}", m.cost_usd) } else { String::new() };
        let window = self.cfg.context_window.map(|w| format!(" / {w}")).unwrap_or_default();
        format!(
            "[harness] turn {} | context {}{window} tokens | total in {} (cached {}) out {}{} | {:.1} min elapsed",
            m.turn,
            m.last_context_tokens,
            m.input_tokens,
            m.cached_tokens,
            m.output_tokens,
            cost,
            (util::now() - m.t0) / 60.0
        )
    }

    pub fn finish(&mut self, status: &str, summary: &str) {
        self.meta.status = status.into();
        self.meta.finish_summary = Some(summary.into());
        let _ = fs::create_dir_all(&self.log_dir);
        let _ = fs::write(self.log_dir.join("result.md"), format!("# {status}\n\n{summary}\n"));
        self.journal("finish", json!({"status": status, "summary": summary.chars().take(2000).collect::<String>()}));
        self.save_transcript(true);
        self.save_meta();
        self.log(&format!("finished: {status} after {} turns, ${:.2}", self.meta.turn, self.meta.cost_usd));
    }

    pub fn log(&self, msg: &str) {
        let line = format!("{} {msg}", chrono::Local::now().format("%H:%M:%S"));
        let _ = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_dir.join("harness.log"))
            .and_then(|mut f| std::io::Write::write_all(&mut f, format!("{line}\n").as_bytes()));
        if self.log_to_stderr {
            eprintln!("{line}");
        }
        self.observe("log", json!({"message": msg}));
    }

    pub fn account(&mut self, response: &Value, latency_s: f64) {
        let usage = Usage::from_response(response);
        let configured: Option<&Pricing> = self.cfg.pricing_per_token.as_ref();
        let (cost, known) = pricing::estimate_cost(&self.cfg.model, configured, &usage);
        self.meta.cost_known = known;
        self.meta.model_calls += 1;
        self.meta.input_tokens += usage.input;
        self.meta.cached_tokens += usage.cached;
        self.meta.cache_write_tokens += usage.cache_write;
        self.meta.output_tokens += usage.output;
        self.meta.reasoning_tokens += usage.reasoning;
        if known {
            self.meta.cost_usd = (self.meta.cost_usd + cost * 1e6).round() / 1e6;
        }
        self.meta.last_context_tokens = usage.input;
        self.context_est = None;
        self.meta.model_latency_s = (self.meta.model_latency_s + latency_s * 10.0).round() / 10.0;
        self.journal("model_call", json!({
            "model": response.get("model").cloned().unwrap_or(Value::Null),
            "request_model": self.cfg.model,
            "status": response.get("status").cloned().unwrap_or(Value::Null),
            "input_tokens": usage.input,
            "cached_tokens": usage.cached,
            "cache_write_tokens": usage.cache_write,
            "output_tokens": usage.output,
            "reasoning_tokens": usage.reasoning,
            "cost_usd": if known { json!(cost) } else { Value::Null },
            "latency_s": latency_s,
            "incomplete": response.get("incomplete_details").cloned().unwrap_or(Value::Null),
        }));
    }

    /// Wait before retrying a failed model call (upstream `_backoff`): say so, show the display a retry
    /// event, then sleep — cancellable. False when the configured retry budget is spent.
    fn backoff(
        &mut self,
        wait: f64,
        reason: &str,
        status: Option<u16>,
        detail: &str,
        layer: &str,
        max_retries: Option<u64>,
        attempt: u64,
        waited: &mut f64,
    ) -> std::result::Result<bool, Cancelled> {
        if let Some(budget) = self.cfg.retry_budget_s {
            if *waited + wait > budget {
                return Ok(false);
            }
        }
        self.log(&format!("model call failed ({reason}); retrying in {wait}s ({layer} retry {})", attempt + 1));
        self.observe("retry", json!({
            "reason": reason, "status": status, "wait_s": wait, "attempt": attempt + 1,
            "detail": detail.chars().take(2000).collect::<String>(), "layer": layer,
            "max_retries": max_retries, "retry_at": util::now() + wait,
            "waiting_for_network": layer == "connection",
        }));
        self.sleep(wait)?;
        *waited += wait;
        if status == Some(429) || status.map(|s| s >= 500).unwrap_or(false) {
            self.meta.throttle_waits += 1;
            self.meta.throttle_wait_s += wait;
        }
        Ok(true)
    }

    pub fn call_model(&mut self) -> Result<Value> {
        let plan = self.cfg.auth == "chatgpt";
        let body = provider::request_body(self.provider, &self.cfg, &self.prompt, &self.items, &self.meta.session_id, plan);
        let key = self.api_key_override.clone().or_else(|| provider::api_key(&self.cfg));
        let started = Instant::now();
        let mut retries = 0u32;
        let mut connection_retries = 0u32;
        let mut waited = 0.0f64;
        loop {
            self.check_cancel()?;
            self.summary.clear();
            self.pending_summaries.clear();
            let (provider_kind, cfg, session_id) = (self.provider, self.cfg.clone(), self.meta.session_id.clone());
            let sent = provider::send(provider_kind, &cfg, &session_id, key.as_deref(), plan, &body, |event, data| {
                self.on_stream(event, data)
            });
            match sent {
                Ok(response) => {
                    let latency = started.elapsed().as_secs_f64();
                    let mut response = response;
                    response["_latency_s"] = json!(latency);
                    self.meta.auth = Some(if key.is_some() { "api_key" } else { "none" }.into());
                    for text in std::mem::take(&mut self.pending_summaries) {
                        self.journal("reasoning", json!({"text": text}));
                    }
                    return Ok(response);
                }
                Err(e) => {
                    if e.downcast_ref::<Cancelled>().is_some() {
                        return Err(e);
                    }
                    let text = e.to_string();
                    let (status, retry_after, retryable, detail) = if let Some(pe) = e.downcast_ref::<ProviderError>() {
                        match pe {
                            ProviderError::Http { status, retry_after, body } => (*status, *retry_after, retryable_status(*status, body), body.clone()),
                            ProviderError::Stream { code, body } => {
                                let retryable = !matches!(code.as_str(), "context_length_exceeded" | "invalid_request_error");
                                (200, None, retryable, body.clone())
                            }
                            ProviderError::Interrupted(_) => (200, None, true, text.clone()),
                            ProviderError::Unsupported(_) => (400, None, false, text.clone()),
                        }
                    } else {
                        (0, None, true, text.clone())
                    };
                    if !retryable {
                        return Err(e);
                    }
                    if retries >= self.cfg.stream_max_retries && connection_retries > 0 {
                        return Err(e);
                    }
                    let is_connection = status == 0;
                    if is_connection && self.cfg.unbounded_connection_retries {
                        let wait = (CONNECTION_RETRY_DELAY_S * 2f64.powi(connection_retries.min(4) as i32)).min(60.0);
                        if !self.backoff(wait, &text, None, &detail, "connection", None, connection_retries as u64, &mut waited)? {
                            return Err(e);
                        }
                        connection_retries += 1;
                        continue;
                    }
                    if retries >= self.cfg.stream_max_retries {
                        return Err(e);
                    }
                    let wait = retry_after.unwrap_or_else(|| (1.0 * 2f64.powi(retries.min(5) as i32)).min(10.0));
                    if !self.backoff(wait, &text, Some(status), &detail, "stream", Some(self.cfg.stream_max_retries as u64), retries as u64, &mut waited)? {
                        return Err(e);
                    }
                    retries += 1;
                }
            }
        }
    }

    fn tool_bash(&mut self, args: &Value, k: usize) -> Result<String> {
        if let Some(gate) = &self.tools_gate {
            while !gate.load(Ordering::SeqCst) {
                self.check_cancel()?;
                std::thread::sleep(Duration::from_millis(200));
            }
        }
        let command = args.get("command").and_then(Value::as_str).unwrap_or("").to_string();
        let raw_timeout = args.get("timeout_s").cloned().unwrap_or(Value::Null);
        let timeout: u64 = if raw_timeout.is_null() {
            self.cfg.bash_timeout_s
        } else {
            let parsed = match &raw_timeout {
                Value::Number(n) => n.as_f64(),
                Value::String(s) => s.trim().parse::<f64>().ok(),
                _ => None,
            };
            match parsed {
                Some(f) if f.is_finite() => f as u64,
                _ => {
                    let shown: String = crate::export::py_json_dumps_utf8(&raw_timeout).chars().take(200).collect();
                    return Ok(format!("bash: timeout_s must be a number of seconds, got {shown}; the command was not run"));
                }
            }
        };
        if timeout < 1 || timeout > 86400 {
            return Ok(format!("bash: timeout_s must be between 1 and 86400 seconds, got {timeout}; the command was not run"));
        }
        // pre_bash hook: if it returns a reason, block the command
        if let Some(hook) = &self.pre_bash_hook {
            if let Some(reason) = hook(&command) {
                return Ok(format!("bash: blocked by hook: {reason}"));
            }
        }
        let outfile = self.out_dir.join(format!("t{:03}_c{}.txt", self.meta.turn, k));
        let cwd = self.cfg.workdir.clone();
        let mut env: BTreeMap<String, String> = std::env::vars().collect();
        let filtered = tools::filter_env(&env, self.cfg.shell_environment_policy.as_ref());
        env = filtered;
        env.insert("FREEHAND_SESSION".into(), self.h.display().to_string());
        let result = tools::bash(&command, timeout, Path::new(&cwd), env, &outfile, self.cfg.tool_output_max_chars, Some(&self.cancel_state))?;
        self.check_cancel()?; // cancel() killed it: the turn ends, the output is not shown to the model
        // post_bash hook: observational only
        if let Some(hook) = &self.post_bash_hook {
            hook(&command, result.exit_code, result.duration_s);
        }
        self.meta.bash_calls += 1;
        self.journal("tool_result", json!({
            "tool": "bash", "exit_code": result.exit_code, "killed": result.killed,
            "duration_s": (result.duration_s * 10.0).round() / 10.0, "chars": result.chars, "output": result.output_file,
        }));
        Ok(result.text)
    }

    pub fn run_turn(&mut self, interactive: bool) -> (String, String) {
        // Keep session-wide turn numbers while giving each run its own loop budget.
        let start_turn = self.meta.turn;
        let mut empty_replies = 0u32;
        loop {
            if self.meta.turn - start_turn >= self.max_turns_override.unwrap_or(u64::MAX) {
                return ("stopped_max_turns".into(), format!("max_turns={} reached", self.max_turns_override.unwrap_or(0)));
            }
            if let Some(limit) = self.cfg.max_cost_usd {
                if self.meta.cost_usd >= limit {
                    return ("stopped_max_cost".into(), format!("max_cost_usd={limit} reached"));
                }
            }
            if self.check_cancel().is_err() {
                return ("cancelled".into(), String::new());
            }
            self.load_transcript_if_edited("before the call");
            self.flush_notes();
            for (text, images) in self.take_pending(None) {
                self.items.push(provider::user_parts(self.provider, &text, &images));
                self.journal("user", json!({"text": text, "queued": true, "images": images.len()}));
                self.observe("delivered", json!({"text": text, "images": images}));
            }
            self.meta.turn += 1;
            self.observe("model_call", json!({"turn": self.meta.turn, "items": self.items.len()}));
            let response = match self.call_model() {
                Ok(resp) => resp,
                Err(e) => {
                    if e.downcast_ref::<Cancelled>().is_some() {
                        return ("cancelled".into(), String::new());
                    }
                    let summary = self.failure_text(&e);
                    if let Some(pe) = e.downcast_ref::<ProviderError>() {
                        match pe {
                            ProviderError::Http { status, body, .. } => {
                                if *status == 400 && body.contains("context") {
                                    return ("context_full".into(), summary);
                                }
                            }
                            ProviderError::Stream { code, .. } if code == "context_length_exceeded" => {
                                return ("context_full".into(), summary);
                            }
                            _ => {}
                        }
                    }
                    return ("error".into(), summary);
                }
            };
            self.account(&response, response.get("_latency_s").and_then(Value::as_f64).unwrap_or(0.0));
            self.edited_pending = false;
            self.last_response_was_edited = false;
            if let Some(refused) = self.handle_refusal(&response) {
                self.save_transcript(true);
                self.save_meta();
                return ("stopped_refusal".into(), refused);
            }
            let (new_items, calls, reply) = provider::digest(self.provider, &response, self.cfg.keep_reasoning_items);
            if calls.is_empty() && reply.trim().is_empty() && response.get("status").and_then(Value::as_str) != Some("incomplete") {
                empty_replies += 1;
                self.items.extend(new_items.into_iter().filter(|i| i.get("role").and_then(Value::as_str) == Some("user")));
                self.save_transcript(true);
                self.save_meta();
                if empty_replies >= 3 {
                    return ("error".into(), "the model returned no assistant text or tool calls in 3 consecutive responses; no final answer was received".into());
                }
                self.log(&format!("model returned no assistant text or tool calls; retrying in {RETRY_DELAY_S}s ({empty_replies}/2)"));
                self.observe("retry", json!({
                    "reason": "the model sent an empty reply", "status": Value::Null,
                    "wait_s": RETRY_DELAY_S, "attempt": empty_replies, "max_retries": 2,
                    "layer": "empty", "retry_at": util::now() + RETRY_DELAY_S,
                    "waiting_for_network": false,
                }));
                if self.sleep(RETRY_DELAY_S).is_err() {
                    return ("cancelled".into(), String::new());
                }
                continue;
            }
            empty_replies = 0;
            self.items.extend(new_items);
            if response.get("status").and_then(Value::as_str) == Some("incomplete") {
                self.notes.push(format!("[harness] the model response was cut off: {}", response.get("incomplete_details").cloned().unwrap_or(Value::Null)));
            }
            if !reply.is_empty() {
                self.journal("assistant", json!({"text": reply}));
            }
            for (idx, call) in calls.iter().enumerate() {
                let k = idx + 1;
                if self.check_cancel().is_err() {
                    return ("cancelled".into(), String::new());
                }
                let name = call.name.clone().unwrap_or_default();
                let (args, mut result): (Value, Option<String>) = match serde_json::from_str::<Value>(&call.arguments) {
                    Ok(v) => (v, None),
                    Err(e) => (json!({}), Some(format!("{name}: arguments are not valid JSON ({e})"))),
                };
                if result.is_none() {
                    if let Err(msg) = tools::validate_args(&name, &args) {
                        result = Some(msg);
                    }
                }
                self.meta.tool_calls += 1;
                self.journal("tool_call", json!({"tool": name, "args": crate::export::py_json_dumps_utf8(&args)}));
                let output = if name == "bash" && result.is_none() {
                    json!(self.out_dir.join(format!("t{:03}_c{}.txt", self.meta.turn, k)).display().to_string())
                } else {
                    Value::Null
                };
                self.observe("tool_start", json!({"name": name, "args": args, "output": output}));
                if result.is_none() {
                    result = Some(match name.as_str() {
                        "bash" => match self.tool_bash(&args, k) {
                            Ok(r) => r,
                            Err(e) if e.downcast_ref::<Cancelled>().is_some() => {
                                return ("cancelled".into(), String::new());
                            }
                            Err(e) => {
                                let r = format!("{name}: the tool call failed ({e})");
                                self.journal("tool_error", json!({"tool": name, "error": r.chars().take(3000).collect::<String>()}));
                                r
                            }
                        },
                        _ => format!("unknown tool {name}"),
                    });
                }
                let result = result.unwrap();
                let result_chars = result.chars().count();
                self.items.push(provider::tool_result(self.provider, call.call_id.as_deref(), &result));
                self.observe("tool_end", json!({"name": name, "args": args, "result": result}));
                self.log(&format!("tool {name} -> {result_chars} chars"));
            }
            self.load_transcript_if_edited("mid-turn");
            self.flush_notes();
            if self.cfg.status_line {
                let line = self.status_line();
                self.append_note(&line);
            }
            self.save_transcript(true);
            self.save_meta();
            self.log(&format!("{} | {} tool calls | {} items", self.status_line().trim_start_matches("[harness] "), calls.len(), self.items.len()));
            if calls.is_empty() && response.get("status").and_then(Value::as_str) != Some("incomplete") {
                if self.meta.turn - start_turn >= self.max_turns_override.unwrap_or(u64::MAX) {
                    return ("stopped_max_turns".into(), format!("max_turns={} reached", self.max_turns_override.unwrap_or(0)));
                }
                return (if interactive { "replied".into() } else { "done".into() }, reply);
            }
        }
    }

    fn failure_text(&self, error: &anyhow::Error) -> String {
        format!("model call failed: {error}")
    }

    pub fn run(&mut self) -> Result<i32> {
        let _lock = SessionLock::acquire(&self.state_dir)?;
        let resumed = self.start();
        if !resumed {
            let task = fs::read_to_string(self.h.join("task.md")).unwrap_or_else(|_| "No task given.".into());
            self.items = vec![provider::user(self.provider, &task)];
            self.save_transcript(true);
            self.log(&format!("start: model={} effort={} api={}", self.cfg.model, self.cfg.reasoning_effort, self.cfg.api_base));
        } else {
            self.log(&format!("resumed at turn {} ({} items)", self.meta.turn, self.items.len()));
        }
        let (status, summary) = self.run_turn(false);
        let code = if status == "error" || status == "stopped_usage_limit" { 1 } else { 0 };
        self.finish(&status, &summary);
        Ok(code)
    }

    /// Interactive, between turns: something the person shares without asking for a turn (e.g. `!command`).
    pub fn add_user_context(&mut self, text: &str) {
        self.load_transcript_if_edited("between turns");
        self.items.push(provider::user(self.provider, text));
        self.journal("user", json!({"text": text, "context_only": true}));
        self.save_transcript(true);
    }

    /// Interactive: add the person's message (and any images) and run one turn. Returns (status, summary or
    /// reply text); status "cancelled" when stopped from another thread (upstream raises `Cancelled`).
    pub fn submit(&mut self, text: &str, images: Vec<Value>, clear_cancel: bool) -> std::result::Result<(String, String), SessionBusy> {
        let _lock = SessionLock::acquire(&self.state_dir)?;
        if clear_cancel {
            self.reset_cancel();
        }
        if self.check_cancel().is_err() {
            return Ok(("cancelled".into(), String::new()));
        }
        self.sync();
        self.load_transcript_if_edited("between turns");
        self.flush_notes();
        self.items.push(provider::user_parts(self.provider, text, &images));
        self.journal("user", json!({"text": text, "images": images.len()}));
        self.meta.status = "running".into();
        self.save_transcript(true);
        let (status, summary) = self.run_turn(true);
        let replied = status == "replied" || status == "done";
        self.meta.status = if replied { "idle".into() } else { status.clone() };
        self.meta.finish_summary = if replied { None } else { Some(summary.clone()) };
        if status == "error" {
            self.journal("turn_end", json!({"status": status, "summary": summary}));
        }
        self.save_meta();
        Ok((status, summary))
    }

    /// The person stopped the turn. Close tool calls left without a result so the transcript stays valid.
    pub fn interrupted(&mut self) {
        for call_id in provider::open_calls(self.provider, &self.items) {
            let item = provider::tool_result(self.provider, call_id.as_deref(), "[interrupted by the user before this finished]");
            self.items.push(item);
        }
        self.notes.push("[harness] the user interrupted your previous turn.".into());
        self.journal("interrupt", json!({}));
        self.meta.status = "idle".into();
        self.reset_cancel();
        self.save_transcript(true);
        self.save_meta();
    }

    /// Move the session to another API's transcript format. The cross-provider transcript conversion
    /// (`providers.convert`) is not ported yet, so this fails the way upstream does for a pair it cannot
    /// convert; the Controller turns that into the message the person sees.
    pub fn switch_api(&mut self, _model: &str, provider: &str, _settings: &Value) -> std::result::Result<(), String> {
        Err(format!(
            "a session cannot move from {} to {provider}; start a new one with /new",
            self.provider.name()
        ))
    }
}

fn retryable_status(status: u16, body: &str) -> bool {
    if matches!(status, 408 | 409 | 429) || status >= 500 {
        return true;
    }
    let lower = body.to_lowercase();
    lower.contains("rate_limit") || lower.contains("timeout") || lower.contains("connection")
}

pub fn default_session_root() -> PathBuf {
    std::env::var_os("FREEHAND_SESSION")
        .map(PathBuf::from)
        .unwrap_or_else(|| config::home().join("sessions").join("current"))
}

#[allow(dead_code)]
fn _session_title(root: &Path) -> String {
    session::title(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn on_stream_gathers_summaries_and_observes() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = Agent::new(&dir.path().join("session"));
        let heard: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let heard2 = heard.clone();
        agent.stream_listener = Some(Arc::new(move |kind: &str, _data: &Value| {
            heard2.lock().unwrap().push(kind.to_string());
        }));
        let observed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let observed2 = observed.clone();
        agent.observer = Some(Arc::new(move |kind: &str, data: Value| {
            if kind == "stream" {
                observed2.lock().unwrap().push(data.get("event").and_then(Value::as_str).unwrap_or("").to_string());
            }
        }));
        agent.on_stream("response.reasoning_summary_part.added", &json!({})).unwrap();
        agent.on_stream("response.reasoning_summary_text.delta", &json!({"delta": "**Title** body"})).unwrap();
        agent.on_stream("response.output_text.delta", &json!({"delta": "hi"})).unwrap();
        agent.on_stream("response.reasoning_summary_part.done", &json!({})).unwrap();
        assert_eq!(agent.summary, "");
        assert_eq!(agent.pending_summaries, vec!["**Title** body".to_string()]);
        assert_eq!(
            *heard.lock().unwrap(),
            [
                "response.reasoning_summary_part.added",
                "response.reasoning_summary_text.delta",
                "response.output_text.delta",
                "response.reasoning_summary_part.done",
            ]
        );
        assert_eq!(observed.lock().unwrap().len(), 4);
        agent.cancel();
        let err = agent.on_stream("response.output_text.delta", &json!({"delta": "x"})).unwrap_err();
        assert!(err.downcast_ref::<Cancelled>().is_some(), "{err}");
    }

    #[test]
    fn handle_refusal_top_level_details_with_category() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = Agent::new(&dir.path().join("session"));
        agent.cfg.model = "fake".into();
        let resp = json!({
            "refusal": {"type": "refusal", "category": "bioweapons"},
            "output": [{"type": "message", "content": [{"type": "refusal", "refusal": "nope"}]}],
        });
        let told = agent.handle_refusal(&resp).unwrap();
        assert_eq!(
            told,
            "the model's safety classifier declined this turn (bioweapons); nothing from that response was kept or run"
        );
        let journal = std::fs::read_to_string(agent.log_dir.join("journal.jsonl")).unwrap();
        assert!(journal.contains("\"kind\":\"refusal\""), "{journal}");
        assert!(journal.contains("\"discarded_blocks\":1"), "{journal}");
        assert!(journal.contains("\"category\":\"bioweapons\""), "{journal}");
    }

    #[test]
    fn handle_refusal_output_part_without_details_and_none_for_plain_reply() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = Agent::new(&dir.path().join("session"));
        agent.cfg.model = "fake".into();
        let resp = json!({
            "output": [{"type": "message", "content": [{"type": "refusal", "refusal": "nope"}]}],
        });
        assert_eq!(
            agent.handle_refusal(&resp).unwrap(),
            "the model's safety classifier declined this turn; nothing from that response was kept or run"
        );
        let plain = json!({
            "output": [{"type": "message", "content": [{"type": "output_text", "text": "hi"}]}],
        });
        assert_eq!(agent.handle_refusal(&plain), None);
        let null_refusal = json!({"refusal": Value::Null, "output": []});
        assert_eq!(agent.handle_refusal(&null_refusal), None);
    }
}

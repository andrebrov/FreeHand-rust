use crate::config::{self, Config};
use crate::config::Pricing;
use crate::pricing::{self, Usage};
use crate::convert;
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
/// Upstream `USAGE_LIMIT_CODE`: the stream/HTTP error code for a plan usage limit.
const USAGE_LIMIT_CODE: &str = "subscription_sharing_usage_limit_exceeded";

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
    /// Seconds waited between retries of the current/last model call (upstream `_retry_waited`,
    /// carried on the error as `retried_s`); `failure_text` reports it.
    pub retry_waited_s: f64,
    /// How the person signs in again where they are (upstream `login_hint`): "`freehand login`"
    /// headless, "/login" in the TUI.
    pub login_hint: String,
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
            retry_waited_s: 0.0,
            login_hint: "`freehand login`".into(),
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
                let compaction = cfg.extra.get("compaction").cloned().unwrap_or(Value::Null);
                if let Err(msg) = crate::compaction::validate(&compaction) {
                    self.notes.push(format!("[harness] config.json is not valid JSON ({msg}); the previous settings stay in effect."));
                    return;
                }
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

    /// The tool list the next request would carry (upstream `agent.tools`): the `tools` of the body
    /// `call_model` builds, for token estimates and request fingerprints.
    fn tools_value(&self) -> Value {
        provider::request_body(self.provider, &self.cfg, &self.prompt, &[], &self.meta.session_id, false)
            .get("tools")
            .cloned()
            .unwrap_or(Value::Null)
    }

    /// Where the items stood at the last accounted call (upstream `usage_checkpoint`): if they are
    /// unchanged since, the accounted token count is exact and only the tail needs estimating.
    pub fn usage_checkpoint(&self) -> Value {
        json!({
            "count": self.items.len(),
            "prefix": crate::compaction::fingerprint(&Value::Array(self.items.clone())),
            "request": crate::compaction::fingerprint(&json!([
                self.cfg.model.clone(), self.provider.name(), self.prompt.clone(), self.tools_value()
            ])),
        })
    }

    /// Tokens the next request would carry (upstream `context_tokens`): the accounted baseline plus
    /// the estimated tail when the prefix still matches it, else a full estimate.
    pub fn context_tokens(&self) -> i64 {
        let baseline = self.meta.extra.get("compaction_usage");
        let count = baseline.and_then(|b| b.get("count")).and_then(Value::as_i64).unwrap_or(0);
        let tokens = baseline.and_then(|b| b.get("tokens")).and_then(Value::as_i64).unwrap_or(0);
        let request_now = || {
            crate::compaction::fingerprint(&json!([
                self.cfg.model.clone(), self.provider.name(), self.prompt.clone(), self.tools_value()
            ]))
        };
        if tokens > 0
            && (count as usize) <= self.items.len()
            && baseline.and_then(|b| b.get("prefix")).and_then(Value::as_str)
                == Some(crate::compaction::fingerprint(&Value::Array(self.items[..count as usize].to_vec())).as_str())
            && baseline.and_then(|b| b.get("request")).and_then(Value::as_str) == Some(request_now().as_str())
        {
            return tokens + crate::compaction::estimate(&Value::Array(self.items[count as usize..].to_vec()));
        }
        crate::compaction::estimate(&Value::String(self.prompt.clone()))
            + crate::compaction::estimate(&self.tools_value())
            + crate::compaction::estimate(&Value::Array(self.items.clone()))
    }

    fn compaction_event(&self, kind: &str, fields: Value) {
        self.journal(kind, fields.clone());
        self.observe(kind, fields);
    }

    /// Roll the older history into a summary the model writes, keeping recent messages native
    /// (upstream `compact_context`): threshold-triggered before a call, or forced after an
    /// overflow error. The summary calls go through `call_model` with the inputs swapped, so
    /// cancellation, accounting and streaming behave as for a normal call; the person's original
    /// history stays in place unless the summary is usable and strictly smaller.
    pub fn compact_context(&mut self, force: bool) -> bool {
        let opts = crate::compaction::settings(&self.cfg);
        if !opts.enabled {
            return false;
        }
        let before = self.context_tokens();
        let limit = crate::compaction::threshold(&self.cfg, &opts);
        if !force && (limit.is_none() || before <= limit.unwrap()) {
            return false;
        }
        let Some(prepared) = crate::compaction::prepare(&self.items, opts.keep_recent_tokens) else {
            return false;
        };
        if self.check_cancel().is_err() {
            return false; // upstream raises Cancelled out of the turn; the loop's next check ends it
        }
        let original = self.items.clone();
        let original_cfg = self.cfg.clone();
        let original_prompt = self.prompt.clone();
        let last_context = self.meta.last_context_tokens;
        let saved_context_est = self.context_est;
        let original_sha = self.transcript_sha.clone();
        let reason = if force { "overflow" } else { "threshold" };
        self.observe("compaction_start", json!({"tokens_before": before, "reason": reason}));
        // The summary generation (upstream's try block). Err(text) is what the compaction_failed
        // event carries; Err("") is cancellation, reported without an event.
        let generated: Result<String, String> = (|| {
            let mut parts: Vec<String> = Vec::new();
            let mut tasks: Vec<(Vec<Value>, String, bool)> =
                vec![(prepared.history.clone(), prepared.previous.clone(), false)];
            if !prepared.prefix.is_empty() {
                tasks.push((prepared.prefix.clone(), String::new(), true));
            }
            for (messages, previous, split) in &tasks {
                if messages.is_empty() && previous.is_empty() {
                    continue;
                }
                let content = crate::compaction::prompt(messages, self.provider, previous, *split);
                let summary_items = vec![provider::user(self.provider, &content)];
                let mut cap: i64 = original_cfg.max_output_tokens.filter(|t| *t > 0).map(|t| t as i64).unwrap_or(16384);
                if let Some(window) = original_cfg.context_window {
                    if window > 0 {
                        cap = cap.min(
                            window as i64
                                - crate::compaction::estimate(&Value::Array(summary_items.clone()))
                                - crate::compaction::estimate(&Value::String(crate::compaction::SYSTEM.to_string()))
                                - 1024,
                        );
                    }
                }
                if cap < 256 {
                    return Err("not enough context space to generate a summary".into());
                }
                let mut summary_cfg = original_cfg.clone();
                summary_cfg.max_output_tokens = Some(cap as u64);
                summary_cfg.parallel_tool_calls = true;
                summary_cfg.request_extra = match original_cfg.request_extra.clone() {
                    Some(Value::Object(extra)) => {
                        let mut extra = extra;
                        for key in ["tools", "tool_choice", "parallel_tool_calls", "messages", "input", "system", "instructions", "max_tokens", "max_completion_tokens", "max_output_tokens", "response_format", "text"] {
                            extra.remove(key);
                        }
                        if extra.is_empty() { None } else { Some(Value::Object(extra)) }
                    }
                    _ => None,
                };
                // Deviation: upstream sends no tools and mid_turn_steering off; this build's
                // request_body always carries tool specs (the SYSTEM prompt forbids calls and
                // digest rejects any that come back).
                self.items = summary_items;
                self.cfg = summary_cfg;
                self.prompt = crate::compaction::SYSTEM.to_string();
                let sent = self.call_model();
                self.items = original.clone();
                self.cfg = original_cfg.clone();
                self.prompt = original_prompt.clone();
                let resp = match sent {
                    Ok(resp) => resp,
                    Err(e) => {
                        if e.downcast_ref::<Cancelled>().is_some() {
                            return Err(String::new());
                        }
                        return Err(if e.downcast_ref::<ProviderError>().is_some() {
                            self.failure_text(&e)
                        } else {
                            e.to_string()
                        });
                    }
                };
                let latency = resp.get("_latency_s").and_then(Value::as_f64).unwrap_or(0.0);
                self.account(&resp, latency);
                self.meta.last_context_tokens = last_context;
                self.context_est = saved_context_est;
                let (_, calls, reply) = provider::digest(self.provider, &resp, false);
                let refusals_in_output = resp.get("output").and_then(Value::as_array).map(|items| {
                    items.iter().any(|item| {
                        item.get("content")
                            .and_then(Value::as_array)
                            .map(|parts| parts.iter().any(|p| p.get("type").and_then(Value::as_str) == Some("refusal")))
                            .unwrap_or(false)
                    })
                }).unwrap_or(false);
                if resp.get("status").and_then(Value::as_str) != Some("completed")
                    || !calls.is_empty()
                    || reply.trim().is_empty()
                    || resp.get("refusal").map(|v| !v.is_null()).unwrap_or(false)
                    || resp.get("stop_reason").and_then(Value::as_str) == Some("refusal")
                    || refusals_in_output
                {
                    return Err("the summary was empty, incomplete, refused, or contained tool calls".into());
                }
                parts.push(format!("{}{}", if *split { "## Current Task (Early Messages)\n" } else { "" }, reply.trim()));
            }
            Ok(parts.join("\n\n"))
        })();
        self.meta.last_context_tokens = last_context;
        self.context_est = saved_context_est;
        self.save_meta();
        let summary = match generated {
            Ok(summary) => summary,
            Err(error) => {
                if !error.is_empty() {
                    self.compaction_event("compaction_failed", json!({"error": error}));
                }
                return false;
            }
        };
        if self.check_cancel().is_err() {
            return false;
        }
        let mut replacement = vec![provider::user(
            self.provider,
            &format!("{}{summary}{}", crate::compaction::PREFIX, crate::compaction::SUFFIX),
        )];
        replacement.extend(prepared.kept.iter().cloned());
        if summary.is_empty()
            || crate::compaction::estimate(&Value::Array(replacement.clone()))
                >= crate::compaction::estimate(&Value::Array(original.clone()))
        {
            self.compaction_event("compaction_failed", json!({"error": "the summary would not reduce the context"}));
            return false;
        }
        // A concurrent transcript edit must win over the summary of the old version.
        self.load_transcript_if_edited("after summarizing");
        if self.transcript_sha != original_sha {
            self.compaction_event("compaction_failed", json!({"error": "the transcript changed while summarizing; kept the edit"}));
            return false;
        }
        let archive = self
            .out_dir
            .join(format!("compaction-{:04}-{}.json", self.meta.turn, &uuid::Uuid::new_v4().simple().to_string()[..8]));
        let _ = util::write_json(&archive, &json!({"items": original}));
        // Deviation: upstream records the edit in the call trace; this agent writes no call traces yet.
        self.items = replacement.clone();
        self.meta.extra.remove("compaction_usage");
        self.context_est = Some(self.context_tokens().max(0) as u64);
        self.edited_pending = true;
        self.save_transcript(true);
        self.save_meta();
        self.compaction_event("compaction", json!({
            "tokens_before": before,
            "estimated_tokens_after": self.context_est.unwrap_or(0),
            "old_items": original.len(),
            "new_items": replacement.len(),
            "archive": archive.display().to_string(),
            "reason": reason,
        }));
        true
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
        self.meta.auth = Some(if plan { "chatgpt" } else if key.is_some() { "api_key" } else { "none" }.into());
        self.retry_waited_s = 0.0;
        let started = Instant::now();
        let mut retries = 0u32;
        let mut connection_retries = 0u32;
        let mut waited = 0.0f64;
        loop {
            self.check_cancel()?;
            self.summary.clear();
            self.pending_summaries.clear();
            let (provider_kind, cfg, session_id) = (self.provider, self.cfg.clone(), self.meta.session_id.clone());
            let sent = provider::send(provider_kind, &cfg, &session_id, key.as_deref(), plan, &body, self.steerable, false, |event, data| {
                self.on_stream(event, data)
            });
            match sent {
                Ok(response) => {
                    let latency = started.elapsed().as_secs_f64();
                    let mut response = response;
                    response["_latency_s"] = json!(latency);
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
                        self.retry_waited_s = waited;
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
                    self.retry_waited_s = waited;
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
        let mut overflow_compacted = false;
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
            if !overflow_compacted {
                self.compact_context(false);
            }
            if let Some(limit) = self.cfg.max_cost_usd {
                if self.meta.cost_usd >= limit {
                    return ("stopped_max_cost".into(), format!("max_cost_usd={limit} reached"));
                }
            }
            self.observe("model_call", json!({"turn": self.meta.turn, "items": self.items.len()}));
            let checkpoint = if crate::compaction::settings(&self.cfg).enabled {
                Some(self.usage_checkpoint())
            } else {
                None
            };
            let response = match self.call_model() {
                Ok(resp) => resp,
                Err(e) => {
                    if e.downcast_ref::<Cancelled>().is_some() {
                        return ("cancelled".into(), String::new());
                    }
                    if crate::compaction::settings(&self.cfg).enabled {
                        let (ov_status, ov_code, ov_body): (Option<i32>, Option<String>, String) = match e.downcast_ref::<ProviderError>() {
                            Some(ProviderError::Http { status, body, .. }) => {
                                (Some(*status as i32), crate::auth::error_code(body), body.clone())
                            }
                            Some(ProviderError::Stream { code, body }) => (
                                Some(if code == USAGE_LIMIT_CODE { 429 } else { 200 }),
                                crate::auth::error_code(body).or_else(|| if code.is_empty() { None } else { Some(code.clone()) }),
                                body.clone(),
                            ),
                            _ => (None, None, String::new()),
                        };
                        if crate::compaction::overflow(ov_status, ov_code.as_deref(), &ov_body) {
                            if !overflow_compacted && self.compact_context(true) {
                                overflow_compacted = true;
                                continue;
                            }
                            let window = self.cfg.context_window.map(|w| format!(" of {}", commas(w))).unwrap_or_default();
                            return ("context_full".into(), format!(
                                "the context no longer fits the model's window{window} tokens (last request: {} tokens before this turn)",
                                commas(self.meta.last_context_tokens)));
                        }
                    }
                    let summary = self.failure_text(&e);
                    let usage_code = match e.downcast_ref::<ProviderError>() {
                        Some(ProviderError::Stream { code, .. }) => Some(code.clone()),
                        Some(ProviderError::Http { body, .. }) => crate::auth::error_code(body),
                        _ => None,
                    };
                    if usage_code.as_deref() == Some(USAGE_LIMIT_CODE) {
                        return ("stopped_usage_limit".into(), format!(
                            "Usage limit reached on your ChatGPT plan (or on Freehand's share of it). Manage usage: {}",
                            crate::auth::USAGE_URL));
                    }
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
            overflow_compacted = false;
            if let Some(mut checkpoint) = checkpoint {
                if let Some(obj) = checkpoint.as_object_mut() {
                    obj.insert("tokens".to_string(), json!(self.meta.last_context_tokens));
                }
                self.meta.extra.insert("compaction_usage".to_string(), checkpoint);
            }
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

    /// A failed model call in words the person can act on (upstream `failure_text`): who answered, what
    /// it means, the service's own message, and what to do; the raw body stays in the journal/call trace.
    /// Status/body/code come from the `ProviderError` (upstream `ModelError`); `retried_s` is the retry
    /// time `call_model` accumulated in `retry_waited_s`.
    fn failure_text(&self, error: &anyhow::Error) -> String {
        let host = api_hostname(&self.cfg.api_base);
        let (status, body, code): (i32, String, Option<String>) = match error.downcast_ref::<ProviderError>() {
            Some(ProviderError::Http { status, body, .. }) => (*status as i32, body.clone(), crate::auth::error_code(body)),
            Some(ProviderError::Stream { code, body }) => (
                if code == USAGE_LIMIT_CODE { 429 } else { 200 },
                body.clone(),
                crate::auth::error_code(body),
            ),
            Some(ProviderError::Interrupted(body)) => (200, body.clone(), crate::auth::error_code(body)),
            Some(ProviderError::Unsupported(_)) | None => (0, connection_problem(error), None),
        };
        let mut detail = if status != 0 { error_detail(&body) } else { body };
        // a sentence ends with a full stop, unless it ends with a link, which the stop would break when clicked
        if !detail.ends_with(['.', '!', '?']) && !ends_with_url(&detail) {
            detail.push('.');
        }
        let chatgpt = self.meta.auth.as_deref() == Some("chatgpt");
        let env = self.cfg.api_key_env.clone().filter(|s| !s.is_empty())
            .unwrap_or_else(|| provider::get(&self.cfg.provider).api_key_env.to_string());
        let retried = if self.retry_waited_s != 0.0 {
            format!(", still after retrying for {:.0}s", self.retry_waited_s)
        } else {
            String::new()
        };
        let copilot = self.cfg.provider == provider::COPILOT || self.cfg.provider == "copilot";
        if status == 0 {
            return format!("No answer from {host}{retried}: {detail}");
        }
        if status == 401 && copilot {
            return "GitHub Copilot sign-in was not accepted. Run `freehand login copilot` to sign in again.".into();
        }
        if status == 401 {
            let fix = if chatgpt {
                format!("Run {} to sign in again.", self.login_hint)
            } else {
                format!("Check the key in ${env}, or save a new one with {}.", self.login_hint)
            };
            let what = if chatgpt { "ChatGPT sign-in" } else { "API key" };
            return format!("{host} did not accept the {what} (HTTP 401): {detail} {fix}");
        }
        if status == 402 || code.as_deref() == Some("insufficient_quota") {
            return format!("{host} says the account has no credit or quota left (HTTP {status}): {detail}");
        }
        if status == 403 {
            return format!("{host} refused the request (HTTP 403): {detail}");
        }
        if status == 404 {
            return format!("{host} does not know the model {} or the address (HTTP 404): {detail} Pick another model with /model, or check api_base.", self.cfg.model);
        }
        if status == 413 {
            return format!("The request is too large for {host} (HTTP 413): {detail}");
        }
        if status == 429 {
            return format!("{host} is limiting requests from this account (HTTP 429){retried}: {detail}");
        }
        if status >= 500 {
            return format!("{host} is failing (HTTP {status}){retried}: {detail}");
        }
        if status == 200 {
            return format!("{host} sent a reply that could not be read{retried}: {detail}");
        }
        format!("{host} answered HTTP {status}: {detail}")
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

    /// Move the session to another API's transcript format. Converts `transcript.json` items from the
    /// current API format to the requested provider's format. Earlier reasoning is left out (it only
    /// verifies for the model that wrote it).
    pub fn switch_api(&mut self, model: &str, provider: &str, _settings: &Value) -> std::result::Result<(), String> {
        use crate::convert::FORMAT_NAMES;
        self.load_transcript_if_edited("between turns");
        let old = self.provider.name().to_string();
        let items = convert::convert(&self.items, &old, provider);
        if items.is_none() {
            return Err(format!(
                "a session cannot move from {} to {provider}; start a new one with /new",
                old
            ));
        }
        let before = self.items.len();
        let _previous = self.cfg.model.clone();
        self.items = items.unwrap();
        self.cfg.set("model".into(), json!(model));
        self.cfg.set("provider".into(), json!(provider));
        let provider_kind = provider::ProviderKind::from_config(&self.cfg);
        self.provider = provider_kind;
        self.load_prompt();
        self.edited_pending = false;
        if before > 0 {
            let provider_name = FORMAT_NAMES
                .iter()
                .find(|(name, n)| *name == provider || *n == provider)
                .map(|(_, n)| *n)
                .unwrap_or(provider);
            self.notes
                .push(format!("[harness] the person switched the model from {} to {}. {} was converted to the {} API format; earlier reasoning could not be carried over.",
                              _previous, model, model, provider_name));
            let _ = self.journal(
                "api_switch",
                serde_json::json!({
                    "model": model,
                    "before": old,
                    "after": provider,
                    "items_before": before,
                    "items_after": self.items.len()
                }),
            );
        }
        self.save_transcript(true);
        self.save_meta();
        Ok(())
    }
}

/// Thousands separators (upstream `f"{n:,}"`): `1234567` -> `1,234,567`.
fn commas(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `urlparse(api_base).hostname` (upstream `failure_text`): the bare host, no port, or "the service".
fn api_hostname(api_base: &str) -> String {
    let s = api_base.trim();
    let authority = s.split("://").nth(1).unwrap_or(s);
    let authority = authority.split(['/', '?', '#']).next().unwrap_or(authority);
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let host = match authority.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(rest),
        None => authority.split(':').next().unwrap_or(authority),
    };
    let host = host.to_lowercase();
    if host.is_empty() { "the service".into() } else { host }
}

/// Collapse whitespace runs to single spaces and trim (upstream `re.sub(r"\s+", " ", text).strip()`).
fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Upstream `_innermost`: a gateway puts the service's whole error body inside its own message
/// ("litellm.APIError: … {"error": {"message": "…"}} …"), and the innermost service message is the
/// one that says what is wrong; anything else is the message whitespace-collapsed, cut at 400 chars.
fn innermost(message: &str) -> String {
    if let Some(start) = message.find('{') {
        let mut stream = serde_json::Deserializer::from_str(&message[start..]).into_iter::<Value>();
        if let Some(Ok(inner)) = stream.next() {
            if inner.is_object() || inner.is_array() {
                let deeper = error_detail(&inner.to_string());
                if deeper != "no details" && !deeper.starts_with('{') {
                    return deeper;
                }
            }
        }
    }
    collapse_ws(message).chars().take(400).collect()
}

/// The message inside a service's error body (upstream `error_detail`): {"error": {"message"}}
/// (OpenAI, Anthropic, most gateways), a list of those (Google), {"message"} or {"detail"}; an HTML
/// page by its title; anything else as it came (tags stripped), cut short.
pub(crate) fn error_detail(body: &str) -> String {
    let text = body.trim();
    let mut data: Option<Value> = serde_json::from_str(text).ok();
    if let Some(Value::Array(list)) = &data {
        if !list.is_empty() {
            data = Some(list[0].clone());
        }
    }
    if let Some(obj) = data.as_ref().and_then(Value::as_object) {
        let inner: Option<&serde_json::Map<String, Value>> = match obj.get("error") {
            Some(Value::String(s)) => return innermost(s),
            Some(Value::Object(e)) => Some(e),
            Some(_) => None,
            None => Some(obj),
        };
        if let Some(e) = inner {
            for key in ["message", "detail", "error_description"] {
                if let Some(s) = e.get(key).and_then(Value::as_str) {
                    if !s.trim().is_empty() {
                        return innermost(s);
                    }
                }
            }
        }
        if let Some(s) = obj.get("detail").and_then(Value::as_str) {
            return innermost(s);
        }
    }
    let lower = text.to_lowercase();
    if let Some(open) = lower.find("<title>") {
        let rest = &text[open + "<title>".len()..];
        if let Some(close) = rest.to_lowercase().find("</title>") {
            return rest[..close].trim().chars().take(200).collect();
        }
    }
    // `<[^>]+>` -> " ", then collapse, cut at 400
    let mut stripped = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '<' {
            let mut probe = chars.clone();
            let mut has_inner = false;
            let mut closed = false;
            for p in probe.by_ref() {
                if p == '>' {
                    closed = true;
                    break;
                }
                has_inner = true;
            }
            if closed && has_inner {
                stripped.push(' ');
                chars = probe;
                continue;
            }
        }
        stripped.push(c);
    }
    let flat = collapse_ws(&stripped);
    let flat: String = flat.chars().take(400).collect();
    if flat.is_empty() { "no details".into() } else { flat }
}

/// Whether the text ends with a link (upstream `re.search(r"https?://\S+$", detail)`).
fn ends_with_url(detail: &str) -> bool {
    let tail = detail.rsplit(char::is_whitespace).next().unwrap_or(detail);
    ["http://", "https://"].iter().any(|scheme| {
        tail.find(scheme).map(|i| i + scheme.len() < tail.len()).unwrap_or(false)
    })
}

/// What went wrong with a connection, in words (upstream `_connection_problem`): the reqwest/io error
/// kinds map to upstream's sentences; anything else keeps the error's own text.
fn connection_problem(error: &anyhow::Error) -> String {
    let mut reqwest_error: Option<&reqwest::Error> = None;
    let mut deepest = String::new();
    for cause in error.chain() {
        if reqwest_error.is_none() {
            reqwest_error = cause.downcast_ref::<reqwest::Error>();
        }
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            if io.kind() == std::io::ErrorKind::ConnectionRefused {
                return "the connection was refused (is the service running at that address?)".into();
            }
        }
        deepest = cause.to_string();
    }
    if let Some(re) = reqwest_error {
        if re.is_timeout() {
            return "the service did not answer in time".into();
        }
        if re.is_connect() {
            let lower = deepest.to_lowercase();
            if lower.contains("lookup") || lower.contains("dns")
                || lower.contains("name or service not known") || lower.contains("no such host") {
                return "the service's address could not be found (DNS); check the network or api_base".into();
            }
            if deepest.is_empty() {
                return "no answer".into();
            }
            return format!("could not reach the service: {deepest}");
        }
    }
    error.to_string()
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

    fn failure_agent(dir: &Path) -> Agent {
        let mut agent = Agent::new(dir);
        agent.cfg.api_base = "https://api.example.com:8443/v1".into();
        agent.cfg.model = "fake".into();
        agent
    }

    fn http_error(status: u16, body: &str) -> anyhow::Error {
        anyhow::Error::new(ProviderError::Http { status, body: body.into(), retry_after: None })
    }

    #[test]
    fn error_detail_reads_service_messages() {
        assert_eq!(error_detail(r#"{"error":{"message":"  spaced   out  "}}"#), "spaced out");
        assert_eq!(error_detail(r#"[{"error":{"message":"first"}}]"#), "first");
        assert_eq!(error_detail(r#"{"detail":"nope"}"#), "nope");
        assert_eq!(error_detail(r#"{"error":"plain failure"}"#), "plain failure");
        assert_eq!(error_detail(r#"{"error":{"error_description":"desc here"}}"#), "desc here");
        assert_eq!(error_detail("<html><title>Bad Gateway</title><body>x</body></html>"), "Bad Gateway");
        assert_eq!(error_detail("<p>Something   broke</p>"), "Something broke");
        assert_eq!(error_detail(""), "no details");
        assert_eq!(error_detail("   "), "no details");
        assert_eq!(error_detail("42"), "42");
        // a gateway embedding the service's body in its own message: the innermost message wins
        let wrapped = r#"{"error":{"message":"litellm.APIError: {\"error\": {\"message\": \"You have exceeded your monthly quota\"}} model group failed"}}"#;
        assert_eq!(error_detail(wrapped), "You have exceeded your monthly quota");
        let long = "x".repeat(500);
        assert_eq!(error_detail(&long).chars().count(), 400);
    }

    #[test]
    fn error_code_reads_dict_string_and_top_level() {
        assert_eq!(crate::auth::error_code(r#"{"error":{"code":"c1","type":"t1"}}"#).as_deref(), Some("c1"));
        assert_eq!(crate::auth::error_code(r#"{"error":{"type":"t1"}}"#).as_deref(), Some("t1"));
        assert_eq!(crate::auth::error_code(r#"{"error":{"code":"","type":"t1"}}"#).as_deref(), Some("t1"));
        assert_eq!(crate::auth::error_code(r#"{"error":"oops"}"#).as_deref(), Some("oops"));
        assert_eq!(crate::auth::error_code(r#"{"code":"top"}"#).as_deref(), Some("top"));
        assert_eq!(crate::auth::error_code("not json"), None);
        assert_eq!(crate::auth::error_code(r#"[{"error":{"code":"inlist"}}]"#), None);
    }

    #[test]
    fn failure_text_status_branches() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = failure_agent(&dir.path().join("s1"));
        let bad_key = r#"{"error":{"message":"Incorrect API key provided","code":"invalid_api_key"}}"#;
        assert_eq!(
            agent.failure_text(&http_error(401, bad_key)),
            "api.example.com did not accept the API key (HTTP 401): Incorrect API key provided. \
             Check the key in $OPENAI_API_KEY, or save a new one with `freehand login`."
        );
        agent.meta.auth = Some("chatgpt".into());
        agent.login_hint = "/login".into();
        assert_eq!(
            agent.failure_text(&http_error(401, bad_key)),
            "api.example.com did not accept the ChatGPT sign-in (HTTP 401): Incorrect API key provided. \
             Run /login to sign in again."
        );
        agent.cfg.provider = "github-copilot".into();
        assert_eq!(
            agent.failure_text(&http_error(401, bad_key)),
            "GitHub Copilot sign-in was not accepted. Run `freehand login copilot` to sign in again."
        );
        agent.cfg.provider = "openai-responses".into();
        agent.meta.auth = Some("api_key".into());
        assert_eq!(
            agent.failure_text(&http_error(402, r#"{"error":{"message":"You have exceeded your monthly quota"}}"#)),
            "api.example.com says the account has no credit or quota left (HTTP 402): You have exceeded your monthly quota."
        );
        assert_eq!(
            agent.failure_text(&http_error(400, r#"{"error":{"message":"no credit","code":"insufficient_quota"}}"#)),
            "api.example.com says the account has no credit or quota left (HTTP 400): no credit."
        );
        assert_eq!(
            agent.failure_text(&http_error(403, "forbidden zone")),
            "api.example.com refused the request (HTTP 403): forbidden zone."
        );
        assert_eq!(
            agent.failure_text(&http_error(404, "missing")),
            "api.example.com does not know the model fake or the address (HTTP 404): missing. \
             Pick another model with /model, or check api_base."
        );
        assert_eq!(
            agent.failure_text(&http_error(413, "huge")),
            "The request is too large for api.example.com (HTTP 413): huge."
        );
        assert_eq!(
            agent.failure_text(&http_error(418, "teapot")),
            "api.example.com answered HTTP 418: teapot."
        );
    }

    #[test]
    fn failure_text_retried_stream_and_no_answer() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = failure_agent(&dir.path().join("s2"));
        agent.retry_waited_s = 7.4;
        assert_eq!(
            agent.failure_text(&http_error(429, "slow down")),
            "api.example.com is limiting requests from this account (HTTP 429), still after retrying for 7s: slow down."
        );
        assert_eq!(
            agent.failure_text(&http_error(503, "down")),
            "api.example.com is failing (HTTP 503), still after retrying for 7s: down."
        );
        let stream = anyhow::Error::new(ProviderError::Stream { code: "server_error".into(), body: "garbled".into() });
        assert_eq!(
            agent.failure_text(&stream),
            "api.example.com sent a reply that could not be read, still after retrying for 7s: garbled."
        );
        let usage_stream = anyhow::Error::new(ProviderError::Stream { code: USAGE_LIMIT_CODE.into(), body: "limit".into() });
        assert_eq!(
            agent.failure_text(&usage_stream),
            "api.example.com is limiting requests from this account (HTTP 429), still after retrying for 7s: limit."
        );
        agent.retry_waited_s = 0.0;
        assert_eq!(
            agent.failure_text(&anyhow::anyhow!("dial boom")),
            "No answer from api.example.com: dial boom."
        );
        let refused = anyhow::Error::new(std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused"));
        assert_eq!(
            agent.failure_text(&refused),
            "No answer from api.example.com: the connection was refused (is the service running at that address?)."
        );
    }

    #[test]
    fn failure_text_detail_punctuation_and_links() {
        let dir = tempfile::tempdir().unwrap();
        let agent = failure_agent(&dir.path().join("s3"));
        // a trailing link gets no full stop (the stop would break the link when clicked)
        assert_eq!(
            agent.failure_text(&http_error(403, "see https://example.com/docs#auth")),
            "api.example.com refused the request (HTTP 403): see https://example.com/docs#auth"
        );
        assert_eq!(
            agent.failure_text(&http_error(403, "stop right there!")),
            "api.example.com refused the request (HTTP 403): stop right there!"
        );
        assert_eq!(
            agent.failure_text(&http_error(403, "really?")),
            "api.example.com refused the request (HTTP 403): really?"
        );
        // no api_base parses to a host: upstream falls back to "the service"
        let mut agent = failure_agent(&dir.path().join("s4"));
        agent.cfg.api_base = String::new();
        assert_eq!(
            agent.failure_text(&http_error(403, "nope")),
            "the service refused the request (HTTP 403): nope."
        );
    }

    #[test]
    fn commas_groups_thousands() {
        assert_eq!(commas(0), "0");
        assert_eq!(commas(42), "42");
        assert_eq!(commas(999), "999");
        assert_eq!(commas(1000), "1,000");
        assert_eq!(commas(1234567), "1,234,567");
        assert_eq!(commas(u64::MAX), "18,446,744,073,709,551,615");
    }

    #[test]
    fn load_config_rejects_invalid_compaction_and_keeps_previous() {
        let dir = tempfile::tempdir().unwrap();
        let h = dir.path().join("session");
        let mut agent = Agent::new(&h);
        std::fs::write(h.join("config.json"), r#"{"compaction":{"enabled":"yes"}}"#).unwrap();
        agent.load_config();
        assert!(
            agent.notes.iter().any(|n| n.contains("config.json is not valid JSON (compaction.enabled must be true or false); the previous settings stay in effect.")),
            "notes: {:?}",
            agent.notes
        );
        assert!(agent.cfg.extra.get("compaction").is_none(), "previous settings stay in effect");
        std::fs::write(h.join("config.json"), r#"{"compaction":{"enabled":true,"threshold_tokens":10}}"#).unwrap();
        agent.load_config();
        assert!(crate::compaction::settings(&agent.cfg).enabled);
        assert_eq!(crate::compaction::settings(&agent.cfg).threshold_tokens, Some(10));
    }
}

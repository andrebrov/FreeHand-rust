use crate::config::{self, Config};
use crate::config::Pricing;
use crate::pricing::{self, Usage};
use crate::provider::{self, Call, ProviderError, ProviderKind};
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
use std::time::Duration;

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
        }
    }

    pub fn load_config(&mut self) {
        let path = self.h.join("config.json");
        match Config::load(&path) {
            Ok(cfg) => {
                self.max_turns_override = cfg.max_turns;
                self.cfg = cfg;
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
        self.transcript_sha = util::sha(&raw);
        self.saved_bytes = raw.len();
        self.edited_pending = true;
        self.meta.transcript_edits += 1;
        self.journal("transcript_edit", json!({
            "when": when, "items_before": before, "items_after": items.len(), "tail": tail.len(),
            "bytes_before": self.saved_bytes, "bytes_after": raw.len(),
            "tokens_before": t0, "tokens_after_est": t1,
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
        match self.provider {
            ProviderKind::Responses => {
                let answered: std::collections::HashSet<String> = self
                    .items
                    .iter()
                    .filter(|i| i.get("type").and_then(Value::as_str) == Some("function_call_output"))
                    .filter_map(|i| i.get("call_id").and_then(Value::as_str).map(String::from))
                    .collect();
                let missing: Vec<Option<String>> = self
                    .items
                    .iter()
                    .filter(|i| i.get("type").and_then(Value::as_str) == Some("function_call"))
                    .map(|i| i.get("call_id").and_then(Value::as_str).map(String::from))
                    .filter(|id| !id.as_ref().map(|s| answered.contains(s)).unwrap_or(false))
                    .collect();
                for call_id in &missing {
                    self.items.push(provider::tool_result(self.provider, call_id.as_deref(), "[harness] this tool call has no result: the agent process stopped before it returned"));
                }
                if !missing.is_empty() {
                    self.notes.push(format!("[harness] {} tool call(s) had no result because the agent process stopped before they returned; each got an error result. Re-run them if still needed.", missing.len()));
                    self.save_transcript(true);
                    self.save_meta();
                }
                missing.len()
            }
            ProviderKind::Anthropic => 0,
            ProviderKind::Chat => 0,
        }
    }

    pub fn journal(&self, kind: &str, fields: Value) {
        let mut entry = serde_json::Map::new();
        entry.insert("t".into(), json!(util::now()));
        entry.insert("kind".into(), json!(kind));
        entry.insert("turn".into(), json!(self.meta.turn));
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

    pub fn log(&self, line: &str) {
        eprintln!("[harness] {line}");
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

    pub fn call_model(&mut self) -> Result<Value> {
        let plan = self.cfg.auth == "chatgpt";
        let body = provider::request_body(self.provider, &self.cfg, &self.prompt, &self.items, &self.meta.session_id, plan);
        let key = self.api_key_override.clone().or_else(|| provider::api_key(&self.cfg));
        let started = std::time::Instant::now();
        let mut retries = 0u32;
        let mut connection_retries = 0u32;
        loop {
            match provider::send(self.provider, &self.cfg, &self.meta.session_id, key.as_deref(), plan, &body) {
                Ok(response) => {
                    let latency = started.elapsed().as_secs_f64();
                    let mut response = response;
                    response["_latency_s"] = json!(latency);
                    self.meta.auth = Some(if key.is_some() { "api_key" } else { "none" }.into());
                    return Ok(response);
                }
                Err(e) => {
                    let text = e.to_string();
                    let (status, retry_after, retryable) = if let Some(pe) = e.downcast_ref::<ProviderError>() {
                        match pe {
                            ProviderError::Http { status, retry_after, body } => (*status, *retry_after, retryable_status(*status, body)),
                            ProviderError::Stream { code, .. } => {
                                let retryable = !matches!(code.as_str(), "context_length_exceeded" | "invalid_request_error");
                                (200, None, retryable)
                            }
                            ProviderError::Interrupted(_) => (200, None, true),
                            ProviderError::Unsupported(_) => (400, None, false),
                        }
                    } else {
                        (0, None, true)
                    };
                    if !retryable {
                        return Err(e);
                    }
                    if retries >= self.cfg.stream_max_retries && connection_retries > 0 {
                        return Err(e);
                    }
                    let is_connection = status == 0;
                    if is_connection && self.cfg.unbounded_connection_retries {
                        let wait = (5.0 * 2f64.powi(connection_retries.min(4) as i32)).min(60.0);
                        connection_retries += 1;
                        self.meta.throttle_waits += 1;
                        self.meta.throttle_wait_s += wait;
                        std::thread::sleep(Duration::from_secs_f64(wait));
                        continue;
                    }
                    if retries >= self.cfg.stream_max_retries {
                        return Err(e);
                    }
                    let wait = retry_after.unwrap_or_else(|| (1.0 * 2f64.powi(retries.min(5) as i32)).min(10.0));
                    retries += 1;
                    self.meta.throttle_waits += 1;
                    self.meta.throttle_wait_s += wait;
                    eprintln!("[harness] {text}; retrying in {wait:.1}s ({retries}/{})", self.cfg.stream_max_retries);
                    std::thread::sleep(Duration::from_secs_f64(wait));
                }
            }
        }
    }

    fn tool_bash(&mut self, args: &Value, k: usize) -> Result<String> {
        let command = args.get("command").and_then(Value::as_str).unwrap_or("").to_string();
        let timeout = match args.get("timeout_s") {
            Some(Value::Number(n)) => n.as_u64().or_else(|| n.as_f64().map(|f| f as u64)),
            Some(Value::String(s)) => s.parse::<u64>().ok(),
            _ => None,
        }
        .unwrap_or(self.cfg.bash_timeout_s);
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
        let result = tools::bash(&command, timeout, Path::new(&cwd), env, &outfile, self.cfg.tool_output_max_chars)?;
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

    pub fn run_turn(&mut self, interactive: bool, submission: Option<&str>) -> (String, String) {
        if let Some(text) = submission {
            self.items.push(provider::user(self.provider, text));
        }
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
            self.load_transcript_if_edited("before the call");
            self.flush_notes();
            self.meta.turn += 1;
            self.log(&format!("calling {} (turn {})", self.cfg.model, self.meta.turn));
            let response = match self.call_model() {
                Ok(resp) => resp,
                Err(e) => {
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
            let (new_items, calls, reply) = provider::digest(self.provider, &response, self.cfg.keep_reasoning_items);
            if calls.is_empty() && reply.trim().is_empty() && response.get("status").and_then(Value::as_str) != Some("incomplete") {
                empty_replies += 1;
                self.items.extend(new_items.into_iter().filter(|i| i.get("role").and_then(Value::as_str) == Some("user")));
                self.save_transcript(true);
                self.save_meta();
                if empty_replies >= 3 {
                    return ("error".into(), "the model returned no assistant text or tool calls in 3 consecutive responses; no final answer was received".into());
                }
                std::thread::sleep(Duration::from_secs(2));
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
            for (k, call) in calls.iter().enumerate() {
                let result = self.execute_call(call, k + 1);
                self.meta.tool_calls += 1;
                self.items.push(provider::tool_result(self.provider, call.call_id.as_deref(), &result));
                self.log(&format!("tool {} -> {} chars", call.name.as_deref().unwrap_or("unknown"), result.chars().count()));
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

    fn execute_call(&mut self, call: &Call, k: usize) -> String {
        let name = call.name.as_deref().unwrap_or("");
        let args: Value = match serde_json::from_str(&call.arguments) {
            Ok(v) => v,
            Err(e) => {
                let result = format!("{name}: arguments are not valid JSON ({e})");
                self.journal("tool_call", json!({"tool": name, "args": {}}));
                return result;
            }
        };
        self.journal("tool_call", json!({"tool": name, "args": args}));
        if let Err(e) = tools::validate_args(name, &args) {
            return e;
        }
        match name {
            "bash" => match self.tool_bash(&args, k) {
                Ok(result) => result,
                Err(e) => format!("bash: the tool call failed ({e})"),
            },
            _ => format!("unknown tool {name}"),
        }
    }

    fn failure_text(&self, error: &anyhow::Error) -> String {
        format!("model call failed: {error}")
    }

    pub fn run(&mut self) -> Result<i32> {
        let resumed = self.start();
        if !resumed {
            let task = fs::read_to_string(self.h.join("task.md")).unwrap_or_else(|_| "No task given.".into());
            self.items = vec![provider::user(self.provider, &task)];
            self.save_transcript(true);
            self.log(&format!("start: model={} effort={} api={}", self.cfg.model, self.cfg.reasoning_effort, self.cfg.api_base));
        } else {
            self.log(&format!("resumed at turn {} ({} items)", self.meta.turn, self.items.len()));
        }
        let (status, summary) = self.run_turn(false, None);
        let code = if status == "error" || status == "stopped_usage_limit" { 1 } else { 0 };
        self.finish(&status, &summary);
        Ok(code)
    }

    pub fn submit(&mut self, text: &str) -> (String, String) {
        let (status, summary) = self.run_turn(true, Some(text));
        self.meta.status = "idle".into();
        self.save_transcript(true);
        self.save_meta();
        (status, summary)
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

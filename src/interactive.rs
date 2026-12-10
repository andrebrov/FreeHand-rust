//! The interactive full-screen UI (upstream `ui.Interactive`, `ui.py:1217`).
//!
//! Slice 1: a ratatui loop over the ported plain-text pieces — `LogConsole`
//! holds the conversation, `InputBuffer` edits the prompt, a worker thread
//! runs `Agent::submit` with the ported `Renderer` as observer and streams
//! its lines back over a channel. Plain text only: no rich styles, no
//! Markdown rendering, no spinner frames beyond the footer's `doing()` text.
//! Messages typed while busy are held locally and sent as one follow-up turn
//! (upstream steers them into the running turn's inbox live).

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{Stdout, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyModifiers,
    MouseButton, MouseEventKind,
};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::{execute, ExecutableCommand};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::Terminal;
use serde_json::{json, Value};

use crate::agent::{Agent, CancelState};
use crate::tui::{
    accept_menu, picker_body, select_key, suggest_menu, FindMode, FindState, Fragments,
    InputBuffer, LogConsole, SelectKey, SelectKeyResult, SelectOutcome, SelectState, ViKey,
    ViMode, ViOutcome, ViState, MENU_ROWS,
};
use crate::ui::{self, Renderer};
use crate::util;
use crate::{auth, brand, connections, export, inputs, session, usercommands};

/// Built-in slash names `usercommands::expand` must not treat as user
/// commands (mirrors `main.rs`).
const COMMAND_NAMES: &[&str] = &[
    "diff", "undo", "copy", "fork", "context", "thinking", "export", "new", "resume", "rename",
    "status", "quit", "model", "effort", "usage", "login", "logout", "mcp", "skills", "theme",
    "vim", "mouse", "help",
];

enum TurnMsg {
    Output(Vec<String>),
    Done(Box<Agent>, std::result::Result<(String, String), String>),
    Models(std::result::Result<Vec<String>, String>),
}

enum PickerKind {
    Model { models: Vec<String> },
    ModelTypo { arg: String, close: Vec<String> },
    Resume { found: Vec<Value>, everywhere: bool },
    Effort { offered: Vec<String> },
    Thinking,
    CopyCode { blocks: Vec<(String, String)>, which: String },
    ConfirmDelete { path: PathBuf },
    UndoConfirm,
    UndoOverwrite,
    PutBack { before: String, paths: Vec<String> },
    Theme,
    History { sent: Vec<String>, left: String },
    Rewind { shown: Vec<Value>, records: Vec<Value>, offset: i64 },
    RewindWhat { state: Box<RewindState> },
    RewindOverwrite { state: Box<RewindState> },
}

/// What one rewind pick needs to execute (upstream `rewind` locals).
#[derive(Clone)]
struct RewindState {
    pick: usize,
    text: String,
    first: String,
    commit: String,
    cut: Option<usize>,
    keep: usize,
    changes: Vec<(String, String)>,
    options: Vec<String>,
    what: String,
}

const THINKING_MODES: [&str; 3] = ["titles", "full", "off"];

struct Picker {
    state: SelectState,
    subtitle: String,
    keys_hint: String,
    kind: PickerKind,
}

struct Ui {
    agent: Option<Agent>,
    console: LogConsole,
    input: InputBuffer,
    renderer: Arc<Mutex<Renderer>>,
    tx: Sender<TurnMsg>,
    rx: Receiver<TurnMsg>,
    busy: bool,
    cancel: Option<Arc<CancelState>>,
    pending: Vec<String>,
    history: Vec<String>,
    history_idx: Option<usize>,
    history_stash: String,
    menu: Vec<(String, String, String)>,
    menu_at: usize,
    menu_closed: bool,
    commands: Vec<(String, String)>,
    files: RefCell<inputs::FileIndex>,
    picker: Option<Picker>,
    pending_rename: Option<PathBuf>,
    ctrl_x: bool,
    last_esc: Option<std::time::Instant>,
    resume_everywhere: bool,
    models_pending: bool,
    pending_model_key: Option<(String, String)>,
    model_cache: HashMap<(String, String), Vec<String>>,
    theme_setting: String,
    bar_kind: String,
    hidden_steps: usize,
    replay_every: bool,
    flash: Option<(String, std::time::Instant)>,
    full_redraw: bool,
    mouse_capture: bool,
    mouse_down: bool,
    copied_text: Arc<Mutex<Option<String>>>,
    find: FindState,
    images: Vec<(String, Vec<u8>)>,
    image_paths: HashMap<usize, String>,
    quit: bool,
    model: String,
    session_label: String,
    vim: bool,
    vi: ViState,
    help: bool,
    help_page: usize,
    /// Nothing to sign requests with yet: the sign-in list is offered once
    /// at startup (upstream `setup_due`).
    setup_due: bool,
}

fn fresh_agent(dir: &Path) -> Agent {
    let mut agent = Agent::new(dir);
    agent.login_hint = "/login".into(); // a failed sign-in is fixed from here, without leaving (upstream ui.open)
    agent.load_config();
    agent.api_key_override = auth::credentials(&agent.cfg).ok().and_then(|(key, _)| key);
    let _ = agent.start();
    agent
}

fn save_config(agent: &Agent) -> Result<()> {
    let mut value = serde_json::to_value(&agent.cfg)?;
    if let Some(obj) = value.as_object_mut() {
        obj.remove("api_key_env");
        if let Some(env) = &agent.cfg.api_key_env {
            obj.insert("api_key_env".into(), Value::String(env.clone()));
        }
    }
    util::write_json(&agent.h.join("config.json"), &value).map(|_| ())
}

fn shlex_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

/// `[Image #n]` numbers in *text*, unique, in order of appearance (upstream
/// `re.findall(r"\[Image #(\d+)\]", text)` in `compose`).
fn image_tokens(text: &str) -> Vec<usize> {
    let mut out: Vec<usize> = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 8 <= bytes.len() {
        if &bytes[i..i + 8] == b"[Image #" {
            let mut j = i + 8;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 8 && j < bytes.len() && bytes[j] == b']' {
                if let Ok(n) = text[i + 8..j].parse::<usize>() {
                    if !out.contains(&n) {
                        out.push(n);
                    }
                }
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// *text* with every `[Image #n]` (and one space after it) removed (upstream
/// `re.sub(r"\[Image #\d+\] ?", "", text)` in `for_history`).
fn strip_image_tokens(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if i + 8 <= bytes.len() && &bytes[i..i + 8] == b"[Image #" {
            let mut j = i + 8;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 8 && j < bytes.len() && bytes[j] == b']' {
                i = j + 1;
                if i < bytes.len() && bytes[i] == b' ' {
                    i += 1;
                }
                continue;
            }
        }
        // Copy one char (tokens are ASCII, so byte steps stay on boundaries
        // only at token starts; advance by char to be safe).
        let ch_len = text[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
        out.push_str(&text[i..i + ch_len]);
        i += ch_len;
    }
    out
}

fn workdir_of(agent: &Agent) -> PathBuf {
    if agent.cfg.workdir.is_empty() {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    } else {
        PathBuf::from(&agent.cfg.workdir)
    }
}

/// Append one sent message's record (upstream `send`'s `record` callback):
/// where the transcript stood before it, and the files' checkpoint.
fn append_message_record(dir: &Path, at: usize, commit: Option<&str>, text: &str) {
    let mut records = crate::util::read_json(&dir.join("messages.json"))
        .ok()
        .flatten()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    records.push(json!({
        "items": at,
        "commit": commit,
        "text": text.chars().take(4000).collect::<String>(),
        "time": time,
    }));
    let _ = session::atomic_write_json(&dir.join("messages.json"), &Value::Array(records));
}

fn trusted(agent: &Agent) -> bool {
    agent.cfg.extra.get("project_instructions") != Some(&Value::Bool(false))
}

/// Apply a config-shaped object (a gateway route, `model_changes`) key by key,
/// the way upstream `set_session_config`/`set_config` do.
fn apply_cfg_value(agent: &mut Agent, changes: &Value) {
    if let Some(obj) = changes.as_object() {
        for (key, value) in obj {
            agent.cfg.set(key, value.clone());
        }
    }
}

fn format_name(provider: &str) -> &str {
    match provider {
        "openai-responses" => "OpenAI Responses",
        "anthropic" => "Anthropic Messages",
        "openai-chat" => "Chat Completions",
        other => other,
    }
}

/// `", ".join(paths[:n])` plus a trailing `and M more` (upstream's listing shape).
fn join_paths(paths: &[String], n: usize) -> String {
    let mut s = paths.iter().take(n).cloned().collect::<Vec<_>>().join(", ");
    if paths.len() > n {
        s.push_str(&format!(" and {} more", paths.len() - n));
    }
    s
}

/// `f"{n:,}"`: thousands separators.
fn fmt_commas(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Picker fragments as ratatui lines: the highlighted row (its style carries
/// `suggest.mark` / `band`) is reversed as a whole line band.
fn fragments_to_lines(frags: &Fragments) -> Vec<Line<'static>> {
    let mut lines: Vec<Vec<Span<'static>>> = vec![Vec::new()];
    for (style, text) in frags {
        let marked = style.contains("suggest.mark") || style.contains("band");
        let st = if marked {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default()
        };
        for (i, part) in text.split('\n').enumerate() {
            if i > 0 {
                lines.push(Vec::new());
            }
            if !part.is_empty() {
                lines.last_mut().unwrap().push(Span::styled(part.to_string(), st));
            }
        }
    }
    lines.into_iter().map(Line::from).collect()
}

impl Ui {
    fn print_lines(&mut self, tag: &str, lines: &[String]) {
        if !lines.is_empty() {
            let joined = lines.join("\n");
            self.console.print_text(tag, &joined);
            self.console.log.bottom();
        }
    }

    fn notice(&mut self, text: &str) {
        let mut lines = Vec::new();
        if let Ok(mut r) = self.renderer.lock() {
            r.notice(text);
            lines = r.take_lines();
        }
        self.print_lines("notice", &lines);
    }

    /// Upstream `say(text, kind)`: a line in the conversation in *kind*'s style.
    fn say(&mut self, text: &str, kind: &str) {
        let mut lines = Vec::new();
        if let Ok(mut r) = self.renderer.lock() {
            r.info(text, kind);
            lines = r.take_lines();
        }
        self.print_lines(kind, &lines);
    }

    fn drain_channel(&mut self) {
        loop {
            match self.rx.try_recv() {
                Ok(TurnMsg::Output(lines)) => self.print_lines("reply", &lines),
                Ok(TurnMsg::Done(agent, result)) => {
                    self.agent = Some(*agent);
                    if let Some(a) = self.agent.as_mut() {
                        a.observer = None;
                    }
                    self.busy = false;
                    self.cancel = None;
                    match result {
                        Ok((status, summary)) => {
                            if status == "cancelled" {
                                self.on_cancelled();
                            } else if status == "error" && !summary.is_empty() {
                                if let Ok(mut r) = self.renderer.lock() {
                                    r.close_line();
                                }
                                self.notice(&summary);
                            } else if status == "stopped_refusal" && !summary.is_empty() {
                                // Upstream turn end: non-replied statuses close the turn with
                                // `{status}: {summary}` in the error style.
                                if let Ok(mut r) = self.renderer.lock() {
                                    r.close_line();
                                }
                                self.notice(&format!("{status}: {summary}"));
                            }
                        }
                        Err(e) => self.notice(&e),
                    }
                    if !self.pending.is_empty() && !self.quit {
                        let text = self.pending.join("\n\n");
                        self.pending.clear();
                        self.start_turn(text);
                    }
                }
                Ok(TurnMsg::Models(result)) => {
                    self.models_pending = false;
                    match result {
                        Ok(list) => {
                            if let Some(key) = self.pending_model_key.take() {
                                self.model_cache.insert(key, list.clone());
                            }
                            if self.picker.is_none() {
                                if list.is_empty() {
                                    self.notice("/model NAME switches to another model.");
                                } else {
                                    self.open_model_picker_with(list);
                                }
                            }
                        }
                        Err(msg) => {
                            self.pending_model_key = None;
                            self.notice(&msg);
                        }
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
    }

    fn on_cancelled(&mut self) {
        let mut lines = Vec::new();
        if let Ok(mut r) = self.renderer.lock() {
            r.interrupted();
            lines = r.take_lines();
        }
        self.print_lines("reply", &lines);
        if let Some(agent) = self.agent.as_mut() {
            agent.interrupted();
        }
    }

    fn stop_turn(&mut self) {
        if let Some(cancel) = &self.cancel {
            cancel.set();
        }
    }

    fn start_turn(&mut self, text: String) {
        let (parts, labels, problems) = match self.agent.as_ref() {
            Some(agent) => self.compose(agent, &text),
            None => (Vec::new(), Vec::new(), Vec::new()),
        };
        let Some(mut agent) = self.agent.take() else { return };
        {
            let mut lines = Vec::new();
            if let Ok(mut r) = self.renderer.lock() {
                r.user(&text, &labels);
                lines = r.take_lines();
            }
            self.print_lines("user", &lines);
        }
        for problem in &problems {
            self.notice(problem);
        }
        self.model = agent.cfg.model.clone();
        let renderer = self.renderer.clone();
        let tx = self.tx.clone();
        agent.observer = Some(Arc::new(move |kind: &str, data: Value| {
            let lines = match renderer.lock() {
                Ok(mut r) => {
                    r.call(kind, &data);
                    r.take_lines()
                }
                Err(_) => Vec::new(),
            };
            if !lines.is_empty() {
                let _ = tx.send(TurnMsg::Output(lines));
            }
        }));
        self.cancel = Some(agent.cancel_state.clone());
        self.busy = true;
        let tx = self.tx.clone();
        let snap_home = agent.h.clone();
        let snap_cwd = workdir_of(&agent);
        std::thread::spawn(move || {
            let mut snaps = crate::snapshots::Snapshots::new(&snap_home, &snap_cwd);
            let at = agent.items.len();
            let commit = snaps.checkpoint(&text);
            append_message_record(&snap_home, at, commit.as_deref(), &text);
            let result = agent.submit(&text, parts, true).map_err(|e| e.to_string());
            if snaps.disabled.is_none() {
                let entries = snaps.entries();
                if let Some(last) = entries.last() {
                    if last.end.is_none() {
                        if let Ok(d) = snaps.diff(&last.commit, None, 0, "", None) {
                            snaps.finish(&last.commit, &d.to);
                        }
                    }
                }
            }
            let _ = tx.send(TurnMsg::Done(Box::new(agent), result));
        });
        self.console.log.bottom();
    }

    /// Returns true when the line should end the session.
    fn submit_line(&mut self, text: String) {
        let text = text.trim_end().to_string();
        if text.is_empty() {
            return;
        }
        if let Some(path) = self.pending_rename.take() {
            // The rename prompt (upstream `ask`): whatever is typed names the session.
            let title = text.trim();
            if !title.is_empty() {
                let _ = session::set_title(&path, title);
            }
            self.open_resume_picker_scoped(self.resume_everywhere);
            return;
        }
        if self.busy {
            if self.text_has_images(&text) {
                // Images go with a new message (upstream `handle`).
                self.notice("Images go with a new message once the model is done (esc stops it); your message is back in the input.");
                let len = text.chars().count();
                self.input.set_document(&text, len);
                return;
            }
            self.pending.push(text);
            return;
        }
        if text.starts_with('!') {
            self.shell_line(&text);
            return;
        }
        if let Some(rest) = text.strip_prefix('/') {
            let mut parts = rest.splitn(2, char::is_whitespace);
            let name = parts.next().unwrap_or("");
            let arg = parts.next().unwrap_or("").trim();
            if self.handle_command(name, arg) {
                self.quit = true;
                return;
            }
            if matches!(
                name,
                "help" | "quit" | "exit" | "q" | "new" | "transcript" | "status" | "model"
                    | "effort" | "thinking" | "resume" | "rename" | "fork" | "branch" | "diff"
                    | "copy" | "export" | "usage" | "skills" | "undo" | "theme" | "mouse" | "vim"
                    | "login" | "logout"
            ) {
                return;
            }
            // A project command or skill by name becomes a message (upstream `handle`).
            let expanded = self.agent.as_ref().and_then(|agent| {
                usercommands::expand(&workdir_of(agent), &text, trusted(agent), COMMAND_NAMES)
            });
            match expanded {
                Some(expanded) => self.start_turn(expanded),
                None => self.notice(&format!("unknown command /{name}")),
            }
            return;
        }
        if !self.busy && self.credentials_missing() {
            // Nothing to sign requests with: the message waits in the input
            // while the person signs in (upstream `handle`).
            let len = text.chars().count();
            self.input.set_document(&text, len);
            if self.login() {
                self.say("Your message is back in the input: Enter sends it.", "dim");
            }
            return;
        }
        let expanded = self.agent.as_ref().and_then(|agent| {
            usercommands::expand(&workdir_of(agent), &text, trusted(agent), COMMAND_NAMES)
        });
        self.start_turn(expanded.unwrap_or(text));
    }

    fn handle_command(&mut self, name: &str, arg: &str) -> bool {
        match name {
            "help" => {
                self.notice(
                    "/new  /quit  /transcript  /model [name]  /effort [level]  /thinking [mode]\n\
                     /status  /resume [id]  !command (shares output)  !!command (does not)\n\
                     Esc/Ctrl-C stops a running turn · PgUp/PgDn and the wheel scroll · Ctrl-D quits",
                );
                false
            }
            "quit" | "exit" | "q" => true,
            "new" => {
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                match session::new_session(&cwd) {
                    Ok(dir) => {
                        self.agent = Some(fresh_agent(&dir));
                        self.forget_inputs();
                        self.refresh_labels();
                        self.refresh_menu_sources();
                        let label = self.session_label.clone();
                        self.notice(&format!("new session {label}"));
                    }
                    Err(e) => self.notice(&format!("{e:#}")),
                }
                false
            }
            "transcript" => {
                if let Some(agent) = self.agent.as_ref() {
                    match serde_json::to_string_pretty(&json!({"items": agent.items})) {
                        Ok(text) => self.print_lines("notice", &[text]),
                        Err(e) => self.notice(&format!("{e:#}")),
                    }
                }
                false
            }
            "status" => {
                let line = self.agent.as_ref().map(|a| a.status_line()).unwrap_or_default();
                if !line.is_empty() {
                    self.notice(&line);
                }
                false
            }
            "model" => {
                if arg.is_empty() {
                    self.open_model_picker();
                } else {
                    self.model_arg(arg);
                }
                false
            }
            "effort" => {
                self.effort_command(arg);
                false
            }
            "thinking" => {
                if arg.is_empty() {
                    let current = self
                        .renderer
                        .lock()
                        .map(|r| r.thinking.clone())
                        .unwrap_or_else(|_| "titles".to_string());
                    let about: [(&str, &str); 3] = [
                        ("titles", "not in the conversation (the default; -p prints one line per step)"),
                        ("full", "each step's whole summary in the conversation"),
                        ("off", "nothing anywhere"),
                    ];
                    let rows: Vec<(String, String)> = about
                        .iter()
                        .map(|(m, a)| {
                            (
                                m.to_string(),
                                if *m == current.as_str() {
                                    format!("current · {a}")
                                } else {
                                    a.to_string()
                                },
                            )
                        })
                        .collect();
                    let initial = THINKING_MODES.iter().position(|m| *m == current).unwrap_or(0);
                    self.picker = Some(Picker {
                        state: SelectState::new("Reasoning summaries", rows, initial, false, None),
                        subtitle: String::new(),
                        keys_hint: String::new(),
                        kind: PickerKind::Thinking,
                    });
                } else {
                    self.finish_thinking(arg.to_string());
                }
                false
            }
            "resume" => {
                if arg.is_empty() {
                    self.open_resume_picker();
                } else {
                    match session::resolve(arg) {
                        Ok(dir) => self.switch_to_dir(&dir),
                        Err(e) => self.notice(&format!("{e:#}")),
                    }
                }
                false
            }
            "rename" => {
                if arg.is_empty() {
                    self.notice("Usage: /rename <title>");
                } else if let Some(agent) = self.agent.as_ref() {
                    let dir = agent.h.clone();
                    let _ = session::set_title(&dir, arg);
                    self.notice(&format!("Renamed: {arg}"));
                }
                false
            }
            "fork" | "branch" => {
                self.fork_command();
                false
            }
            "diff" => {
                self.diff_command(arg);
                false
            }
            "copy" => {
                self.copy_command(arg);
                false
            }
            "export" => {
                self.export_command(arg);
                false
            }
            "usage" => {
                self.usage_command();
                false
            }
            "skills" => {
                self.skills_command();
                false
            }
            "undo" => {
                self.undo_command();
                false
            }
            "theme" => {
                self.theme_command(arg);
                false
            }
            "vim" => {
                let on = match arg {
                    "on" => true,
                    "off" => false,
                    _ => !self.vim,
                };
                self.vim = on;
                self.vi.reset_mode();
                let _ = session::save_setting(
                    "editor_mode",
                    json!(if on { "vim" } else { "emacs" }),
                );
                self.notice(if on {
                    "Vim keys in the input: Esc for normal mode (Esc there stops the model), i to type again. /vim turns them off."
                } else {
                    "The usual keys in the input again."
                });
                false
            }
            "login" => {
                self.login();
                false
            }
            "logout" => {
                self.logout();
                false
            }
            "mouse" => {
                self.mouse_capture = if arg == "on" {
                    true
                } else if arg == "off" {
                    false
                } else {
                    !self.mouse_capture
                };
                let _ = session::save_setting("mouse", json!(self.mouse_capture));
                if self.mouse_capture {
                    self.notice(
                        "Mouse on: the wheel scrolls the conversation and a drag copies (Option-drag selects as the \
                         terminal does). /mouse turns it off.",
                    );
                } else {
                    self.notice(
                        "Mouse off: select and copy as the terminal does; PgUp and PgDn scroll. /mouse turns it on.",
                    );
                }
                false
            }
            _ => false,
        }
    }

    /// This session's config as a JSON value (upstream `agent.cfg`).
    fn cfg_value(&self) -> Value {
        self.agent
            .as_ref()
            .map(|a| serde_json::to_value(&a.cfg).unwrap_or(Value::Null))
            .unwrap_or(Value::Null)
    }

    fn credentials_missing(&self) -> bool {
        session::credentials_problem(&self.cfg_value()).is_some()
    }

    /// Whether any credential exists at all (upstream `credentials()` non-empty).
    fn has_any_credential(&self) -> bool {
        let store = auth::read_store();
        if store.active.as_ref().map(|id| store.accounts.get(id))
            .map(|a| a.map(|a| !a.refresh_token.is_empty()).unwrap_or(false))
            .unwrap_or(false)
        {
            return true;
        }
        if session::saved_api_key(Some("COPILOT_GITHUB_TOKEN")).is_some()
            || std::env::var("GH_TOKEN").map(|v| !v.is_empty()).unwrap_or(false)
        {
            return true;
        }
        crate::cli_cmds::KEY_SERVICES.iter().any(|(_, _, _, e)| {
            std::env::var(e).map(|v| !v.is_empty()).unwrap_or(false)
                || store.api_keys().contains_key(*e)
        })
    }

    /// The boundary this session runs in, for a session that takes its place
    /// (upstream `permissions`).
    fn permissions(&self) -> Value {
        let cfg = self.cfg_value();
        let mut out = serde_json::Map::new();
        for k in ui::PERMISSION_KEYS {
            if let Some(v) = cfg.get(*k) {
                out.insert(k.to_string(), v.clone());
            }
        }
        Value::Object(out)
    }

    /// One modal `select` (upstream `select`): the picked row, or None.
    fn pick(&self, title: &str, rows: Vec<(String, String)>, subtitle: &str, filterable: bool) -> Option<usize> {
        match crate::tui::run_select(title, rows, subtitle, 0, filterable, None) {
            Some(SelectOutcome::Pick(Some(i))) => Some(i),
            _ => None,
        }
    }

    /// What the service's address leaves open (upstream `ask_places`); None
    /// when the person stops, and then nothing is saved.
    fn ask_places(&mut self, service: &str, label: &str) -> Option<Vec<(String, String)>> {
        let hints = [
            ("region", "Where its models are called, like us-east-1 or eu-west-1."),
            ("resource", "Your resource's name, as it appears in its endpoint address."),
            ("project", "Your Google Cloud project's ID, as `gcloud config get project` shows it."),
        ];
        let offered = session::service_places(service);
        let preset_base = session::services()
            .get(service)
            .and_then(|p| p.get("api_base"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut order: Vec<String> = Vec::new();
        for part in preset_base.split('{').skip(1) {
            if let Some(end) = part.find('}') {
                let name = part[..end].to_string();
                if !order.contains(&name) {
                    order.push(name);
                }
            }
        }
        let mut places: Vec<(String, String)> = Vec::new();
        for place in &order {
            let hint = hints.iter().find(|(p, _)| p == place).map(|(_, h)| *h).unwrap_or("");
            let default = offered.get(place).cloned().unwrap_or_default();
            let title = format!("{label} {place}");
            // The modal loops leave raw mode off; resume_terminal at the
            // end of the flow turns it (and the alt screen) back on.
            let answer = crate::tui::run_ask(&title, hint, &default, false)?;
            let value = answer.trim().to_string();
            if let Some(problem) = session::place_problem(place, &value) {
                self.say(&format!("{problem} Nothing was saved."), "dim");
                return None;
            }
            places.push((place.clone(), value));
        }
        Some(places)
    }

    /// Ask for an API key without showing it and save it (upstream `login_key`).
    fn login_key(&mut self, service: &str, default: bool) {
        let Some((label, provider_name, name)) = crate::cli_cmds::key_service(service) else {
            return;
        };
        let Some(places) = self.ask_places(service, label) else { return };
        let preset = session::services().get(service).cloned().unwrap_or(Value::Null);
        let mut model: Option<String> = None;
        let deployment = preset
            .get("deployment")
            .map(|v| v.as_bool().unwrap_or(!v.is_null()))
            .unwrap_or(false);
        if deployment {
            let offered = preset.get("model").and_then(Value::as_str).unwrap_or("");
            let title = format!("{label} deployment name");
            match crate::tui::run_ask(
                &title,
                "The name the model was given when it was deployed.",
                offered,
                false,
            ) {
                Some(m) if !m.trim().is_empty() => model = Some(m.trim().to_string()),
                _ => return,
            }
        }
        let where_path = ui::short_path(&auth::auth_path());
        let key = crate::tui::run_secret(
            &format!("{label} API key"),
            &format!(
                "Paste or type it; it is not shown. It is saved in {where_path}, which only your account can read."
            ),
        );
        let Some(key) = key.filter(|k| !k.is_empty()) else {
            self.say("No key given; nothing was saved.", "dim");
            return;
        };
        let (said, other_default) = crate::cli_cmds::save_key(
            label,
            Some(provider_name),
            name,
            &key,
            default,
            Some(service),
            &places,
            model.as_deref(),
        );
        self.say(&format!("{label} API key saved in {where_path}."), "ok");
        for line in said.iter().skip(1) {
            self.say(line, "dim");
        }
        if std::env::var(name).map(|v| !v.is_empty()).unwrap_or(false) {
            self.say(
                &format!("{name} is set in the environment and comes first; the saved key is used when it is not."),
                "dim",
            );
        }
        if other_default
            && self.pick(
                &format!("Use {label} for new sessions?"),
                vec![
                    ("Yes".to_string(), format!("new sessions use {label} and its models")),
                    (
                        "No".to_string(),
                        format!("keep the provider you have; `freehand --provider {provider_name}` uses this key"),
                    ),
                ],
                "",
                false,
            ) == Some(0)
        {
            let extra = session::settings_for_service(service, &places, model.as_deref());
            match session::set_default_provider(provider_name, Some(&extra)) {
                Ok(dropped) => {
                    let gone = if dropped.is_empty() {
                        String::new()
                    } else {
                        format!(
                            " (removed the previous provider's {} from {})",
                            dropped.join(", "),
                            ui::short_path(&session::settings_path())
                        )
                    };
                    self.say(&format!("New sessions use {label}{gone}."), "dim");
                }
                Err(e) => self.say(&format!("Saved the key, but the settings could not be updated: {e}"), "err"),
            }
        }
    }

    /// Point new sessions at a Vertex AI service (upstream `login_google`).
    fn login_google(&mut self, service: &str) {
        let Some((_, label, provider_name)) =
            crate::cli_cmds::GOOGLE_SERVICES.iter().find(|(s, _, _)| *s == service).cloned()
        else {
            return;
        };
        let problem = auth::google_problem();
        if problem.as_deref() == Some(auth::GOOGLE_INSTALL) {
            if let Some(p) = &problem {
                self.say(p, "dim");
            }
            return;
        }
        let Some(places) = self.ask_places(service, label) else { return };
        let extra = session::settings_for_service(service, &places, None);
        let project = places.iter().find(|(p, _)| p == "project").map(|(_, v)| v.as_str()).unwrap_or("");
        match session::set_default_provider(provider_name, Some(&extra)) {
            Ok(dropped) => {
                let gone = if dropped.is_empty() {
                    String::new()
                } else {
                    format!(" (removed the previous provider's {})", dropped.join(", "))
                };
                self.say(&format!("New sessions use {label} in the project {project}{gone}."), "ok");
            }
            Err(e) => {
                self.say(&format!("Saved the settings, but they could not be saved: {e}"), "err");
                return;
            }
        }
        if let Some(p) = &problem {
            self.say(p, "dim");
        }
    }

    /// Sign in with ChatGPT (upstream `login_chatgpt`). Deviation: the Rust
    /// build's sign-in is the paste-back callback flow of `auth::login`
    /// (the same one `freehand login` uses), run on the plain terminal.
    fn login_chatgpt(&mut self) {
        if let Some(hint) = crate::cli_cmds::remote_sign_in(1455) {
            self.say(&hint, "warn");
        }
        let before: Vec<String> = auth::read_store().accounts.keys().cloned().collect();
        self.suspend_terminal();
        let result = auth::login(None, None, None, None);
        self.resume_terminal();
        self.full_redraw = true;
        let v = match result {
            Ok(v) => v,
            Err(e) => {
                self.say(&format!("Sign-in failed: {e:#}"), "err");
                return;
            }
        };
        let subject = v.get("subject").and_then(Value::as_str).unwrap_or("").to_string();
        let email = v.get("email").and_then(Value::as_str).unwrap_or("").to_string();
        if auth::active_account().map(|a| !a.plan_usage).unwrap_or(false) {
            self.say(
                "Plan usage was not granted, so Freehand cannot use your ChatGPT plan with this sign-in. \
                 /login again and allow it, or save an API key.",
                "warn",
            );
            return;
        }
        let who = if email.is_empty() { subject.clone() } else { email };
        self.say(&format!("Signed in with ChatGPT as {who}."), "ok");
        if !before.contains(&subject) {
            self.say(
                &format!(
                    "You're using your ChatGPT plan — Freehand's requests count toward your ChatGPT plan \
                     usage. Manage usage: {}",
                    auth::USAGE_URL
                ),
                "ok",
            );
        }
    }

    /// After a sign-in: can this session use it? (upstream `adopt_credentials`).
    fn adopt_credentials(&mut self) -> bool {
        if !self.credentials_missing() {
            return true;
        }
        let Some(agent) = self.agent.as_ref() else { return false };
        if !agent.items.is_empty() || self.busy {
            return false;
        }
        let before_dir = agent.h.clone();
        let cwd = workdir_of(agent);
        let perms = self.permissions();
        let Ok(d) = session::create(Some(&cwd), true, Some(&perms), true, None) else {
            return false;
        };
        let cfg = util::read_json(&d.join("config.json"))
            .ok()
            .flatten()
            .unwrap_or_else(|| json!({}));
        let usable = session::credentials_problem(&cfg).is_none();
        ui::discard(if usable { &before_dir } else { &d });
        if usable {
            let model = cfg.get("model").and_then(Value::as_str).unwrap_or("");
            let provider_name = cfg.get("provider").and_then(Value::as_str).unwrap_or("");
            self.switch_to_dir_msg(&d, Some(format!("This session now uses {model} ({provider_name}).")));
        }
        usable
    }

    /// The modal loops draw downward from the cursor; from the input that
    /// runs off the bottom of the screen, so start them at the top.
    fn modal_home(&self) {
        let mut out = std::io::stdout().lock();
        let _ = execute!(out, crossterm::cursor::MoveTo(0, 0));
        let _ = out.flush();
    }

    /// The ways to give Freehand something to sign its requests with, as a
    /// list to pick from (upstream `login`). Returns whether this session
    /// has it afterwards.
    fn login(&mut self) -> bool {
        self.modal_home();
        let ready = self.login_inner();
        self.resume_terminal();
        self.full_redraw = true;
        ready
    }

    fn login_inner(&mut self) -> bool {
        let missing = self.credentials_missing();
        let rows: Vec<(String, String)> = [
            ("Continue with ChatGPT", "your Plus or Pro plan; opens the browser"),
            ("Paste an OpenAI API key", "kept in auth.json, never shown"),
            ("Paste an Anthropic API key", "for Claude models; kept the same way"),
            ("Another service: OpenRouter, DeepSeek, Gemini…", "paste its API key; or a gateway or local server"),
            ("Continue with GitHub Copilot", "your Copilot subscription; requires the optional official SDK"),
        ]
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();
        let subtitle = format!(
            "{}{}",
            if missing { "Nothing to sign requests with yet. " } else { "" },
            "Pick how the model is reached; /login brings this list back."
        );
        let pick = self.pick(if missing { "Set up Freehand" } else { "Sign in" }, rows, &subtitle, false);
        if pick == Some(3) {
            let other: Vec<String> = crate::cli_cmds::KEY_SERVICES
                .iter()
                .map(|(s, ..)| *s)
                .chain(crate::cli_cmds::GOOGLE_SERVICES.iter().map(|(s, ..)| *s))
                .filter(|s| *s != "openai" && *s != "anthropic")
                .map(|s| s.to_string())
                .collect();
            let mut rows: Vec<(String, String)> = other
                .iter()
                .map(|k| {
                    let label = crate::cli_cmds::key_service(k)
                        .map(|(l, _, _)| l.to_string())
                        .or_else(|| {
                            crate::cli_cmds::GOOGLE_SERVICES
                                .iter()
                                .find(|(s, ..)| s == k)
                                .map(|(_, l, _)| (*l).to_string())
                        })
                        .unwrap_or_default();
                    let model = session::services()
                        .get(k.as_str())
                        .and_then(|p| p.get("model"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    (label, model)
                })
                .collect();
            rows.push((
                "A gateway or a local server".to_string(),
                "LiteLLM, Ollama, vLLM: how to set one up".to_string(),
            ));
            let got = self.pick(
                "Which service?",
                rows,
                "Its API key (for Vertex AI, the project) is asked for next; a key is kept in auth.json.",
                true,
            );
            let Some(got) = got else { return !missing };
            if got < other.len() {
                let svc = other[got].clone();
                if crate::cli_cmds::GOOGLE_SERVICES.iter().any(|(s, ..)| *s == svc) {
                    self.login_google(&svc);
                } else {
                    self.login_key(&svc, true);
                }
                return self.adopt_credentials();
            }
            self.say(
                &format!(
                    "A gateway (LiteLLM, OpenRouter) or a local server (Ollama, vLLM) is named in {}: \
                     \"api_base\" and \"provider\", or \"gateway\" for one that serves several model families. \
                     `freehand login --key-env NAME` saves its key.\nHow to: docs/gateway.md · {}",
                    ui::short_path(&session::settings_path()),
                    ui::GATEWAY_DOC
                ),
                "info",
            );
            return !missing;
        }
        if pick == Some(4) {
            // Deviation: Copilot sign-in goes through the official SDK runtime, which this build
            // does not bundle (the paste-back ChatGPT sign-in and API keys work).
            self.say(
                "GitHub Copilot sign-in uses the official Copilot SDK runtime, which this Rust build does not \
                 bundle. Use `freehand login` (ChatGPT) or `freehand login openai` (an API key) instead.",
                "err",
            );
        } else if pick == Some(0) {
            self.login_chatgpt();
        } else if pick == Some(1) || pick == Some(2) {
            self.login_key(if pick == Some(1) { "openai" } else { "anthropic" }, false);
        }
        let ready = if pick.is_some() { self.adopt_credentials() } else { !missing };
        if missing && !ready {
            self.say("Nothing to sign requests with yet: /login brings the choices back.", "warn");
        }
        ready
    }

    /// Remove a credential: the one there is, or the one picked when there
    /// are several (upstream `logout`).
    fn logout(&mut self) {
        self.modal_home();
        self.logout_inner();
        self.resume_terminal();
        self.full_redraw = true;
    }

    fn logout_inner(&mut self) {
        let store = auth::read_store();
        let mut found: Vec<(String, String, String)> = Vec::new();
        if let Some(acct) = store.active.as_ref().and_then(|id| store.accounts.get(id)) {
            if !acct.refresh_token.is_empty() {
                found.push(("chatgpt".to_string(), "ChatGPT sign-in".to_string(), acct.email.clone()));
            }
        }
        for name in store.api_keys().keys() {
            let service = crate::cli_cmds::KEY_SERVICES
                .iter()
                .find(|(_, _, _, e)| *e == name)
                .map(|(_, l, _, _)| *l);
            let label = service.map(|s| format!("{s} API key")).unwrap_or_else(|| format!("API key {name}"));
            found.push((name.clone(), label, format!("saved as {name}")));
        }
        if found.is_empty() {
            let suffix = if self.has_any_credential() {
                " A key in the environment is not Freehand's to remove."
            } else {
                ""
            };
            self.say(
                &format!("Nothing to remove: no ChatGPT sign-in and no saved API key.{suffix}"),
                "dim",
            );
            return;
        }
        let mut chosen: Vec<(String, String, String)> = found.clone();
        if found.len() > 1 {
            let mut rows: Vec<(String, String)> =
                found.iter().map(|(_, l, d)| (l.clone(), d.clone())).collect();
            rows.push(("All of them".to_string(), "the sign-in and every saved key".to_string()));
            let Some(pick) = self.pick(
                "Remove which credential?",
                rows,
                "It is removed from auth.json; a key in the environment is not touched.",
                false,
            ) else {
                return;
            };
            if pick < found.len() {
                chosen = vec![found[pick].clone()];
            }
        }
        for (what, label, _) in &chosen {
            if what == "chatgpt" {
                let (done, got) = crate::tui::run_wait(
                    "Revoking the ChatGPT sign-in",
                    None,
                    move || Ok::<bool, String>(crate::cli_cmds::logout_chatgpt()),
                );
                let revoked = got.and_then(|r| r.ok()).unwrap_or(false);
                self.say(
                    if done && revoked {
                        "Signed out of ChatGPT."
                    } else if done {
                        "Signed out of ChatGPT here; revocation was not confirmed."
                    } else {
                        "Still revoking the ChatGPT sign-in in the background."
                    },
                    "info",
                );
            } else {
                let mut store = auth::read_store();
                let _ = store.set_api_key(what, None);
                let env_note = if std::env::var(what).map(|v| !v.is_empty()).unwrap_or(false) {
                    format!(" {what} is still set in the environment and stays in use.")
                } else {
                    String::new()
                };
                self.say(&format!("Removed the saved {label}.{env_note}"), "info");
            }
        }
        if self.credentials_missing() {
            self.say("This session has nothing to sign requests with now: /login.", "warn");
        }
    }

    /// `/effort [level]`: bare opens the picker over what the model takes;
    /// `off`/`on` are the names the picker shows for none/high.
    fn effort_command(&mut self, arg: &str) {
        let (offered, model, current) = match self.agent.as_ref() {
            Some(agent) => {
                let cfgv = serde_json::to_value(&agent.cfg).unwrap_or(Value::Null);
                (
                    session::model_efforts(&cfgv, None),
                    agent.cfg.model.clone(),
                    agent.cfg.reasoning_effort.clone(),
                )
            }
            None => return,
        };
        if offered.is_empty() {
            self.notice(&format!("The reasoning effort of {model} cannot be set."));
            return;
        }
        let arg = if arg == "off" {
            "none"
        } else if arg == "on" && offered == ["none".to_string(), "high".to_string()] {
            "high"
        } else {
            arg
        };
        if arg.is_empty() {
            let rows: Vec<(String, String)> = offered
                .iter()
                .map(|e| {
                    (
                        ui::effort_label(e, &offered),
                        if *e == current { "current".into() } else { String::new() },
                    )
                })
                .collect();
            let initial = offered.iter().position(|e| *e == current).unwrap_or(0);
            self.picker = Some(Picker {
                state: SelectState::new("Reasoning effort", rows, initial, false, None),
                subtitle: String::new(),
                keys_hint: String::new(),
                kind: PickerKind::Effort { offered },
            });
        } else {
            self.finish_effort(arg.to_string());
        }
    }

    fn finish_effort(&mut self, arg: String) {
        let (offered, model) = match self.agent.as_ref() {
            Some(agent) => {
                let cfgv = serde_json::to_value(&agent.cfg).unwrap_or(Value::Null);
                (session::model_efforts(&cfgv, None), agent.cfg.model.clone())
            }
            None => return,
        };
        let applied = {
            let agent = self.agent.as_mut().unwrap();
            if offered.contains(&arg) {
                agent.cfg.reasoning_effort = arg.clone();
                let _ = save_config(agent);
                agent.save_transcript(true);
                true
            } else {
                false
            }
        };
        if !applied && !arg.is_empty() {
            self.notice(&format!("{model} takes the effort {}", ui::efforts_text(&offered)));
        }
        let cur = self
            .agent
            .as_ref()
            .map(|a| a.cfg.reasoning_effort.clone())
            .unwrap_or_default();
        self.notice(&format!(
            "Reasoning effort: {}",
            ui::effort_label(&cur, &offered)
        ));
    }

    fn finish_thinking(&mut self, arg: String) {
        let current = self
            .renderer
            .lock()
            .map(|r| r.thinking.clone())
            .unwrap_or_else(|_| "titles".to_string());
        let arg = if THINKING_MODES.contains(&arg.as_str()) {
            arg
        } else {
            self.notice(&format!("use one of: {}", THINKING_MODES.join(", ")));
            current
        };
        if let Ok(mut r) = self.renderer.lock() {
            r.thinking = arg.clone();
        }
        let _ = session::save_setting("show_thinking", json!(arg));
        self.notice(&format!(
            "Reasoning summaries: {arg} (the full text is always kept in the transcript)"
        ));
    }

    fn fresh_snaps(&self) -> Option<crate::snapshots::Snapshots> {
        self.agent
            .as_ref()
            .map(|a| crate::snapshots::Snapshots::new(&a.h, &workdir_of(a)))
    }

    fn undo_command(&mut self) {
        let Some(mut snaps) = self.fresh_snaps() else { return };
        if let Some(d) = snaps.disabled.clone() {
            self.notice(&d);
            return;
        }
        if let Some((before, paths)) = snaps.overwritten.clone() {
            snaps.overwritten = None;
            if !paths.is_empty() {
                let listing = join_paths(&paths, 20);
                self.picker = Some(Picker {
                    state: SelectState::new(
                        &format!(
                            "Put back your changes to {} that the rewind replaced?",
                            ui::fit(&listing, 60)
                        ),
                        vec![
                            ("No, undo the last turn instead".into(), String::new()),
                            ("Yes, put them back".into(), String::new()),
                        ],
                        0,
                        false,
                        None,
                    ),
                    subtitle: String::new(),
                    keys_hint: String::new(),
                    kind: PickerKind::PutBack { before, paths },
                });
                return;
            }
        }
        self.undo_flow(&mut snaps);
    }

    fn undo_flow(&mut self, snaps: &mut crate::snapshots::Snapshots) {
        let entries = snaps.entries();
        if entries.is_empty() {
            self.notice("Nothing to undo in this session.");
            return;
        }
        let last = entries.last().unwrap().clone();
        let changes = match snaps.changes_since(&last.commit) {
            Ok(c) => c,
            Err(e) => {
                self.notice(&format!("The files could not be restored: {e}"));
                return;
            }
        };
        let label = ui::label_text(&json!({ "label": last.label }));
        if changes.is_empty() {
            let _ = snaps.save_entries(&entries[..entries.len() - 1]);
            self.notice(&format!(
                "No file changes since before “{label}”. /undo again to go further back."
            ));
            return;
        }
        let mut lines = vec![format!(
            "Restore the files to how they were before “{label}”:"
        )];
        for (status, path) in changes.iter().take(30) {
            let name = match status.as_str() {
                "A" => "remove (added)",
                "M" => "restore",
                "D" => "restore (deleted)",
                other => other,
            };
            lines.push(format!("  {name:<18}{path}"));
        }
        if changes.len() > 30 {
            lines.push(format!("  … {} more", changes.len() - 30));
        }
        self.print_lines("notice", &lines);
        self.picker = Some(Picker {
            state: SelectState::new(
                "Undo these changes?",
                vec![
                    ("No, keep them".into(), String::new()),
                    ("Yes, restore these files".into(), String::new()),
                ],
                0,
                false,
                None,
            ),
            subtitle: String::new(),
            keys_hint: String::new(),
            kind: PickerKind::UndoConfirm,
        });
    }

    fn undo_flow_fresh(&mut self) {
        if let Some(mut snaps) = self.fresh_snaps() {
            self.undo_flow(&mut snaps);
        }
    }

    fn do_undo(&mut self, force: bool) {
        let Some(mut snaps) = self.fresh_snaps() else { return };
        match snaps.undo(false, force) {
            Ok(Some((entry, done))) => self.undone_notice(&entry.label, &done),
            Ok(None) => self.notice("Nothing to undo in this session."),
            Err(crate::snapshots::SnapshotError::Conflict { message, .. }) if !force => {
                self.notice(&message);
                self.picker = Some(Picker {
                    state: SelectState::new(
                        "Overwrite those changes too?",
                        vec![
                            (
                                "No, keep my changes".into(),
                                "nothing is restored".into(),
                            ),
                            (
                                "Yes, overwrite them".into(),
                                "/undo right after puts them back".into(),
                            ),
                        ],
                        0,
                        false,
                        None,
                    ),
                    subtitle: String::new(),
                    keys_hint: String::new(),
                    kind: PickerKind::UndoOverwrite,
                });
            }
            Err(e) => self.notice(&format!("The files could not be restored: {e}")),
        }
    }

    fn undone_notice(&mut self, label: &str, done: &[(String, String)]) {
        let paths: Vec<String> = done.iter().map(|(_, p)| p.clone()).collect();
        let listing = join_paths(&paths, 20);
        if let Some(agent) = self.agent.as_mut() {
            agent.notes.push(format!(
                "[harness] the user undid the file changes made since their message “{label}”; \
                 these files are back to their earlier state: {listing}."
            ));
        }
        let n = done.len();
        self.notice(&format!(
            "Undone: {n} file{} restored. The model will be told with your next message.",
            if n == 1 { "" } else { "s" }
        ));
    }

    /// Esc Esc on what is typed (upstream `clear_input`): cleared, not lost —
    /// ↑ brings it back, as it does a sent message.
    fn clear_input(&mut self) {
        let text = std::mem::take(&mut self.input.text);
        self.input.cursor = 0;
        self.history_idx = None;
        self.history_stash.clear();
        if !text.is_empty() {
            self.history.push(text.clone());
            self.store_history(&text);
        }
        self.flash("Cleared · ↑ brings it back", 2.0);
    }

    /// Esc Esc on an empty input (upstream `rewind`): pick one of your
    /// messages to go back to before.
    fn open_rewind(&mut self) {
        let Some(agent) = self.agent.as_ref() else { return };
        let dir = agent.h.clone();
        let shown: Vec<Value> = crate::export::timeline(&dir)
            .into_iter()
            .filter(|e| {
                e.get("kind").and_then(Value::as_str) == Some("user")
                    && !e.get("queued").is_some_and(|v| v.as_bool().unwrap_or(!v.is_null()))
            })
            .collect();
        if shown.is_empty() {
            self.notice("Nothing to rewind yet.");
            return;
        }
        let records = Self::read_messages(&dir);
        let offset = shown.len() as i64 - records.len() as i64;
        let rows: Vec<(String, String)> = shown
            .iter()
            .enumerate()
            .map(|(i, e)| {
                let text = e.get("text").and_then(Value::as_str).unwrap_or("");
                let first = text.trim().lines().next().unwrap_or("").to_string();
                let ago = (i as i64 - offset >= 0)
                    .then(|| records.get((i as i64 - offset) as usize))
                    .flatten()
                    .and_then(|r| r.get("time").and_then(Value::as_f64))
                    .map(ui::ago)
                    .unwrap_or_default();
                (first, ago)
            })
            .collect();
        let initial = shown.len() - 1;
        self.picker = Some(Picker {
            state: SelectState::new(
                "Rewind",
                rows,
                initial,
                true,
                None,
            ),
            subtitle: "Go back to before one of your messages: the conversation, the files, or both"
                .to_string(),
            keys_hint: String::new(),
            kind: PickerKind::Rewind { shown, records, offset },
        });
    }

    fn read_messages(dir: &Path) -> Vec<Value> {
        crate::util::read_json(&dir.join("messages.json"))
            .ok()
            .flatten()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
    }

    /// Where the transcript goes back to (upstream `cut_point`): before the
    /// message's item (and any notes sent with it); None when a context edit
    /// took the message out of the transcript.
    fn cut_point(&self, record: Option<&Value>, text: &str, nth: usize) -> Option<usize> {
        let agent = self.agent.as_ref()?;
        let snippet: String = text.trim().chars().take(200).collect();
        let found: Vec<usize> = agent
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                !snippet.is_empty() && crate::ui::user_item_text(item).contains(snippet.as_str())
            })
            .map(|(i, _)| i)
            .collect();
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

    /// The message picked: what rewinding to before it could restore
    /// (upstream `rewind`'s options).
    fn rewind_choice(&mut self, shown: Vec<Value>, records: Vec<Value>, offset: i64, pick: usize) {
        if pick >= shown.len() {
            return;
        }
        let text = shown[pick]
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let first_of = |e: &Value| {
            e.get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .lines()
                .next()
                .unwrap_or("")
                .to_string()
        };
        let first = first_of(&shown[pick]);
        let rec_idx = pick as i64 - offset;
        let record = if rec_idx >= 0 && (rec_idx as usize) < records.len() {
            Some(records[rec_idx as usize].clone())
        } else {
            None
        };
        let nth = shown[..pick].iter().filter(|e| first_of(e) == first).count();
        let cut = self.cut_point(record.as_ref(), &text, nth);
        let commit = record
            .as_ref()
            .and_then(|r| r.get("commit"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut changes: Vec<(String, String)> = Vec::new();
        if !commit.is_empty() {
            if let Some(mut snaps) = self.fresh_snaps() {
                if snaps.disabled.is_none() {
                    changes = snaps.changes_since(&commit).unwrap_or_default();
                }
            }
        }
        let files = format!(
            "{} file{}",
            changes.len(),
            if changes.len() == 1 { "" } else { "s" }
        );
        let mut options: Vec<String> = Vec::new();
        if !changes.is_empty() && cut.is_some() {
            options.push("Restore code and conversation".to_string());
        }
        if cut.is_some() {
            options.push("Restore conversation".to_string());
        }
        if !changes.is_empty() {
            options.push("Restore code".to_string());
        }
        if options.is_empty() {
            self.notice("Nothing to restore: the files have not changed since, and a context edit took this message out of the transcript.");
            return;
        }
        options.push("Never mind".to_string());
        let rows: Vec<(String, String)> = options
            .iter()
            .map(|o| {
                let detail = match o.as_str() {
                    "Restore code and conversation" => {
                        format!("{files} and everything from this message on")
                    }
                    "Restore conversation" => "keep the files as they are".to_string(),
                    "Restore code" => format!("{files}; keep the conversation"),
                    _ => String::new(),
                };
                (o.clone(), detail)
            })
            .collect();
        let keep = usize::try_from(rec_idx).unwrap_or(0);
        self.picker = Some(Picker {
            state: SelectState::new(
                &format!("Rewind to before “{}”", ui::fit(&first, 50)),
                rows,
                0,
                false,
                None,
            ),
            subtitle: String::new(),
            keys_hint: String::new(),
            kind: PickerKind::RewindWhat {
                state: Box::new(RewindState {
                    pick,
                    text,
                    first,
                    commit,
                    cut,
                    keep,
                    changes,
                    options,
                    what: String::new(),
                }),
            },
        });
    }

    /// Do the picked rewind (upstream `rewind`'s tail); on a snapshot
    /// conflict, ask before overwriting (upstream `overwrite_ok`).
    fn apply_rewind(&mut self, st: &RewindState, force: bool) {
        let code = st.what.contains("code");
        let talk = st.what.contains("conversation");
        let changes = &st.changes;
        if code && !st.commit.is_empty() && !changes.is_empty() {
            let Some(mut snaps) = self.fresh_snaps() else { return };
            match snaps.restore_to(&st.commit, true, force) {
                Ok(_) => {}
                Err(crate::snapshots::SnapshotError::Conflict { message, .. }) if !force => {
                    self.notice(&message);
                    let st = st.clone();
                    self.picker = Some(Picker {
                        state: SelectState::new(
                            "Overwrite those changes too?",
                            vec![
                                (
                                    "No, keep my changes".into(),
                                    "nothing is restored".into(),
                                ),
                                (
                                    "Yes, overwrite them".into(),
                                    "/undo right after puts them back".into(),
                                ),
                            ],
                            0,
                            false,
                            None,
                        ),
                        subtitle: String::new(),
                        keys_hint: String::new(),
                        kind: PickerKind::RewindOverwrite { state: Box::new(st) },
                    });
                    return;
                }
                Err(e) => {
                    self.notice(&format!("The files could not be restored: {e}"));
                    return;
                }
            }
        }
        let paths: Vec<String> = changes.iter().map(|(_, p)| p.clone()).collect();
        let listing = join_paths(&paths, 20);
        let files = format!(
            "{} file{}",
            changes.len(),
            if changes.len() == 1 { "" } else { "s" }
        );
        if talk {
            if let Some(cut) = st.cut {
                let dir = self.agent.as_ref().map(|a| a.h.clone());
                if let Some(agent) = self.agent.as_mut() {
                    agent.items.truncate(cut);
                    agent.save_transcript(true);
                    agent.journal("rewind", json!({"users": st.pick}));
                    agent.save_meta();
                    if !code && !changes.is_empty() {
                        agent.notes.push(format!(
                            "[harness] the user rewound the conversation to before one of their messages; \
                             the files kept the changes made after it: {listing}."
                        ));
                    }
                }
                if let Some(dir) = &dir {
                    let mut records = Self::read_messages(dir);
                    records.truncate(st.keep.min(records.len()));
                    let _ = session::atomic_write_json(
                        &dir.join("messages.json"),
                        &Value::Array(records),
                    );
                }
                let len = st.text.chars().count();
                self.input.set_document(&st.text, len);
                self.history_idx = None;
                self.history_stash.clear();
                self.console.clear();
                self.replay_conversation(false);
                if !self.busy {
                    self.refresh_menu();
                }
            }
        } else if code && !changes.is_empty() {
            let first80: String = st.first.chars().take(80).collect();
            if let Some(agent) = self.agent.as_mut() {
                agent.notes.push(format!(
                    "[harness] the user put the files back as they were before their message \
                     “{first80}”: {listing}."
                ));
            }
        }
        let suffix = match st.what.as_str() {
            "Restore code and conversation" => format!("the conversation and {files}"),
            "Restore conversation" => "the conversation; the files stay as they are".to_string(),
            "Restore code" => format!("{files}; the conversation stays"),
            _ => String::new(),
        };
        self.notice(&format!(
            "Rewound to before “{}”: {}.",
            ui::fit(&st.first, 60),
            suffix
        ));
    }

    fn do_put_back(&mut self, before: &str, paths: &[String]) {
        let Some(mut snaps) = self.fresh_snaps() else { return };
        match snaps.restore_paths(before, paths) {
            Ok(done) => {
                if !done.is_empty() {
                    let list: Vec<String> = done.iter().map(|(_, p)| p.clone()).collect();
                    let listing = join_paths(&list, 20);
                    if let Some(agent) = self.agent.as_mut() {
                        agent.notes.push(format!(
                            "[harness] the user put back their own changes to these files: {listing}."
                        ));
                    }
                }
                let n = done.len();
                self.notice(&format!(
                    "Put back {n} file{}.",
                    if n == 1 { "" } else { "s" }
                ));
            }
            Err(e) => self.notice(&format!("The files could not be restored: {e}")),
        }
    }

    fn theme_command(&mut self, arg: &str) {
        if arg.is_empty() {
            const NAMES: [&str; 3] = ["auto", "dark", "light"];
            let current = if NAMES.contains(&self.theme_setting.as_str()) {
                self.theme_setting.clone()
            } else {
                "auto".to_string()
            };
            let initial = NAMES.iter().position(|n| *n == current).unwrap_or(0);
            let rows: Vec<(String, String)> = NAMES
                .iter()
                .map(|n| {
                    let mut parts: Vec<&str> = Vec::new();
                    if *n == current {
                        parts.push("current");
                    }
                    if *n == "auto" {
                        parts.push("follow terminal appearance; /theme auto refreshes the background");
                    }
                    (n.to_string(), parts.join(" · "))
                })
                .collect();
            self.picker = Some(Picker {
                state: SelectState::new("Theme", rows, initial, false, None),
                subtitle: String::new(),
                keys_hint: String::new(),
                kind: PickerKind::Theme,
            });
            return;
        }
        self.finish_theme(arg);
    }

    fn finish_theme(&mut self, arg: &str) {
        const NAMES: [&str; 3] = ["auto", "dark", "light"];
        if NAMES.contains(&arg) {
            self.theme_setting = arg.to_string();
            let _ = session::save_setting("theme", json!(arg));
        } else if !arg.is_empty() {
            self.notice(&format!("/theme takes one of: {}", NAMES.join(", ")));
        }
        let shown = if NAMES.contains(&self.theme_setting.as_str()) {
            self.theme_setting.clone()
        } else {
            "auto".to_string()
        };
        self.notice(&format!("Theme: {shown}"));
    }

    fn fork_command(&mut self) {
        let (dir, before) = match self.agent.as_ref() {
            Some(a) if !a.items.is_empty() => (a.h.clone(), session::session_id(&a.h)),
            _ => {
                self.notice("Nothing to fork yet: send a message first.");
                return;
            }
        };
        match session::fork(&dir) {
            Ok(newdir) => {
                let name = session::session_id(&newdir);
                self.switch_to_dir_msg(
                    &newdir,
                    Some(format!(
                        "Forked into {name}; the conversation goes on here. {before} is kept as it was: /resume or freehand --resume {before}."
                    )),
                );
            }
            Err(e) => self.notice(&format!("{e:#}")),
        }
    }

    fn diff_command(&mut self, arg: &str) {
        let (h, cwd) = match self.agent.as_ref() {
            Some(a) => (a.h.clone(), workdir_of(a)),
            None => return,
        };
        let mut snaps = crate::snapshots::Snapshots::new(&h, &cwd);
        if let Some(disabled) = &snaps.disabled {
            self.notice(&disabled.replace("undo is off", "there are no file checkpoints"));
            return;
        }
        let entries = snaps.entries();
        if entries.is_empty() {
            self.notice("Nothing to compare with yet: the files are recorded when you send a message.");
            return;
        }
        let every = arg == "all" || arg.starts_with("all ");
        let path = if every { arg[3..].trim() } else { arg.trim() };
        let base = if every {
            entries[0].clone()
        } else {
            entries[entries.len() - 1].clone()
        };
        match ui::file_changes(&mut snaps, &base.commit, path) {
            Err(e) => self.notice(&format!("Could not compare the files: {e}")),
            Ok((files, text)) => {
                let which = if every && entries.len() > 1 {
                    "your first message"
                } else {
                    "your last message"
                };
                let label = ui::label_text(&json!({ "label": base.label }));
                let mut since = format!("since {which}, “{}”", ui::fit(&label, 50));
                if !every && entries.len() > 1 {
                    since.push_str(" (/diff all: the whole session)");
                }
                if files.is_empty() {
                    let tail = if path.is_empty() {
                        ".".to_string()
                    } else {
                        format!(" in {path}.")
                    };
                    self.notice(&format!("No file changes {since}{tail}"));
                    return;
                }
                let width = self
                    .renderer
                    .lock()
                    .map(|r| r.width)
                    .unwrap_or(80)
                    .saturating_sub(4);
                let view = ui::diff_view(&files, &text, &since, width);
                let mut lines: Vec<String> = Vec::new();
                lines.push(view.head.iter().map(|(_, t)| t.clone()).collect());
                for row in &view.rows {
                    let mut line = format!("{} {} ", row.mark, row.name);
                    if !row.added.is_empty() {
                        line.push_str(&row.added);
                        line.push(' ');
                    }
                    line.push_str(&row.removed);
                    lines.push(line.trim_end().to_string());
                }
                let body: String = view
                    .body
                    .iter()
                    .flat_map(|l| l.iter().map(|(_, t)| t.clone()))
                    .collect();
                let body = body.trim_end_matches('\n');
                if !body.is_empty() {
                    lines.push(body.to_string());
                }
                self.print_lines("notice", &lines);
            }
        }
    }

    /// What the model said, a reply each, oldest first (upstream `replies`).
    fn replies(&self) -> Vec<String> {
        let Some(agent) = self.agent.as_ref() else { return Vec::new() };
        let mut out = Vec::new();
        for e in export::timeline(&agent.h) {
            let said = match e.get("kind").and_then(Value::as_str) {
                Some("assistant") => e.get("text"),
                Some("finish") => e.get("summary"),
                _ => None,
            };
            if let Some(s) = said.and_then(Value::as_str) {
                if !s.trim().is_empty() {
                    out.push(s.to_string());
                }
            }
        }
        out
    }

    fn copy_command(&mut self, arg: &str) {
        let replies = self.replies();
        let mut parts = arg.splitn(2, char::is_whitespace);
        let what = parts.next().unwrap_or("");
        let rest = parts.next().unwrap_or("").trim();
        let code = what == "code";
        let nth = if code { rest } else { what };
        if !nth.is_empty() && !nth.chars().all(|c| c.is_ascii_digit()) {
            self.notice("Use /copy, /copy N (the Nth reply from the end) or /copy code.");
            return;
        }
        let n: usize = if nth.is_empty() { 1 } else { nth.parse().unwrap_or(1) };
        if replies.is_empty() {
            self.notice("No reply to copy yet.");
            return;
        }
        if n < 1 || n > replies.len() {
            self.notice(&format!(
                "There {} {} repl{} to copy from.",
                if replies.len() == 1 { "is" } else { "are" },
                replies.len(),
                if replies.len() == 1 { "y" } else { "ies" }
            ));
            return;
        }
        let text = replies[replies.len() - n].clone();
        let which = if n == 1 {
            "last reply".to_string()
        } else {
            format!("reply {n} from the end")
        };
        if code {
            let blocks = ui::code_blocks(&text);
            if blocks.is_empty() {
                self.notice(&format!("No code block in the model's {which}."));
                return;
            }
            if blocks.len() > 1 {
                let rows: Vec<(String, String)> = blocks
                    .iter()
                    .map(|(lang, b)| {
                        let first = b.lines().next().unwrap_or("");
                        (
                            ui::fit(first.trim(), 70),
                            format!(
                                "{} · {} lines",
                                if lang.is_empty() { "text" } else { lang.as_str() },
                                b.matches('\n').count() + 1
                            ),
                        )
                    })
                    .collect();
                self.picker = Some(Picker {
                    state: SelectState::new(
                        "Copy which code block?",
                        rows,
                        0,
                        true,
                        None,
                    ),
                    subtitle: format!("From the model's {which}"),
                    keys_hint: String::new(),
                    kind: PickerKind::CopyCode { blocks, which },
                });
                return;
            }
            let text = blocks[0].1.clone();
            crate::tui::copy_to_clipboard(&text);
            self.notice(&format!(
                "Copied the model's code block from the {which} ({} characters).",
                fmt_commas(text.chars().count() as u64)
            ));
            return;
        }
        crate::tui::copy_to_clipboard(&text);
        self.notice(&format!(
            "Copied the model's {which} ({} characters).",
            fmt_commas(text.chars().count() as u64)
        ));
    }

    fn export_command(&mut self, arg: &str) {
        let Some(agent) = self.agent.as_ref() else { return };
        let dir = agent.h.clone();
        let cwd = workdir_of(agent);
        let arg = arg.trim();
        let target = if arg.is_empty() {
            cwd.join(format!("freehand-{}.html", session::session_id(&dir)))
        } else if let Some(rest) = arg.strip_prefix("~/") {
            let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
            home.join(rest)
        } else {
            PathBuf::from(arg)
        };
        let is_md = target
            .extension()
            .map(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("markdown"))
            .unwrap_or(false);
        let text = if is_md {
            session::export_markdown(&dir)
        } else {
            export::export_html(&dir)
        };
        match std::fs::write(&target, &text) {
            Ok(()) => self.notice(&format!("Saved {}", ui::short_path(&target))),
            Err(e) => self.notice(&format!("{e:#}")),
        }
    }

    fn usage_command(&mut self) {
        let (calls, input, cached_pct, output, cost_part, is_chatgpt) = match self.agent.as_ref() {
            Some(agent) => {
                let m = &agent.meta;
                let cached = if m.input_tokens > 0 {
                    format!(
                        " ({:.0}% cached)",
                        100.0 * m.cached_tokens as f64 / m.input_tokens as f64
                    )
                } else {
                    String::new()
                };
                let cost = ui::cost_text(agent, false);
                let cost_part = if cost.is_empty() {
                    String::new()
                } else {
                    format!(" · {cost}")
                };
                (
                    m.model_calls,
                    m.input_tokens,
                    cached,
                    m.output_tokens,
                    cost_part,
                    m.auth.as_deref() == Some("chatgpt"),
                )
            }
            None => return,
        };
        self.notice(&format!(
            "This session: {} model call{} · in {}{} · out {}{}",
            calls,
            if calls == 1 { "" } else { "s" },
            fmt_commas(input),
            cached_pct,
            fmt_commas(output),
            cost_part
        ));
        if is_chatgpt {
            self.notice(&format!("Your ChatGPT plan's usage: {}", auth::USAGE_URL));
        }
    }

    fn skills_command(&mut self) {
        let Some(agent) = self.agent.as_ref() else { return };
        let found = session::skills(&workdir_of(agent), trusted(agent));
        if found.is_empty() {
            self.notice("No skills: `freehand skills` says where they go.");
            return;
        }
        let lines: Vec<String> =
            found.iter().map(|s| format!("{}  {}", s.name, s.description)).collect();
        self.print_lines("notice", &lines);
    }

    fn switch_to_dir(&mut self, dir: &Path) {
        self.switch_to_dir_msg(dir, None);
    }

    fn switch_to_dir_msg(&mut self, dir: &Path, msg: Option<String>) {
        self.agent = Some(fresh_agent(dir));
        self.forget_inputs();
        self.refresh_labels();
        self.refresh_menu_sources();
        self.console.clear();
        self.replay_conversation(true);
        match msg {
            Some(m) => self.notice(&m),
            None => {
                let label = self.session_label.clone();
                self.notice(&format!("resumed {label}"));
            }
        }
    }

    fn resume_found(&self, everywhere: bool) -> Vec<Value> {
        let Some(agent) = self.agent.as_ref() else { return Vec::new() };
        let current = agent.h.clone();
        let all = if everywhere {
            session::all_sessions()
        } else {
            session::for_cwd(&workdir_of(agent), true)
        };
        all.into_iter()
            .filter(|s| {
                s.get("path").and_then(Value::as_str).map(PathBuf::from) != Some(current.clone())
            })
            .collect()
    }

    fn build_resume_picker(found: Vec<Value>, everywhere: bool) -> Picker {
        let rows = ui::session_rows(&found, everywhere);
        let subtitle = if found.is_empty() && !everywhere {
            "None in this folder: ctrl+a shows every folder's."
        } else {
            ""
        };
        Picker {
            state: SelectState::new(
                &format!(
                    "Resume a session{}",
                    if everywhere { " · every folder" } else { "" }
                ),
                rows,
                0,
                true,
                None,
            ),
            subtitle: subtitle.to_string(),
            keys_hint: format!(
                "{} · ctrl+r rename · ctrl+d delete",
                if everywhere { "ctrl+a this folder" } else { "ctrl+a every folder" }
            ),
            kind: PickerKind::Resume { found, everywhere },
        }
    }

    fn open_resume_picker(&mut self) {
        self.open_resume_picker_scoped(false);
    }

    fn open_resume_picker_scoped(&mut self, everywhere: bool) {
        self.resume_everywhere = everywhere;
        let found = self.resume_found(everywhere);
        if found.is_empty() && !everywhere && self.resume_found(true).is_empty() {
            self.notice("No earlier sessions.");
            return;
        }
        self.picker = Some(Self::build_resume_picker(found, everywhere));
    }

    fn open_model_picker_with(&mut self, models: Vec<String>) {
        let Some(agent) = self.agent.as_ref() else { return };
        let current = agent.cfg.model.clone();
        let rows: Vec<(String, String)> = models
            .iter()
            .map(|m| (m.clone(), if *m == current { "current".into() } else { String::new() }))
            .collect();
        let initial = models.iter().position(|m| *m == current).unwrap_or(0);
        self.picker = Some(Picker {
            state: SelectState::new(
                "Model",
                rows,
                initial,
                true,
                Some(("Use “{}”".into(), "a name the service did not list".into())),
            ),
            subtitle: "Used for this session and new ones · type a name the list does not have to use it"
                .into(),
            keys_hint: String::new(),
            kind: PickerKind::Model { models },
        });
    }

    fn open_model_picker(&mut self) {
        let Some(agent) = self.agent.as_ref() else { return };
        let cfgv = serde_json::to_value(&agent.cfg).unwrap_or(Value::Null);
        if let Some(saved) = connections::saved_models(&cfgv) {
            self.open_model_picker_with(saved);
            return;
        }
        let key = (agent.cfg.provider.clone(), agent.cfg.api_base.clone());
        if let Some(models) = self.model_cache.get(&key).cloned() {
            self.open_model_picker_with(models);
            return;
        }
        if self.models_pending {
            return;
        }
        self.models_pending = true;
        self.pending_model_key = Some(key);
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = ui::offered_models(&cfgv).map_err(|e| e.to_string());
            let _ = tx.send(TurnMsg::Models(result));
        });
    }

    /// `/model NAME`: a name the service does not list is asked about first
    /// (upstream's typo picker); a name it lists (or no list) goes straight in.
    fn model_arg(&mut self, arg: &str) {
        let Some(agent) = self.agent.as_ref() else { return };
        let current = agent.cfg.model.clone();
        if arg == current {
            self.finish_model_arg(String::new());
            return;
        }
        let cfgv = serde_json::to_value(&agent.cfg).unwrap_or(Value::Null);
        let known: Vec<String> = match connections::saved_models(&cfgv) {
            Some(saved) => saved,
            None => {
                let key = (agent.cfg.provider.clone(), agent.cfg.api_base.clone());
                self.model_cache.get(&key).cloned().unwrap_or_default()
            }
        };
        if !known.is_empty() && !known.iter().any(|m| m == arg) {
            let close = ui::close_matches(arg, &known, 3, 0.4);
            let mut rows: Vec<(String, String)> =
                close.iter().map(|m| (m.clone(), String::new())).collect();
            rows.push((format!("Use {arg} anyway"), "the service did not list it".into()));
            rows.push((format!("Keep {current}"), String::new()));
            self.picker = Some(Picker {
                state: SelectState::new(
                    &format!("{arg} is not a model this service lists"),
                    rows,
                    0,
                    true,
                    None,
                ),
                subtitle: if close.is_empty() {
                    String::new()
                } else {
                    "Did you mean one of these?".into()
                },
                keys_hint: String::new(),
                kind: PickerKind::ModelTypo { arg: arg.to_string(), close },
            });
            return;
        }
        self.finish_model_arg(arg.to_string());
    }

    /// The tail of upstream `/model`: gateway switch, then the model itself
    /// (with its `model_changes`), then the closing `Model: …` line. An empty
    /// *arg* (cancelled, kept, or already current) only prints that line.
    fn finish_model_arg(&mut self, arg: String) {
        if !arg.is_empty() {
            let gw = self.agent.as_ref().and_then(|a| a.cfg.get("gateway"));
            if let Some(gw) = gw {
                let route = session::gateway_route(&arg, &gw);
                let route_provider =
                    route.get("provider").and_then(Value::as_str).map(|s| s.to_string());
                let current_provider =
                    self.agent.as_ref().map(|a| a.provider.name().to_string());
                if let (Some(rp), Some(cp)) = (&route_provider, &current_provider) {
                    if rp != cp {
                        let had_items =
                            self.agent.as_ref().map(|a| !a.items.is_empty()).unwrap_or(false);
                        let switched = {
                            let agent = self.agent.as_mut().unwrap();
                            agent.switch_api(&arg, rp, &route)
                        };
                        match switched {
                            Err(e) => {
                                self.notice(&e);
                                let cur = self
                                    .agent
                                    .as_ref()
                                    .map(|a| a.cfg.model.clone())
                                    .unwrap_or_default();
                                self.notice(&format!("Model: {cur}"));
                                return;
                            }
                            Ok(()) => {
                                if let Some(agent) = self.agent.as_mut() {
                                    apply_cfg_value(agent, &route);
                                    let _ = save_config(agent);
                                }
                                if had_items {
                                    self.notice(&format!(
                                        "Switched to the {} API; the transcript was converted and earlier reasoning left out.",
                                        format_name(rp)
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            let (effort_before, effort_after, offered) = {
                let agent = self.agent.as_mut().unwrap();
                let before = agent.cfg.reasoning_effort.clone();
                agent.cfg.model = arg.clone();
                let _ = save_config(agent);
                let cfgv = serde_json::to_value(&agent.cfg).unwrap_or(Value::Null);
                let changes = session::model_changes(&cfgv, &arg);
                apply_cfg_value(agent, &changes);
                if let Some(w) = session::context_window(&arg, None) {
                    agent.cfg.context_window = Some(w);
                }
                let _ = save_config(agent);
                agent.save_transcript(true);
                let cfgv = serde_json::to_value(&agent.cfg).unwrap_or(Value::Null);
                let offered = session::model_efforts(&cfgv, Some(&arg));
                (before, agent.cfg.reasoning_effort.clone(), offered)
            };
            self.model = arg.clone();
            if effort_after != effort_before && !offered.is_empty() {
                self.notice(&format!(
                    "Reasoning effort: {} → {} ({arg} takes {})",
                    ui::effort_label(&effort_before, &offered),
                    ui::effort_label(&effort_after, &offered),
                    ui::efforts_text(&offered)
                ));
            }
        }
        let cur = self.agent.as_ref().map(|a| a.cfg.model.clone()).unwrap_or_default();
        self.notice(&format!("Model: {cur}"));
    }

    fn apply_picker_outcome(&mut self, kind: PickerKind, outcome: SelectOutcome) {
        match kind {
            PickerKind::Model { models } => match outcome {
                SelectOutcome::Typed(name) => {
                    if let Some(key) = self.pending_model_key.clone().or_else(|| {
                        self.agent
                            .as_ref()
                            .map(|a| (a.cfg.provider.clone(), a.cfg.api_base.clone()))
                    }) {
                        self.model_cache.entry(key).or_default().push(name.clone());
                    }
                    self.finish_model_arg(name);
                }
                SelectOutcome::Pick(Some(i)) => {
                    let name = models.get(i).cloned().unwrap_or_default();
                    self.finish_model_arg(name);
                }
                _ => self.finish_model_arg(String::new()),
            },
            PickerKind::ModelTypo { arg, close } => match outcome {
                SelectOutcome::Pick(Some(i)) if i < close.len() => {
                    let name = close[i].clone();
                    self.finish_model_arg(name);
                }
                SelectOutcome::Pick(Some(i)) if i == close.len() => {
                    self.finish_model_arg(arg);
                }
                SelectOutcome::Typed(name) => self.finish_model_arg(name),
                _ => self.finish_model_arg(String::new()),
            },
            PickerKind::Effort { offered } => match outcome {
                SelectOutcome::Pick(Some(i)) => {
                    let name = offered.get(i).cloned().unwrap_or_default();
                    self.finish_effort(name);
                }
                _ => self.finish_effort(String::new()),
            },
            PickerKind::Thinking => match outcome {
                SelectOutcome::Pick(Some(i)) => {
                    let name = THINKING_MODES.get(i).copied().unwrap_or("titles").to_string();
                    self.finish_thinking(name);
                }
                _ => {
                    let cur = self
                        .renderer
                        .lock()
                        .map(|r| r.thinking.clone())
                        .unwrap_or_else(|_| "titles".to_string());
                    self.finish_thinking(cur);
                }
            },
            PickerKind::CopyCode { blocks, which } => {
                if let SelectOutcome::Pick(Some(i)) = outcome {
                    if let Some((_, text)) = blocks.get(i) {
                        crate::tui::copy_to_clipboard(text);
                        self.notice(&format!(
                            "Copied the model's code block from the {which} ({} characters).",
                            fmt_commas(text.chars().count() as u64)
                        ));
                    }
                }
            }
            PickerKind::UndoConfirm => match outcome {
                SelectOutcome::Pick(Some(1)) => self.do_undo(false),
                SelectOutcome::Pick(_) => self.notice("Kept."),
                _ => {}
            },
            PickerKind::UndoOverwrite => {
                if outcome == SelectOutcome::Pick(Some(1)) {
                    self.do_undo(true);
                }
            }
            PickerKind::PutBack { before, paths } => match outcome {
                SelectOutcome::Pick(Some(1)) => self.do_put_back(&before, &paths),
                _ => self.undo_flow_fresh(),
            },
            PickerKind::Rewind { shown, records, offset } => {
                if let SelectOutcome::Pick(Some(pick)) = outcome {
                    self.rewind_choice(shown, records, offset, pick);
                }
            }
            PickerKind::RewindWhat { state } => {
                if let SelectOutcome::Pick(Some(i)) = outcome {
                    if let Some(what) = state.options.get(i).cloned() {
                        if what != "Never mind" {
                            let mut state = state;
                            state.what = what;
                            self.apply_rewind(&state, false);
                        }
                    }
                }
            }
            PickerKind::RewindOverwrite { state } => {
                if outcome == SelectOutcome::Pick(Some(1)) {
                    self.apply_rewind(&state, true);
                }
            }
            PickerKind::Theme => match outcome {
                SelectOutcome::Pick(Some(i)) => {
                    let name = ["auto", "dark", "light"].get(i).copied().unwrap_or("auto");
                    self.finish_theme(name);
                }
                _ => self.finish_theme(""),
            },
            PickerKind::History { sent, left } => match outcome {
                SelectOutcome::Pick(Some(i)) => {
                    let picked = sent.get(i).cloned();
                    self.finish_history_search(picked, &left);
                }
                _ => self.finish_history_search(None, &left),
            },
            PickerKind::ConfirmDelete { path, .. } => {
                let everywhere = self.resume_everywhere;
                if outcome == SelectOutcome::Pick(Some(1)) {
                    if let Err(e) = session::trash(&path) {
                        self.notice(&format!("Not deleted: {e:#}"));
                    }
                }
                self.open_resume_picker_scoped(everywhere);
            }
            PickerKind::Resume { found, .. } => {
                if let SelectOutcome::Pick(Some(i)) = outcome {
                    if let Some(entry) = found.get(i) {
                        if let Some(path) = entry.get("path").and_then(Value::as_str) {
                            let dir = PathBuf::from(path);
                            self.switch_to_dir(&dir);
                        }
                    }
                }
            }
        }
    }

    fn picker_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        // Ctrl-A toggles the resume picker's scope (upstream's `c-a` action).
        if ctrl && key.code == KeyCode::Char('a') {
            let everywhere = match &self.picker {
                Some(Picker { kind: PickerKind::Resume { everywhere, .. }, .. }) => {
                    Some(*everywhere)
                }
                _ => None,
            };
            if let Some(was) = everywhere {
                let now = !was;
                self.resume_everywhere = now;
                let found = self.resume_found(now);
                self.picker = Some(Self::build_resume_picker(found, now));
                return;
            }
        }
        // Ctrl-R renames the marked session, Ctrl-D asks to delete it
        // (upstream resume's `c-r`/`c-d` actions).
        if ctrl && matches!(key.code, KeyCode::Char('r') | KeyCode::Char('d')) {
            let ctx: Option<(bool, Option<Value>)> = match &self.picker {
                Some(Picker {
                    state,
                    kind: PickerKind::Resume { found, everywhere },
                    ..
                }) => {
                    let entry = match state.enter() {
                        SelectOutcome::Pick(Some(i)) => found.get(i).cloned(),
                        _ => None,
                    };
                    Some((*everywhere, entry))
                }
                _ => None,
            };
            if let Some((everywhere, entry)) = ctx {
                if let Some(entry) = entry {
                    let path = entry
                        .get("path")
                        .and_then(Value::as_str)
                        .map(PathBuf::from);
                    if let Some(path) = path {
                        self.resume_everywhere = everywhere;
                        if key.code == KeyCode::Char('r') {
                            let title = entry
                                .get("title")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            self.picker = None;
                            self.pending_rename = Some(path);
                            let n = title.chars().count();
                            self.input.set_document(&title, n);
                        } else {
                            let raw = entry
                                .get("title")
                                .and_then(Value::as_str)
                                .filter(|t| !t.is_empty())
                                .map(|t| t.to_string())
                                .unwrap_or_else(|| {
                                    path.file_name()
                                        .map(|n| n.to_string_lossy().into_owned())
                                        .unwrap_or_default()
                                });
                            let title = ui::fit(&raw, 50);
                            let trash = ui::short_path(&crate::config::home().join("trash"));
                            self.picker = Some(Picker {
                                state: SelectState::new(
                                    &format!("Delete “{title}”?"),
                                    vec![
                                        ("No, keep it".into(), String::new()),
                                        (
                                            "Yes, delete it".into(),
                                            format!("moved to {trash}, from where it can come back"),
                                        ),
                                    ],
                                    0,
                                    false,
                                    None,
                                ),
                                subtitle: String::new(),
                                keys_hint: String::new(),
                                kind: PickerKind::ConfirmDelete { path },
                            });
                        }
                    }
                }
                return;
            }
        }
        let sk = match key.code {
            KeyCode::Up => SelectKey::Up,
            KeyCode::Down => SelectKey::Down,
            KeyCode::PageUp => SelectKey::PageUp,
            KeyCode::PageDown => SelectKey::PageDown,
            KeyCode::Enter => SelectKey::Enter,
            KeyCode::Esc => SelectKey::Cancel,
            KeyCode::Backspace => SelectKey::Backspace,
            KeyCode::Char('p') if ctrl => SelectKey::Up,
            KeyCode::Char('n') if ctrl => SelectKey::Down,
            KeyCode::Char('c') | KeyCode::Char('d') if ctrl => SelectKey::Cancel,
            KeyCode::Char(c) if !ctrl && !alt => SelectKey::Char(c),
            _ => return,
        };
        let result = {
            let Some(picker) = self.picker.as_mut() else { return };
            select_key(&mut picker.state, sk)
        };
        match result {
            SelectKeyResult::Continue => {}
            SelectKeyResult::Cancel => {
                if let Some(picker) = self.picker.take() {
                    match picker.kind {
                        PickerKind::Model { .. } | PickerKind::ModelTypo { .. } => {
                            self.finish_model_arg(String::new())
                        }
                        PickerKind::Effort { .. } => self.finish_effort(String::new()),
                        PickerKind::Thinking => {
                            let cur = self
                                .renderer
                                .lock()
                                .map(|r| r.thinking.clone())
                                .unwrap_or_else(|_| "titles".to_string());
                            self.finish_thinking(cur);
                        }
                        PickerKind::CopyCode { .. } => {}
                        PickerKind::UndoConfirm => self.notice("Kept."),
                        PickerKind::UndoOverwrite => {}
                        PickerKind::PutBack { .. } => self.undo_flow_fresh(),
                        PickerKind::Theme => self.finish_theme(""),
                        PickerKind::History { left, .. } => {
                            self.finish_history_search(None, &left)
                        }
                        PickerKind::ConfirmDelete { .. } => {
                            self.open_resume_picker_scoped(self.resume_everywhere)
                        }
                        PickerKind::Resume { .. } => {}
                        PickerKind::Rewind { .. }
                        | PickerKind::RewindWhat { .. }
                        | PickerKind::RewindOverwrite { .. } => {}
                    }
                }
            }
            SelectKeyResult::Done(outcome) => {
                if let Some(picker) = self.picker.take() {
                    self.apply_picker_outcome(picker.kind, outcome);
                }
            }
        }
    }

    fn refresh_labels(&mut self) {
        if let Some(agent) = self.agent.as_ref() {
            self.model = agent.cfg.model.clone();
            self.session_label = session::session_id(&agent.h);
        }
    }

    /// The `/` menu's rows: the built-ins, then the project's own commands
    /// and skills by name (upstream `Interactive.menu_commands`).
    fn refresh_menu_sources(&mut self) {
        let Some(agent) = self.agent.as_ref() else { return };
        let cwd = workdir_of(agent);
        let mut commands: Vec<(String, String)> =
            ui::COMMANDS.iter().map(|(n, d)| (n.to_string(), d.to_string())).collect();
        for cmd in usercommands::available(&cwd, trusted(agent), COMMAND_NAMES) {
            let mut desc = cmd.description.clone();
            if cmd.kind == "skill" {
                desc.push_str(" (skill)");
            }
            commands.push((format!("/{}", cmd.name), desc));
        }
        self.commands = commands;
        *self.files.borrow_mut() = inputs::FileIndex::new(&cwd);
    }

    fn menu_visible(&self) -> bool {
        !self.busy && !self.menu.is_empty() && !self.menu_closed
    }

    fn recompute_menu(&mut self) {
        let before = self.input.text_before_cursor();
        let files = &self.files;
        let matcher = |q: &str, limit: usize| files.borrow_mut().matches(q, limit);
        self.menu = suggest_menu(&before, &self.commands, Some(&matcher));
    }

    /// Upstream `_text_changed`: a fresh menu at the first row, open; any
    /// text change also closes the `?` shortcuts help.
    fn refresh_menu(&mut self) {
        self.help = false;
        self.menu_closed = false;
        self.menu_at = 0;
        self.recompute_menu();
    }

    /// Take the highlighted row into the input (upstream `_accept_menu`):
    /// returns the inserted text; the menu closes unless a folder was taken.
    fn accept_selected(&mut self) -> Option<String> {
        let (insert, close) = accept_menu(&mut self.input, &self.menu, self.menu_at)?;
        self.recompute_menu();
        self.menu_at = 0;
        self.menu_closed = close;
        Some(insert)
    }

    fn take_input_and_submit(&mut self) {
        // The next prompt read ends any search (upstream `read()`).
        if self.find.mode.is_some() {
            self.find.end(Some(&mut self.console.log));
        }
        self.vi.clear_undo();
        let text = std::mem::take(&mut self.input.text);
        self.input.cursor = 0;
        self.history_idx = None;
        self.history_stash.clear();
        let trimmed = text.trim();
        if !trimmed.is_empty() && self.history.last().map(|h| h.as_str()) != Some(trimmed) {
            self.history.push(trimmed.to_string());
            self.store_history(trimmed);
        }
        self.submit_line(text);
    }

    fn history_up(&mut self) {
        if self.busy {
            // ↑ while the model works: the last queued message back (upstream `take_back`).
            if self.input.text.is_empty() {
                if let Some(text) = self.pending.pop() {
                    let len = text.chars().count();
                    self.input.set_document(&text, len);
                }
            }
            return;
        }
        if self.history.is_empty() {
            return;
        }
        let idx = match self.history_idx {
            None => {
                self.history_stash = self.input.text.clone();
                self.history.len() - 1
            }
            Some(i) => i.saturating_sub(1),
        };
        self.history_idx = Some(idx);
        let text = self.for_history(&self.history[idx].clone());
        let len = text.chars().count();
        self.input.set_document(&text, len);
    }

    fn history_down(&mut self) {
        if self.busy {
            return;
        }
        let Some(idx) = self.history_idx else { return };
        if idx + 1 >= self.history.len() {
            self.history_idx = None;
            let text = std::mem::take(&mut self.history_stash);
            let len = text.chars().count();
            self.input.set_document(&text, len);
        } else {
            self.history_idx = Some(idx + 1);
            let text = self.for_history(&self.history[idx + 1].clone());
            let len = text.chars().count();
            self.input.set_document(&text, len);
        }
    }

    /// Vi `auto_up`/`auto_down` landing on the history (prompt_toolkit:
    /// `j`/`k` at the edge line, arrows and Ctrl-N/P anywhere off the
    /// buffer's own lines): `count` entries back or forward, the cursor
    /// at the entry's start when `to_start` (`j`/`k`), else its end.
    fn history_up_n(&mut self, count: usize, to_start: bool) {
        let before = self.input.text.clone();
        for _ in 0..count.max(1) {
            self.history_up();
        }
        if to_start && (self.history_idx.is_some() || self.input.text != before) {
            self.input.cursor = 0;
        }
    }

    fn history_down_n(&mut self, count: usize, to_start: bool) {
        let before = self.input.text.clone();
        for _ in 0..count.max(1) {
            self.history_down();
        }
        if to_start && (self.history_idx.is_some() || self.input.text != before) {
            self.input.cursor = 0;
        }
    }

    /// Vi `nG`: go to history item `idx` (0-based from the oldest), cursor
    /// at its end (prompt_toolkit `go_to_history`).
    fn history_to(&mut self, idx: usize) {
        if self.busy || self.history.is_empty() {
            return;
        }
        if self.history_idx.is_none() {
            self.history_stash = self.input.text.clone();
        }
        let idx = idx.min(self.history.len() - 1);
        self.history_idx = Some(idx);
        let text = self.for_history(&self.history[idx].clone());
        let len = text.chars().count();
        self.input.set_document(&text, len);
    }

    fn project_history(&self) -> Option<inputs::ProjectHistory> {
        let agent = self.agent.as_ref()?;
        Some(inputs::ProjectHistory::new(
            &crate::config::home().join("history"),
            &workdir_of(agent),
        ))
    }

    fn store_history(&self, text: &str) {
        if let Some(ph) = self.project_history() {
            let _ = ph.store_string(text);
        }
    }

    /// Ctrl-R: what was sent, newest first, filtered by typing; the pick goes
    /// in the input, else what was there (upstream `search_history`).
    fn open_history_search(&mut self) {
        let mut sent: Vec<String> = Vec::new();
        for text in self.history.iter().rev() {
            if !sent.contains(text) {
                sent.push(text.clone());
            }
        }
        if sent.is_empty() {
            self.flash("Nothing sent yet", 1.5);
            return;
        }
        let left = self.input.text.clone();
        let rows: Vec<(String, String)> = sent
            .iter()
            .map(|t| {
                let first: String = t.lines().next().unwrap_or("").chars().take(200).collect();
                let detail = if t.contains('\n') {
                    format!("+{} lines", t.lines().count() - 1)
                } else {
                    String::new()
                };
                (first, detail)
            })
            .collect();
        self.picker = Some(Picker {
            state: SelectState::new("Search what you sent", rows, 0, true, None),
            subtitle: "Type to filter · Enter puts it in the input".to_string(),
            keys_hint: String::new(),
            kind: PickerKind::History { sent, left },
        });
    }

    /// The pick (or the input as it was, on cancel) goes back in the input;
    /// a replaced draft is appended to the history (↑ brings it back).
    fn finish_history_search(&mut self, picked: Option<String>, left: &str) {
        let text = match &picked {
            Some(text) => {
                if !left.trim().is_empty() && left != text {
                    self.history.push(left.to_string());
                    self.store_history(left);
                }
                self.for_history(text)
            }
            None => left.to_string(),
        };
        self.history_idx = None;
        self.history_stash.clear();
        let len = text.chars().count();
        self.input.set_document(&text, len);
        if !self.busy {
            self.refresh_menu();
        }
    }

    /// Hand the terminal to a child program (the editor) and take it back,
    /// drawn whole afterwards (upstream `run_in_terminal` + the alt-screen
    /// rewrite in `edit_in_editor`'s finally).
    fn suspend_terminal(&self) {
        let _ = disable_raw_mode();
        let mut out = std::io::stdout();
        let _ = execute!(
            out,
            crossterm::event::DisableMouseCapture,
            crossterm::event::DisableBracketedPaste,
            LeaveAlternateScreen,
            crossterm::cursor::Show
        );
        let _ = out.flush();
    }

    fn resume_terminal(&self) {
        let mut out = std::io::stdout();
        let _ = execute!(
            out,
            EnterAlternateScreen,
            crossterm::event::EnableBracketedPaste
        );
        if self.mouse_capture {
            let _ = execute!(out, EnableMouseCapture);
        }
        let _ = out.flush();
        let _ = enable_raw_mode();
    }

    /// Ctrl-G / Ctrl-X Ctrl-E: the message in $VISUAL or $EDITOR, the cursor
    /// at its end where the editor takes a line; what is saved comes back
    /// into the input to read over and send (upstream `edit_in_editor`).
    fn edit_in_editor(&mut self) {
        let text = self.input.text.clone();
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let mut path = std::env::temp_dir();
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        path.push(format!(
            "freehand-{}-{n}.md",
            std::process::id()
        ));
        if std::fs::write(&path, &text).is_err() {
            return;
        }
        let argv = crate::tui::editor_command(&path.to_string_lossy(), &text);
        self.suspend_terminal();
        let status = std::process::Command::new(&argv[0]).args(&argv[1..]).status();
        self.resume_terminal();
        self.full_redraw = true;
        match status {
            Err(_) => {
                let shown = shlex_quote(&argv[0]);
                self.flash(
                    &format!("Could not start the editor {shown}: set $VISUAL or $EDITOR"),
                    4.0,
                );
            }
            Ok(s) if s.success() => {
                if let Ok(new) = std::fs::read_to_string(&path) {
                    let new = new.strip_suffix('\n').unwrap_or(&new).to_string();
                    self.history_idx = None;
                    self.history_stash.clear();
                    let len = new.chars().count();
                    self.input.set_document(&new, len);
                    if !self.busy {
                        self.refresh_menu();
                    }
                }
            }
            Ok(_) => {}
        }
        let _ = std::fs::remove_file(&path);
    }

    fn shell_line(&mut self, text: &str) {
        let share = !text.starts_with("!!");
        let command = if share {
            text[1..].trim()
        } else {
            text[2..].trim()
        };
        if command.is_empty() {
            return;
        }
        let (cwd, limit) = match self.agent.as_ref() {
            Some(agent) => (
                workdir_of(agent),
                agent
                    .cfg
                    .extra
                    .get("tool_output_max_chars")
                    .and_then(Value::as_u64)
                    .unwrap_or(40_000) as usize,
            ),
            None => return,
        };
        let chunks: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
        let started: Arc<Mutex<Option<inputs::ShellHandle>>> = Arc::new(Mutex::new(None));
        let tail_chunks = chunks.clone();
        let tail = move || {
            let guard = tail_chunks.lock().unwrap();
            inputs::shown_so_far(&guard, 4000)
        };
        let started_cb = {
            let started = started.clone();
            move |handle: &inputs::ShellHandle| {
                if let Ok(mut slot) = started.lock() {
                    *slot = Some(handle.clone());
                }
            }
        };
        let cmd_owned = command.to_string();
        let cwd_owned = cwd.clone();
        let chunks2 = chunks.clone();
        let (done, got) = crate::tui::run_wait(
            &format!("Running {}", command.lines().next().unwrap_or("").chars().take(48).collect::<String>()),
            Some(&tail),
            move || inputs::run_shell(&cmd_owned, &cwd_owned, limit, Some(&started_cb), Some(&chunks2))
                .map_err(|e| e.to_string()),
        );
        if !done {
            if let Ok(mut slot) = started.lock() {
                if let Some(handle) = slot.take() {
                    inputs::stop_shell(&handle);
                }
            }
            self.notice(&format!("stopped: {}", command.lines().next().unwrap_or("").chars().take(60).collect::<String>()));
            return;
        }
        match got {
            Some(Ok((rc, output))) => {
                let mut lines = Vec::new();
                if let Ok(mut r) = self.renderer.lock() {
                    r.shell(command, i64::from(rc), &output);
                    lines = r.take_lines();
                }
                self.print_lines("shell", &lines);
                if share {
                    let shared = format!(
                        "I ran this command myself:\n$ {command}\n{}\n[exit {rc}]",
                        output.trim_end()
                    );
                    if let Some(mut agent) = self.agent.take() {
                        agent.add_user_context(&shared);
                        self.agent = Some(agent);
                    }
                    let mut lines = Vec::new();
                    if let Ok(mut r) = self.renderer.lock() {
                        r.info("The model will see this output with your next message (!! runs without sharing).", "info");
                        lines = r.take_lines();
                    }
                    self.print_lines("info", &lines);
                }
            }
            Some(Err(e)) => self.notice(&e),
            None => {}
        }
    }

    fn replay_conversation(&mut self, resumed: bool) {
        self.replay(resumed, false);
    }

    fn replay(&mut self, resumed: bool, every: bool) {
        let Some(agent) = self.agent.as_ref() else { return };
        let dir = agent.h.clone();
        let mut entries: Vec<serde_json::Map<String, Value>> = export::timeline(&dir)
            .into_iter()
            .filter_map(|v| v.as_object().cloned())
            .filter(|e| !matches!(e.get("kind").and_then(Value::as_str), Some("step" | "shared" | "refusal")))
            .collect();
        self.replay_every = every;
        self.hidden_steps = if every {
            0
        } else {
            entries.len().saturating_sub(ui::REPLAY_STEPS)
        };
        if self.hidden_steps > 0 {
            self.notice(&format!(
                "… {} earlier steps · ctrl+o shows them (/export the whole session)",
                self.hidden_steps
            ));
            entries.drain(..entries.len() - ui::REPLAY_STEPS);
            while !entries.is_empty()
                && entries[0].get("kind").and_then(Value::as_str) != Some("user")
            {
                entries.remove(0);
                self.hidden_steps += 1;
            }
        }
        {
            let mut chunks: Vec<(String, Vec<String>)> = Vec::new();
            if let Ok(mut r) = self.renderer.lock() {
                for e in &entries {
                    r.replay(e);
                    let lines = r.take_lines();
                    if !lines.is_empty() {
                        let tag = if e.get("kind").and_then(Value::as_str) == Some("user") {
                            "user"
                        } else {
                            "replay"
                        };
                        chunks.push((tag.to_string(), lines));
                    }
                }
                r.end_group();
                let lines = r.take_lines();
                if !lines.is_empty() {
                    chunks.push(("replay".to_string(), lines));
                }
            }
            for (tag, lines) in &chunks {
                self.print_lines(tag, lines);
            }
        }
        if resumed {
            if let Some(agent) = self.agent.as_ref() {
                let (head, tail) = ui::footer_parts(agent);
                let share = ui::context_share(agent);
                let mut msg = format!("Resumed · {} model calls so far · {head}", agent.meta.turn);
                if let Some(share) = share.filter(|s| *s > 0.0) {
                    msg.push_str(&format!(" · {:.0}% context", share * 100.0));
                }
                if !tail.is_empty() {
                    msg.push_str(&format!(" · {tail}"));
                }
                self.notice(&msg);
            }
        }
    }

    /// After a rewind (and for ctrl+o), the full screen shows the conversation as it now is
    /// (*every*: all of its steps).
    fn redraw_conversation(&mut self, every: bool) {
        self.console.clear();
        if let Ok(mut r) = self.renderer.lock() {
            r.printed = false;
            r.in_turn = false;
            r.in_reply = false;
            r.group = None;
            r.last_kind = None;
        }
        self.print_banner();
        if let Ok(mut r) = self.renderer.lock() {
            r.printed = true;
            r.last_kind = Some("banner".to_string());
        }
        let has_items = self.agent.as_ref().map(|a| !a.items.is_empty()).unwrap_or(false);
        if has_items {
            self.replay(false, every);
        }
    }

    /// A transient line in the footer (upstream InputArea.flash, 4s by default).
    fn flash(&mut self, text: &str, secs: f64) {
        self.flash = Some((
            text.to_string(),
            std::time::Instant::now() + std::time::Duration::from_secs_f64(secs),
        ));
    }

    fn image_limit(&self) -> usize {
        match self.agent.as_ref() {
            Some(a) if a.cfg.image_max_bytes > 0 => a.cfg.image_max_bytes,
            _ => 4_000_000,
        }
    }

    /// Store *data* as the next `[Image #n]` (upstream `add_image`): flashed and
    /// refused when it is not a png/jpeg/gif/webp or is over the size limit.
    fn add_image(&mut self, data: Vec<u8>, label: &str) -> String {
        let limit = self.image_limit();
        if inputs::image_mime(&data).is_empty() {
            self.flash(&format!("{label} is not a png, jpeg, gif or webp image"), 4.0);
            return String::new();
        }
        if data.len() > limit {
            self.flash(
                &format!(
                    "{label} is {}, above the {} limit",
                    ui::size_text(data.len() as i64),
                    ui::size_text(limit as i64)
                ),
                4.0,
            );
            return String::new();
        }
        self.images.push((label.to_string(), data));
        format!("[Image #{}]", self.images.len())
    }

    /// Ctrl-V (upstream `paste_image`): the clipboard image's token goes in at
    /// the cursor, or a flash when there is none.
    fn paste_image(&mut self) {
        let Some(data) = inputs::clipboard_image() else {
            self.flash("No image on the clipboard (Cmd+V pastes text)", 4.0);
            return;
        };
        let token = self.add_image(data, "clipboard");
        if !token.is_empty() {
            let insert = format!("{token} ");
            self.input.insert_text(&insert, true);
        }
    }

    /// A bracketed paste that is one image file's path (upstream `on_paste`):
    /// the file attaches and its token is pasted instead; None pastes raw.
    fn paste_image_path(&mut self, data: &str) -> Option<String> {
        let agent = self.agent.as_ref()?;
        let cwd = workdir_of(agent);
        let path = inputs::image_path(data, &cwd)?;
        let bytes = std::fs::read(&path).ok()?;
        let label = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let token = self.add_image(bytes, &label);
        if token.is_empty() {
            return None;
        }
        let n = self.images.len();
        self.image_paths.insert(n, path.to_string_lossy().into_owned());
        Some(format!("{token} "))
    }

    /// `[Image #n]` of a held image, or a named image file in *text* (upstream
    /// `compose`): images cannot ride a queued message.
    fn text_has_images(&self, text: &str) -> bool {
        if image_tokens(text)
            .iter()
            .any(|n| *n >= 1 && *n <= self.images.len())
        {
            return true;
        }
        match self.agent.as_ref() {
            Some(agent) => {
                let (found, _) = inputs::find_images(text, &workdir_of(agent), self.image_limit());
                !found.is_empty()
            }
            None => false,
        }
    }

    /// What the model receives besides *text* (upstream `compose`): the
    /// `[Image #n]` parts and any named image files, their display labels,
    /// and a problem note per named image that could not attach.
    fn compose(&self, agent: &Agent, text: &str) -> (Vec<Value>, Vec<String>, Vec<String>) {
        let limit = if agent.cfg.image_max_bytes == 0 {
            4_000_000
        } else {
            agent.cfg.image_max_bytes
        };
        let mut parts: Vec<Value> = Vec::new();
        let mut labels: Vec<String> = Vec::new();
        for n in image_tokens(text) {
            if let Some((label, data)) = n.checked_sub(1).and_then(|i| self.images.get(i)) {
                if let Some(part) = inputs::image_part(data) {
                    parts.push(part);
                }
                labels.push(format!(
                    "[Image #{n}] {label} · {}",
                    ui::size_text(data.len() as i64)
                ));
            }
        }
        let (found, problems) = inputs::find_images(text, &workdir_of(agent), limit);
        for (path, part) in &found {
            parts.push(part.clone());
            let size = std::fs::metadata(path).map(|m| m.len() as i64).unwrap_or(0);
            labels.push(format!(
                "{} · {}",
                ui::short_path(path),
                ui::size_text(size)
            ));
        }
        (parts, labels, problems)
    }

    /// What ↑ brings back of a sent message (upstream `for_history`): an image
    /// file by its path (it attaches again); a clipboard image, which nothing
    /// can bring back, is left out.
    fn for_history(&self, text: &str) -> String {
        let mut out = text.to_string();
        for (n, path) in &self.image_paths {
            out = out.replace(&format!("[Image #{n}]"), &shlex_quote(path));
        }
        strip_image_tokens(&out)
    }

    /// A new session on the screen (/new, /fork, /resume): held images go
    /// (upstream `forget_inputs`).
    fn forget_inputs(&mut self) {
        self.images.clear();
        self.image_paths.clear();
    }

    /// ctrl+o: every run of commands opens up to each command and its whole output (again to
    /// fold them back); with hidden resumed steps, they are drawn too.
    fn toggle_expanded(&mut self) {
        let expanded = match self.renderer.lock() {
            Ok(mut r) => {
                r.expanded = !r.expanded;
                r.expanded
            }
            Err(_) => false,
        };
        if expanded && self.hidden_steps > 0 && !self.busy {
            self.redraw_conversation(true);
            self.flash("Showing every step and command · ctrl+o to fold the commands", 4.0);
            return;
        }
        if !self.busy
            && self
                .agent
                .as_ref()
                .map(|a| !a.items.is_empty())
                .unwrap_or(false)
        {
            self.redraw_conversation(self.replay_every);
        }
        self.flash(
            if expanded {
                "Showing every command and its output · ctrl+o to fold"
            } else {
                "Commands folded · ctrl+o to show them"
            },
            4.0,
        );
    }

    fn print_banner(&mut self) {
        let Some(agent) = self.agent.as_ref() else { return };
        let cfg = &agent.cfg;
        let plan_raw = ui::plan_text(agent);
        let plan_head = plan_raw.split(" · Manage").next().unwrap_or("");
        let plan = plan_head.strip_prefix("Using ").unwrap_or(plan_head).to_string();
        let provider = if cfg.provider.is_empty() {
            "openai-responses".to_string()
        } else {
            cfg.provider.clone()
        };
        let mut parts = vec![cfg.model.clone()];
        if !cfg.reasoning_effort.is_empty() {
            parts.push(cfg.reasoning_effort.clone());
        }
        if provider != "openai-responses" {
            parts.push(provider);
        }
        if !plan.is_empty() {
            parts.push(plan);
        }
        let about = parts.join(" · ");
        let cwd = workdir_of(agent);
        let where_text = ui::short_path(&cwd);
        let palette = json!({});
        let drawn = false;
        let lines = brand::banner(
            &palette,
            crate::VERSION,
            &[
                ratatui::text::Line::from(about),
                ratatui::text::Line::from(where_text),
            ],
            drawn,
        );
        let text: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect();
        self.print_lines("banner", &text);
    }

    fn goodbye(&self) -> String {
        let Some(agent) = self.agent.as_ref() else {
            return "Session saved".to_string();
        };
        let m = &agent.meta;
        let mut parts = vec!["Session saved".to_string()];
        if m.input_tokens > 0 {
            parts.push(format!(
                "{} in · {} out",
                ui::kfmt(m.input_tokens as f64),
                ui::kfmt(m.output_tokens as f64)
            ));
        }
        let cost = ui::cost_text(agent, false);
        if !cost.is_empty() {
            parts.push(cost);
        }
        parts.push(format!(
            "freehand -c resumes it here (or --resume {})",
            session::session_id(&agent.h)
        ));
        parts.join(" · ")
    }

    fn footer_text(&self, width: usize) -> String {
        if self.help {
            return String::new();
        }
        if self.find.mode.is_some() {
            let (which, count) = self.find.found;
            let got = if self.find.query.is_empty() {
                "type to search".to_string()
            } else if count == 0 {
                "no match".to_string()
            } else {
                format!("{which} of {count}")
            };
            return self.footer_line(width, &format!("{got} · enter/n older · N newer · esc close"), true);
        }
        if self.models_pending {
            return "Listing the models…".to_string();
        }
        if let Some((text, until)) = &self.flash {
            if std::time::Instant::now() < *until {
                return self.footer_line(width, text, true);
            }
        }
        if self.pending_rename.is_some() {
            return "Rename the session".to_string();
        }
        if self.picker.is_some() {
            return self.picker.as_ref().map(|p| p.state.title.clone()).unwrap_or_default();
        }
        if self.vim && self.vi.mode != ViMode::Insert {
            return self.footer_line(width, "-- NORMAL -- · i or a to type", false);
        }
        if self.busy {
            if let Ok(r) = self.renderer.lock() {
                return format!("● {}", r.doing(util::now()));
            }
        }
        // Idle hints (upstream `_hints`): a shell line being typed, else the shortcuts pointer.
        // Deviation: while busy the footer shows `doing()` instead (upstream shows the model and
        // "enter queues a message" here, with `doing()` up in the activity window).
        let hint = if self.input.text.starts_with('!') {
            "! shell · the model sees the output · !! keeps it private"
        } else {
            "? for shortcuts"
        };
        self.footer_line(width, hint, false)
    }

    /// The idle footer (upstream `InputArea._footer`): model and hint on the left, the context
    /// bar and cost on the right, things given up in upstream's order as the row narrows.
    fn footer_line(&self, width: usize, hint: &str, protected: bool) -> String {
        let (head, tail) = self
            .agent
            .as_ref()
            .map(ui::footer_parts)
            .unwrap_or_else(|| (format!("{} · high", self.model), String::new()));
        let level = self.agent.as_ref().and_then(ui::context_share);
        build_footer_line(width, &head, level, &self.bar_kind, &tail, hint, protected)
    }
}

/// One idle footer row (upstream `InputArea._footer`, plain text): `  {model}` and the hint on
/// the left; `context ` + bar + percentage, then cost, on the right. A row too short for all of
/// it first shortens the bar (to BAR_MIN cells), then gives up the bar (a percentage stays), the
/// cost, the hint, the rest of the right side. A protected hint (flash or search count) is never
/// given up. The bar's cells carry styles upstream; here only their characters render.
fn build_footer_line(
    width: usize,
    model: &str,
    level: Option<f64>,
    kind: &str,
    tail: &str,
    hint: &str,
    protected: bool,
) -> String {
    const BAR_MIN: i64 = 8;
    let pieces: Vec<&str> = tail.split(" · ").filter(|t| !t.is_empty()).collect();
    let cost: Vec<&&str> = pieces.iter().filter(|t| t.contains('$')).collect();
    let boxed: Vec<&&str> = pieces.iter().filter(|t| !t.contains('$')).collect();
    let nominal = if level.is_some() { ui::bar_width(width, kind) } else { 0 };
    let build = |n: usize, with_cost: bool, with_hint: bool, with_box: bool| -> (String, String) {
        let label = if n > 0 {
            "context ".to_string()
        } else if let Some(level) = level {
            format!("{}% context", (level * 100.0).round() as i64)
        } else {
            String::new()
        };
        let mut right = label;
        if n > 0 {
            let cells = ui::footer(level.unwrap_or(0.0), n, &json!({}), kind);
            right.push_str(&cells.iter().map(|c| c.ch.as_str()).collect::<String>());
        }
        let mut extra: Vec<&&str> = Vec::new();
        if with_cost {
            extra.extend(cost.iter());
        }
        if with_box {
            extra.extend(boxed.iter());
        }
        for piece in extra {
            if !right.is_empty() {
                right.push_str("   ");
            }
            right.push_str(piece);
        }
        right.push_str("  ");
        let mut left = format!("  {model}");
        if with_hint && !hint.is_empty() {
            left.push_str("   ");
            left.push_str(hint);
        }
        (left, right)
    };
    let combos: [(bool, bool, bool, bool); 5] = [
        (true, true, true, true),
        (false, true, true, true),
        (false, false, true, true),
        (false, false, protected, true),
        (false, false, protected, false),
    ];
    for (bar, with_cost, with_hint, with_box) in combos {
        let mut n = if bar { nominal } else { 0 };
        let (mut left, mut right) = build(n, with_cost, with_hint, with_box);
        let mut over = ui::cwidth(&left) as i64 + ui::cwidth(&right) as i64 + 2 - width as i64;
        if over > 0 && n as i64 - over >= BAR_MIN {
            n = (n as i64 - over) as usize;
            (left, right) = build(n, with_cost, with_hint, with_box);
            over = 0;
        }
        if over <= 0 {
            let used = ui::cwidth(&left) + ui::cwidth(&right);
            return format!("{left}{}{right}", " ".repeat(width.saturating_sub(used)));
        }
    }
    // Narrower still: what was just said, or the model.
    if protected {
        format!("  {hint}")
    } else {
        format!("  {}", ui::fit(model, width.saturating_sub(4).max(1)))
    }
}

fn input_cursor_pos(text: &str, cursor_chars: usize, width: u16, prefix: &str) -> (u16, u16) {
    let before: String = text.chars().take(cursor_chars).collect();
    let full = format!("{prefix}{before}");
    let (mut row, mut col) = (0u16, 0u16);
    for part in full.split('\n') {
        let w = ui::cwidth(part) as u16;
        let width = width.max(1);
        row += w / width;
        col = w % width;
    }
    (row, col)
}

/// The menu rows (upstream `InputArea._menu`): the highlighted row marked,
/// MENU_ROWS at a time, descriptions when they fit.
fn menu_lines(
    menu: &[(String, String, String)],
    at: usize,
    width: usize,
) -> Vec<ratatui::text::Line<'static>> {
    use ratatui::style::Modifier;
    use ratatui::text::Span;
    let len = menu.len();
    let max_start = len.saturating_sub(MENU_ROWS) as i64;
    let start = ((at as i64) - (MENU_ROWS / 2) as i64).clamp(0, max_start) as usize;
    let label_w = (menu.iter().map(|r| ui::cwidth(&r.1)).max().unwrap_or(0) + 3)
        .min(40)
        .min(width.saturating_sub(4).max(10));
    let mut out: Vec<ratatui::text::Line> = Vec::new();
    for (i, (_, label, desc)) in menu.iter().enumerate().skip(start).take(MENU_ROWS) {
        let sel = i == at;
        let style = if sel {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default()
        };
        let mut text = if sel { " ❯ ".to_string() } else { "   ".to_string() };
        text.push_str(&ui::pad(&ui::fit(label, label_w.saturating_sub(1)), label_w));
        if !desc.is_empty() && width.saturating_sub(label_w + 4) >= 12 {
            text.push_str(&ui::fit(desc, width - label_w - 4));
        }
        out.push(ratatui::text::Line::from(Span::styled(text, style)));
    }
    if len > MENU_ROWS {
        out.push(ratatui::text::Line::from(format!(
            "   {} of {} · ↑↓ for more",
            at + 1,
            len
        )));
    }
    out
}

/// The `?` shortcuts help lines (upstream `InputArea._help`): as many
/// columns as fit (at most 3), filled down the columns so related keys
/// stay together, paged when they do not fit the screen. Returns the
/// lines for `page` clamped to the last page, and that page.
fn help_text_lines(
    width: usize,
    total_rows: usize,
    busy: bool,
    page: usize,
) -> (Vec<String>, usize) {
    use crate::tui::SHORTCUTS;
    let key_w = SHORTCUTS.iter().map(|(k, _)| ui::cwidth(k)).max().unwrap_or(0) + 1;
    let what_w = SHORTCUTS.iter().map(|(_, w)| ui::cwidth(w)).max().unwrap_or(0) + 1;
    let cols = (width.saturating_sub(1) / (2 + key_w + what_w)).clamp(1, 3);
    let rows = SHORTCUTS.len().div_ceil(cols);
    let mut lines: Vec<String> = Vec::new();
    for r in 0..rows {
        let mut line = String::new();
        for c in 0..cols {
            let i = c * rows + r;
            if i < SHORTCUTS.len() {
                let (key, what) = SHORTCUTS[i];
                line.push_str("  ");
                line.push_str(&ui::pad(key, key_w));
                line.push_str(&ui::pad(what, what_w));
            }
        }
        lines.push(line.trim_end().to_string());
    }
    let available = total_rows.saturating_sub(5 + if busy { 2 } else { 0 }).max(2);
    let paged = lines.len() > available;
    let count = if paged { available - 1 } else { available };
    let pages = (lines.len().div_ceil(count)).max(1);
    let page = page.min(pages - 1);
    let mut shown: Vec<String> = lines[page * count..((page + 1) * count).min(lines.len())].to_vec();
    if paged {
        shown.push(format!(" {}/{pages} · ↑↓ more · esc close", page + 1));
    }
    (shown, page)
}

/// One log line's fragments as a ratatui line: a selection (`reverse`) is
/// reversed, a search match reversed, the current one bold too (upstream's
/// `class:search.current`). Tabs expand to 4 stops, the column carried
/// across fragments of the line.
fn log_line(frags: &Fragments) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut col = 0usize;
    for (style, text) in frags {
        let mut st = Style::default();
        if style.contains("search.current") {
            st = st.add_modifier(Modifier::REVERSED | Modifier::BOLD);
        } else if style.contains("reverse") || style.contains("class:search") {
            st = st.add_modifier(Modifier::REVERSED);
        }
        let mut out = String::new();
        for ch in text.chars() {
            if ch == '\t' {
                let pad = 4 - (col % 4);
                out.push_str(&" ".repeat(pad));
                col += pad;
            } else {
                out.push(ch);
                col += 1;
            }
        }
        if !out.is_empty() {
            spans.push(Span::styled(out, st));
        }
    }
    Line::from(spans)
}

/// The running command under the activity line, with the tail of what it has
/// written so far (upstream `Interactive.activity`, ui.py:1405): the command's
/// first line with its own clock, then the last `TAIL_LINES` of its output
/// file — unless expanded, when the full output is already in the log.
fn busy_activity_lines(r: &mut Renderer, width: usize, now: f64) -> Vec<String> {
    let mut out = Vec::new();
    let Some((name, args)) = &r.tool else { return out };
    if name != "bash" {
        return out;
    }
    let command = args.get("command").and_then(Value::as_str).unwrap_or("").to_string();
    let started = r.phase_t0;
    let expanded = r.expanded;
    let clock = format!(" · {}", ui::duration(now - started));
    let first = command.trim().lines().next().unwrap_or("");
    let fit_w = width.saturating_sub(8 + ui::cwidth(&clock)).max(12);
    out.push(format!("{}  $ {}{}", ui::PIPE, ui::fit(first, fit_w), clock));
    if !expanded {
        for line in r.live_tail(ui::TAIL_LINES, now) {
            out.push(format!(
                "{}    {}",
                ui::PIPE,
                ui::fit(&ui::plain_line(&line), width.saturating_sub(8).max(12))
            ));
        }
    }
    out
}

fn render_console(frame: &mut ratatui::Frame, ui: &mut Ui, log_area: ratatui::layout::Rect) {
    if log_area.height == 0 {
        return;
    }
    // view() marks the selection and any search hits, and records the pane's
    // top/height so a mouse press maps back to log lines.
    let view = ui.console.log.view(log_area.height as usize);
    let shown: Vec<Line<'static>> = view.iter().map(log_line).collect();
    let log_widget = Paragraph::new(Text::from(shown)).wrap(Wrap { trim: false });
    frame.render_widget(log_widget, log_area);
}

fn draw(frame: &mut ratatui::Frame, ui: &mut Ui) {
    let area = frame.size();
    let width = area.width.max(10) as usize;
    if let Some(picker) = &ui.picker {
        let every = picker.state.every();
        let shown = picker.state.shown();
        let frags = picker_body(
            &picker.state.title,
            &every,
            &shown,
            picker.state.at,
            width,
            &picker.subtitle,
            &picker.state.hint(&picker.keys_hint),
            Some(area.height as usize),
        );
        let lines = fragments_to_lines(&frags);
        let picker_h = (lines.len() as u16).min(area.height.saturating_sub(1));
        let console_h = area.height.saturating_sub(picker_h + 1);
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(console_h),
                Constraint::Length(picker_h),
                Constraint::Length(1),
            ])
            .split(area);
        if console_h > 0 {
            render_console(frame, ui, chunks[0]);
        }
        let widget = Paragraph::new(Text::from(lines));
        frame.render_widget(widget, chunks[1]);
        frame.render_widget(Paragraph::new(ui.footer_text(width)), chunks[2]);
        return;
    }
    // Log height: input box grows with wrapped content, capped.
    let display = if ui.find.mode.is_some() {
        format!("search: {}", ui.find.query)
    } else {
        format!("› {}", ui.input.text)
    };
    let input_rows = display
        .lines()
        .map(|l| ((ui::cwidth(l) / width.max(1)) + 1) as u16)
        .sum::<u16>()
        .clamp(1, 10)
        + 1; // the top border row
    let menu_lines = if ui.menu_visible() && ui.find.mode.is_none() {
        menu_lines(&ui.menu, ui.menu_at, width)
    } else {
        Vec::new()
    };
    let menu_rows = menu_lines.len() as u16;
    // While a bash command runs, its line and live output tail sit above the
    // input (upstream `activity` window).
    let activity_lines: Vec<String> = if ui.busy {
        match ui.renderer.lock() {
            Ok(mut r) => busy_activity_lines(&mut r, width, util::now()),
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    };
    let activity_rows = activity_lines.len() as u16;
    // The shortcuts help sits under the input (upstream layout), hidden
    // while the menu is up; the footer row below it stays blank.
    let help_lines: Vec<Line<'static>> =
        if ui.help && ui.find.mode.is_none() && !ui.menu_visible() {
            let (texts, page) =
                help_text_lines(width, area.height as usize, ui.busy, ui.help_page);
            ui.help_page = page;
            texts.into_iter().map(Line::from).collect()
        } else {
            Vec::new()
        };
    let help_rows = help_lines.len() as u16;
    let mut constraints = vec![Constraint::Min(0)];
    if menu_rows > 0 {
        constraints.push(Constraint::Length(menu_rows));
    }
    if activity_rows > 0 {
        constraints.push(Constraint::Length(activity_rows));
    }
    constraints.push(Constraint::Length(input_rows));
    if help_rows > 0 {
        constraints.push(Constraint::Length(help_rows));
    }
    constraints.push(Constraint::Length(1));
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    let log_area = chunks[0];
    render_console(frame, ui, log_area);

    let mut next = 1;
    if menu_rows > 0 {
        let menu_widget = Paragraph::new(Text::from(menu_lines));
        frame.render_widget(menu_widget, chunks[next]);
        next += 1;
    }
    if activity_rows > 0 {
        let activity_widget = Paragraph::new(Text::from(
            activity_lines.iter().map(|l| Line::from(l.as_str())).collect::<Vec<_>>(),
        ));
        frame.render_widget(activity_widget, chunks[next]);
        next += 1;
    }
    let input_area = chunks[next];
    let input_widget = Paragraph::new(Text::raw(display))
        .block(Block::default().borders(Borders::TOP))
        .wrap(Wrap { trim: false });
    frame.render_widget(input_widget, input_area);

    let inner = Block::default().borders(Borders::TOP).inner(input_area);
    let (row, col) = if ui.find.mode.is_some() {
        input_cursor_pos(&ui.find.query, ui.find.query.chars().count(), inner.width, "search: ")
    } else {
        input_cursor_pos(&ui.input.text, ui.input.cursor, inner.width, "› ")
    };
    let cy = inner.y + row.min(inner.height.saturating_sub(1));
    let cx = inner.x + col.min(inner.width.saturating_sub(1));
    frame.set_cursor(cx, cy);
    next += 1;
    if help_rows > 0 {
        let help_widget = Paragraph::new(Text::from(help_lines));
        frame.render_widget(help_widget, chunks[next]);
        next += 1;
    }

    let footer = Paragraph::new(ui.footer_text(width)).style(Style::default());
    frame.render_widget(footer, chunks[next]);
}

/// One crossterm key as the vi layer sees it; Alt-modified keys (Alt-P,
/// Alt-↑↓) and Tab stay FreeHand's, so they map to nothing here.
fn vi_key(key: &KeyEvent) -> Option<ViKey> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Char(c) if ctrl && !alt => Some(ViKey::CtrlChar(c.to_ascii_lowercase())),
        KeyCode::Char(c) if !ctrl && !alt => Some(ViKey::Char(c)),
        KeyCode::Esc if !ctrl && !alt => Some(ViKey::Esc),
        KeyCode::Enter if !ctrl && !alt => Some(ViKey::Enter),
        KeyCode::Backspace if !ctrl && !alt => Some(ViKey::Backspace),
        KeyCode::Delete if !ctrl && !alt => Some(ViKey::Delete),
        KeyCode::Left if !ctrl && !alt => Some(ViKey::Left),
        KeyCode::Right if !ctrl && !alt => Some(ViKey::Right),
        KeyCode::Up if !ctrl && !alt => Some(ViKey::Up),
        KeyCode::Down if !ctrl && !alt => Some(ViKey::Down),
        KeyCode::Home if !ctrl && !alt => Some(ViKey::Home),
        KeyCode::End if !ctrl && !alt => Some(ViKey::End),
        KeyCode::Insert if !ctrl && !alt => Some(ViKey::Insert),
        _ => None,
    }
}

fn handle_key(ui: &mut Ui, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    // Ctrl-F owns the keys while searching (upstream `finding` filter): typing
    // edits the query, enter/n/N move between matches, esc or ctrl+c closes.
    if ui.find.mode.is_some() {
        match key.code {
            KeyCode::Esc => ui.find.end(Some(&mut ui.console.log)),
            KeyCode::Char('c') if ctrl => ui.find.end(Some(&mut ui.console.log)),
            KeyCode::Enter | KeyCode::Up if !alt && !ctrl => {
                ui.find.mode = Some(FindMode::Moving);
                ui.find.step(&mut ui.console.log, -1);
            }
            KeyCode::Up if alt || ctrl => {
                if !ui.console.to_mark(-1) {
                    ui.flash("No earlier message of yours", 1.5);
                }
            }
            KeyCode::Down if alt || ctrl => {
                ui.console.to_mark(1);
            }
            KeyCode::Char('p') if ctrl => {
                ui.find.mode = Some(FindMode::Moving);
                ui.find.step(&mut ui.console.log, -1);
            }
            KeyCode::Down if !alt && !ctrl => {
                ui.find.mode = Some(FindMode::Moving);
                ui.find.step(&mut ui.console.log, 1);
            }
            KeyCode::Char('n') if ctrl => {
                ui.find.mode = Some(FindMode::Moving);
                ui.find.step(&mut ui.console.log, 1);
            }
            KeyCode::Char('f') if ctrl => {
                ui.find.mode = Some(FindMode::Moving);
                ui.find.step(&mut ui.console.log, -1);
            }
            KeyCode::Char('n') if ui.find.mode == Some(FindMode::Moving) => {
                ui.find.step(&mut ui.console.log, -1);
            }
            KeyCode::Char('N') if ui.find.mode == Some(FindMode::Moving) => {
                ui.find.step(&mut ui.console.log, 1);
            }
            KeyCode::Backspace => {
                ui.find.query.pop();
                ui.find.changed(&mut ui.console.log);
            }
            KeyCode::Char('u') if ctrl => {
                ui.find.query.clear();
                ui.find.changed(&mut ui.console.log);
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                ui.find.query.push(c);
                ui.find.changed(&mut ui.console.log);
            }
            _ => {}
        }
        return;
    }
    // Ctrl-X Ctrl-E opens the editor (upstream's key sequence): an unmatched
    // second key is then processed normally.
    if ui.ctrl_x {
        ui.ctrl_x = false;
        if ctrl && key.code == KeyCode::Char('e') && !ui.menu_visible() {
            ui.edit_in_editor();
            return;
        }
    }
    // The `?` shortcuts help (upstream InputArea.help): `?` on an empty
    // input toggles it (not in vi navigation, where `?` is prompt_toolkit's
    // own key); while open, ↑↓/PgUp/PgDn page and Esc (or `?`) closes.
    // Any text change closes it too, via refresh_menu (upstream
    // `_text_changed`).
    if ui.help {
        match key.code {
            KeyCode::Esc => {
                ui.help = false;
                return;
            }
            KeyCode::Up if !alt && !ctrl => {
                ui.help_page = ui.help_page.saturating_sub(1);
                return;
            }
            KeyCode::Down if !alt && !ctrl => {
                ui.help_page += 1;
                return;
            }
            KeyCode::PageUp => {
                ui.help_page = ui.help_page.saturating_sub(1);
                return;
            }
            KeyCode::PageDown => {
                ui.help_page += 1;
                return;
            }
            KeyCode::Char('?') if !ctrl && !alt && ui.input.text.is_empty() => {
                ui.help = false;
                ui.help_page = 0;
                return;
            }
            _ => {}
        }
    } else if key.code == KeyCode::Char('?')
        && !ctrl
        && !alt
        && ui.input.text.is_empty()
        && ui.pending_rename.is_none()
        && !(ui.vim && ui.vi.mode != ViMode::Insert)
    {
        ui.help = true;
        ui.help_page = 0;
        return;
    }
    // The completion menu owns its keys while it is visible and the model is
    // not working (upstream InputArea bindings, filter `menu & typing`).
    if ui.menu_visible() {
        let len = ui.menu.len();
        match key.code {
            KeyCode::Enter => {
                let insert = ui.menu[ui.menu_at].0.clone();
                if insert.starts_with('/') {
                    if insert == "/rename" {
                        ui.accept_selected();
                        ui.input.insert_text(" ", true);
                        ui.refresh_menu();
                    } else {
                        ui.accept_selected();
                        ui.take_input_and_submit();
                    }
                } else {
                    ui.accept_selected();
                }
                return;
            }
            KeyCode::Tab => {
                ui.accept_selected();
                return;
            }
            KeyCode::Up if !alt && !ctrl => {
                ui.menu_at = (ui.menu_at + len - 1) % len;
                return;
            }
            KeyCode::Down if !alt && !ctrl => {
                ui.menu_at = (ui.menu_at + 1) % len;
                return;
            }
            KeyCode::Char('p') if ctrl => {
                ui.menu_at = (ui.menu_at + len - 1) % len;
                return;
            }
            KeyCode::Char('n') if ctrl => {
                ui.menu_at = (ui.menu_at + 1) % len;
                return;
            }
            KeyCode::Esc => {
                ui.menu_closed = true;
                return;
            }
            _ => {}
        }
    }
    // Vi editing (`/vim`, upstream prompt_toolkit `EditingMode.VI`): the vi
    // layer owns its keys; what it does not own falls through to the
    // bindings below (FreeHand's own Ctrl keys stay bound in every mode,
    // and Enter submits from navigation mode too).
    let mut vi_snapshot: Option<(String, usize, ViMode)> = None;
    if ui.vim && ui.pending_rename.is_none() {
        if let Some(vk) = vi_key(&key) {
            let before = (ui.input.text.clone(), ui.input.cursor);
            let mode_before = ui.vi.mode;
            match ui.vi.apply_key(&mut ui.input, vk) {
                ViOutcome::Consumed => {
                    if !ui.vi.just_undid()
                        && (ui.input.text.as_str(), ui.input.cursor)
                            != (before.0.as_str(), before.1)
                    {
                        ui.vi.push_undo(before);
                        ui.help = false;
                    }
                    if !ui.busy {
                        ui.refresh_menu();
                    }
                    return;
                }
                ViOutcome::HistoryUp { count, to_start } => {
                    ui.help = false;
                    ui.history_up_n(count, to_start);
                    if !ui.busy {
                        ui.refresh_menu();
                    }
                    return;
                }
                ViOutcome::HistoryDown { count, to_start } => {
                    ui.help = false;
                    ui.history_down_n(count, to_start);
                    if !ui.busy {
                        ui.refresh_menu();
                    }
                    return;
                }
                ViOutcome::HistoryTo(idx) => {
                    ui.help = false;
                    ui.history_to(idx);
                    if !ui.busy {
                        ui.refresh_menu();
                    }
                    return;
                }
                ViOutcome::Fallthrough => {
                    vi_snapshot = Some((before.0, before.1, mode_before));
                }
            }
        }
    }
    match key.code {
        KeyCode::Char('c') if ctrl => {
            if ui.busy {
                ui.stop_turn();
            } else {
                ui.pending_rename = None;
                ui.input.set_document("", 0);
            }
        }
        KeyCode::Char('d') if ctrl => {
            if !ui.busy && ui.input.text.is_empty() {
                ui.quit = true;
            }
        }
        KeyCode::Char('a') if ctrl => ui.input.cursor = 0,
        KeyCode::Char('e') if ctrl => ui.input.cursor = ui.input.len_chars(),
        KeyCode::Char('u') if ctrl => {
            let n = ui.input.cursor;
            ui.input.delete_before_cursor(n);
        }
        KeyCode::Char('k') if ctrl => {
            let text: String = ui.input.text.chars().take(ui.input.cursor).collect();
            ui.input.set_document(&text, ui.input.cursor);
        }
        KeyCode::Char('w') if ctrl => {
            while ui.input.cursor > 0 {
                let before: String = ui
                    .input
                    .text
                    .chars()
                    .take(ui.input.cursor.saturating_sub(1))
                    .collect();
                if before.ends_with(char::is_whitespace) {
                    ui.input.delete_before_cursor(1);
                } else {
                    break;
                }
            }
            while ui.input.cursor > 0 {
                let before: String = ui
                    .input
                    .text
                    .chars()
                    .take(ui.input.cursor.saturating_sub(1))
                    .collect();
                if before.ends_with(char::is_whitespace) {
                    break;
                }
                ui.input.delete_before_cursor(1);
            }
        }
        KeyCode::Char('o') if ctrl => ui.toggle_expanded(),
        KeyCode::Char('f') if ctrl => {
            let _ = ui.find.start(true);
        }
        KeyCode::Char('r') if ctrl && !ui.menu_visible() => ui.open_history_search(),
        KeyCode::Char('g') if ctrl && !ui.menu_visible() => ui.edit_in_editor(),
        KeyCode::Char('x') if ctrl && !ui.menu_visible() => ui.ctrl_x = true,
        KeyCode::Char('v') if ctrl && ui.find.mode.is_none() => ui.paste_image(),
        KeyCode::Char('l') if ctrl => ui.full_redraw = true,
        KeyCode::Char('p') if alt => {
            if ui.busy {
                ui.flash("Alt-P switches the model once it is done (esc stops it)", 2.0);
            } else {
                ui.open_model_picker();
            }
        }
        KeyCode::Char('p') if ctrl => ui.history_up(),
        KeyCode::Char('n') if ctrl => ui.history_down(),
        KeyCode::Char(c) if !ctrl && !alt => {
            let mut buf = [0u8; 4];
            ui.input.insert_text(c.encode_utf8(&mut buf), true);
        }
        KeyCode::Enter => ui.take_input_and_submit(),
        KeyCode::Up if alt || ctrl => {
            if !ui.console.to_mark(-1) {
                ui.flash("No earlier message of yours", 1.5);
            }
        }
        KeyCode::Down if alt || ctrl => {
            ui.console.to_mark(1);
        }
        KeyCode::Up => ui.history_up(),
        KeyCode::Down => ui.history_down(),
        KeyCode::Backspace => {
            ui.input.delete_before_cursor(1);
        }
        KeyCode::Delete => {
            ui.input.delete(1);
        }
        KeyCode::Left => {
            ui.input.cursor = ui.input.cursor.saturating_sub(1);
        }
        KeyCode::Right => {
            ui.input.cursor = (ui.input.cursor + 1).min(ui.input.len_chars());
        }
        KeyCode::Home => ui.input.cursor = 0,
        KeyCode::End => ui.input.cursor = ui.input.len_chars(),
        KeyCode::PageUp => ui.console.log.scroll(10),
        KeyCode::PageDown => ui.console.log.scroll(-10),
        KeyCode::Esc => {
            if ui.busy {
                ui.stop_turn();
            } else if ui.pending_rename.is_some() {
                ui.pending_rename = None;
                ui.input.set_document("", 0);
            } else {
                // Esc Esc within a second (upstream InputArea): clear the
                // input, or rewind when it is already empty.
                let now = std::time::Instant::now();
                let again = ui
                    .last_esc
                    .map(|t| now.duration_since(t) < std::time::Duration::from_secs(1))
                    .unwrap_or(false);
                if again {
                    ui.last_esc = None;
                    if ui.input.text.is_empty() {
                        ui.open_rewind();
                    } else {
                        ui.clear_input();
                    }
                } else {
                    ui.last_esc = Some(now);
                    let msg = if ui.input.text.is_empty() {
                        "Esc again to rewind"
                    } else {
                        "Esc again to clear the input"
                    };
                    ui.flash(msg, 1.0);
                }
            }
        }
        _ => {}
    }
    // Plain insert-mode typing the vi layer passed through is undoable
    // here (one snapshot per keystroke; coarser than prompt_toolkit).
    if let Some((text, cursor, mode_before)) = vi_snapshot {
        if mode_before == ViMode::Insert
            && matches!(key.code, KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete)
            && (ui.input.text != text || ui.input.cursor != cursor)
        {
            ui.vi.push_undo((text, cursor));
        }
    }
    if !ui.busy {
        ui.refresh_menu();
    }
}

pub fn run(mut agent: Agent, first: Option<String>, resumed: bool) -> Result<()> {
    agent.login_hint = "/login".into(); // a failed sign-in is fixed from here, without leaving (upstream ui.open)
    agent.api_key_override = auth::credentials(&agent.cfg).ok().and_then(|(key, _)| key);
    let _ = agent.start();
    let (tw, th) = crossterm::terminal::size().unwrap_or((80, 24));
    let workdir = workdir_of(&agent);
    let (tx, rx) = channel::<TurnMsg>();
    // A finished drag hands its text here (upstream `log.on_copy`): the event
    // loop copies it and flashes how long it was.
    let copied_text: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let mut console = LogConsole::new(tw.max(10) as usize);
    {
        let slot = copied_text.clone();
        console.log.on_copy = Box::new(move |text: String| {
            if let Ok(mut held) = slot.lock() {
                *held = Some(text);
            }
        });
    }
    let mut seeded_history = inputs::ProjectHistory::new(
        &crate::config::home().join("history"),
        &workdir,
    )
    .load_history_strings();
    seeded_history.reverse();
    let mut ui = Ui {
        model: agent.cfg.model.clone(),
        session_label: session::session_id(&agent.h),
        agent: Some(agent),
        console,
        input: InputBuffer::new(),
        renderer: Arc::new(Mutex::new({
            let mut r = Renderer::new(
                tw.max(20) as usize,
                th.max(4) as usize,
                false,
                "titles",
                &workdir,
            );
            r.live_lines = true;
            r
        })),
        tx,
        rx,
        busy: false,
        cancel: None,
        pending: Vec::new(),
        history: seeded_history,
        history_idx: None,
        history_stash: String::new(),
        menu: Vec::new(),
        menu_at: 0,
        menu_closed: false,
        commands: Vec::new(),
        files: RefCell::new(inputs::FileIndex::new(&workdir)),
        picker: None,
        pending_rename: None,
        ctrl_x: false,
        last_esc: None,
        resume_everywhere: false,
        models_pending: false,
        pending_model_key: None,
        model_cache: HashMap::new(),
        theme_setting: session::load_settings()
            .get("theme")
            .and_then(Value::as_str)
            .unwrap_or("auto")
            .to_string(),
        bar_kind: {
            let kind = session::load_settings()
                .get("context_bar")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if ["line", "wide", "block"].contains(&kind.as_str()) { kind } else { "wide".to_string() }
        },
        hidden_steps: 0,
        replay_every: false,
        flash: None,
        full_redraw: false,
        mouse_capture: session::load_settings().get("mouse") != Some(&Value::Bool(false)),
        mouse_down: false,
        copied_text,
        find: FindState::new(),
        images: Vec::new(),
        image_paths: HashMap::new(),
        quit: false,
        vim: session::load_settings()
            .get("editor_mode")
            .and_then(Value::as_str)
            == Some("vim"),
        vi: ViState::new(),
        help: false,
        help_page: 0,
        setup_due: false,
    };
    ui.setup_due = ui.credentials_missing();
    let has_items = ui.agent.as_ref().map(|a| !a.items.is_empty()).unwrap_or(false);
    ui.refresh_menu_sources();
    ui.print_banner();
    if resumed && has_items {
        ui.replay_conversation(true);
    }
    if let Ok(mut r) = ui.renderer.lock() {
        r.printed = true;
        r.last_kind = Some("banner".to_string());
    }

    enable_raw_mode()?;
    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen, crossterm::event::EnableBracketedPaste)?;
    if ui.mouse_capture {
        execute!(stdout, EnableMouseCapture)?;
    }
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let result = event_loop(&mut terminal, &mut ui, first);

    // Restore the terminal, then leave the conversation in the scrollback
    // (upstream `run()` finish), followed by the goodbye line.
    let _ = terminal.clear();
    let _ = disable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        crossterm::event::DisableMouseCapture,
        crossterm::event::DisableBracketedPaste,
        LeaveAlternateScreen,
        crossterm::cursor::Show
    );
    let goodbye = ui.goodbye();
    let lines = &ui.console.log.lines;
    let keep_from = lines.len().saturating_sub(ui::SCROLLBACK_LINES);
    let mut out = std::io::stdout().lock();
    for line in &lines[keep_from..] {
        let clean = line.rsplit('\r').next().unwrap_or(line);
        let _ = writeln!(out, "{clean}");
    }
    let _ = writeln!(out, "{goodbye}");
    let _ = out.flush();
    if let Some(agent) = ui.agent.as_mut() {
        agent.save_transcript(true);
        agent.save_meta();
    }
    result?;
    Ok(())
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    ui: &mut Ui,
    first: Option<String>,
) -> Result<()> {
    // Nothing to sign requests with: offer the ways to get it once, before
    // the first message (upstream `setup_due` in the loop).
    let mut held_first = first;
    if ui.setup_due {
        ui.setup_due = false;
        ui.login();
        if ui.credentials_missing() {
            if let Some(first) = held_first.take() {
                let len = first.chars().count();
                ui.input.set_document(&first, len);
                ui.refresh_menu();
            }
        }
    }
    if let Some(first) = held_first {
        let expanded = ui.agent.as_ref().and_then(|agent| {
            usercommands::expand(&workdir_of(agent), &first, trusted(agent), COMMAND_NAMES)
        });
        ui.start_turn(expanded.unwrap_or(first));
    }
    // What the terminal was last told about mouse capture (applied at
    // startup above); /mouse flips `ui.mouse_capture` and the loop applies it.
    let mut capture_on = ui.mouse_capture;
    loop {
        ui.drain_channel();
        if ui.quit && !ui.busy {
            break;
        }
        if capture_on != ui.mouse_capture {
            capture_on = ui.mouse_capture;
            if capture_on {
                let _ = execute!(terminal.backend_mut(), EnableMouseCapture);
            } else {
                let _ = execute!(terminal.backend_mut(), DisableMouseCapture);
            }
        }
        if ui.full_redraw {
            let _ = terminal.clear();
            ui.full_redraw = false;
        }
        {
            let ui = &mut *ui;
            terminal.draw(|f| draw(f, ui))?;
        }
        if !event::poll(std::time::Duration::from_millis(100))? {
            continue;
        }
        match event::read()? {
            Event::Key(key) => {
                if key.kind == event::KeyEventKind::Release {
                    continue;
                }
                if ui.quit && !ui.busy {
                    break;
                }
                if ui.quit && ui.busy {
                    // Quitting while busy: the turn was stopped; ignore keys
                    // until the worker reports back.
                    continue;
                }
                if ui.picker.is_some() {
                    ui.picker_key(key);
                    continue;
                }
                handle_key(ui, key);
                if ui.quit && ui.busy {
                    ui.stop_turn();
                }
            }
            Event::Paste(data) => {
                if ui.find.mode.is_some() && ui.picker.is_none() {
                    let text = data.replace('\n', " ");
                    ui.find.query.push_str(&text);
                    ui.find.changed(&mut ui.console.log);
                } else if !ui.busy && ui.picker.is_none() {
                    match ui.paste_image_path(&data) {
                        Some(insert) => ui.input.insert_text(&insert, true),
                        None => ui.input.insert_text(&data, true),
                    }
                    ui.refresh_menu();
                }
            }
            Event::Mouse(mouse) => {
                if ui.mouse_capture {
                    match mouse.kind {
                        MouseEventKind::ScrollUp => ui.console.log.scroll(3),
                        MouseEventKind::ScrollDown => ui.console.log.scroll(-3),
                        MouseEventKind::Down(MouseButton::Left) => {
                            // The log pane starts at the top of the screen;
                            // press/drag outside it (or under a picker) do nothing.
                            let row = mouse.row as usize;
                            if ui.picker.is_none()
                                && ui.console.log.height > 0
                                && row < ui.console.log.height
                            {
                                ui.mouse_down = true;
                                ui.console.log.press(row, mouse.column as usize);
                            }
                        }
                        MouseEventKind::Drag(MouseButton::Left) => {
                            if ui.mouse_down && ui.picker.is_none() {
                                ui.console.log.drag(mouse.row as usize, mouse.column as usize);
                            }
                        }
                        MouseEventKind::Up(_) => {
                            if ui.mouse_down {
                                ui.mouse_down = false;
                                ui.console.log.release();
                                let copied = ui
                                    .copied_text
                                    .lock()
                                    .ok()
                                    .and_then(|mut held| held.take());
                                if let Some(text) = copied {
                                    let n = text.chars().count();
                                    crate::tui::copy_to_clipboard(&text);
                                    ui.flash(&format!("Copied {n} characters"), 2.0);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            Event::Resize(w, _) => {
                ui.console.reflow(w.max(10) as usize, false);
                if let Ok(mut r) = ui.renderer.lock() {
                    r.width = w.max(20) as usize;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_activity_shows_command_clock_and_tail() {
        let dir = std::env::temp_dir().join(format!("fh-activity-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let outfile = dir.join("out.txt");
        std::fs::write(&outfile, "$ echo hi\nsleep 30\none\ntwo\nthree\nfour\nfive\n").unwrap();
        let mut r = Renderer::new(80, 24, true, "titles", &dir);
        let now = 1_700_000_000.0;
        r.phase_t0 = now - 3.0;
        r.tool = Some((
            "bash".to_string(),
            json!({"command": "echo hi\nsleep 30"}).as_object().unwrap().clone(),
        ));
        r.tool_file = Some(outfile.display().to_string());
        let lines = busy_activity_lines(&mut r, 80, now);
        // command first line with its clock, then the last TAIL_LINES output lines
        assert_eq!(lines.len(), 1 + ui::TAIL_LINES, "{lines:?}");
        assert!(lines[0].contains("$ echo hi"), "{}", lines[0]);
        assert!(lines[0].contains("· 3s"), "{}", lines[0]);
        assert!(lines[1].contains("two"), "{}", lines[1]);
        assert!(lines[4].contains("five"), "{}", lines[4]);
        // expanded: the tail is in the log, so only the command line stays
        r.expanded = true;
        let lines = busy_activity_lines(&mut r, 80, now);
        assert_eq!(lines.len(), 1, "{lines:?}");
        // a non-bash tool shows nothing
        r.expanded = false;
        r.tool = Some(("read_file".to_string(), json!({}).as_object().unwrap().clone()));
        assert!(busy_activity_lines(&mut r, 80, now).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn footer_line_wide_shows_model_hint_bar_and_cost() {
        let line = build_footer_line(100, "fake · high", Some(0.25), "wide", "$0.05", "? for shortcuts", false);
        assert!(line.starts_with("  fake · high   ? for shortcuts"), "{line:?}");
        assert!(line.contains("context "), "{line:?}");
        assert!(line.contains("25%"), "{line:?}");
        assert!(line.contains("$0.05"), "{line:?}");
        assert!(line.ends_with("  "), "{line:?}");
        assert_eq!(ui::cwidth(&line), 100, "{line:?}");
    }

    #[test]
    fn footer_line_gives_up_bar_then_hint_as_it_narrows() {
        // 60 wide: no bar (percent stays), hint and cost fit
        let line = build_footer_line(60, "fake · high", Some(0.25), "wide", "$0.05", "? for shortcuts", false);
        assert!(line.contains("25% context"), "{line:?}");
        assert!(line.contains("? for shortcuts"), "{line:?}");
        assert!(line.contains("$0.05"), "{line:?}");
        // 40 wide: the hint is given up before the percentage
        let line = build_footer_line(40, "fake · high", Some(0.25), "wide", "$0.05", "? for shortcuts", false);
        assert!(line.contains("25% context"), "{line:?}");
        assert!(!line.contains("shortcuts"), "{line:?}");
        // 24 wide: hint given up, model fitted
        let line = build_footer_line(24, "fake · high", Some(0.25), "wide", "$0.05", "? for shortcuts", false);
        assert!(!line.contains("shortcuts"), "{line:?}");
        assert!(line.starts_with("  fake"), "{line:?}");
        // no level and no tail: just model and hint
        let line = build_footer_line(80, "fake · high", None, "wide", "", "? for shortcuts", false);
        assert!(line.starts_with("  fake · high   ? for shortcuts"), "{line:?}");
        assert_eq!(ui::cwidth(&line), 80, "{line:?}");
    }

    #[test]
    fn footer_line_protected_hint_survives_narrow_rows() {
        let line = build_footer_line(10, "fake · high", Some(0.25), "wide", "$0.05", "Copied 3 characters", true);
        assert_eq!(line, "  Copied 3 characters");
    }

    #[test]
    fn menu_lines_window_and_overflow() {
        let menu: Vec<(String, String, String)> = (0..25)
            .map(|i| (format!("/c{i}"), format!("/c{i}"), format!("desc {i}")))
            .collect();
        let lines = menu_lines(&menu, 0, 80);
        assert_eq!(lines.len(), 9); // 8 rows + overflow line
        let first: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(first.starts_with(" ❯ /c0"), "{first}");
        let last: String = lines[8].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(last, "   1 of 25 · ↑↓ for more");
        // selection near the end: window slides, no overflow line past the end
        let lines = menu_lines(&menu, 24, 80);
        assert_eq!(lines.len(), 9);
        let row: String = lines[7].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(row.starts_with(" ❯ /c24"), "{row}");
        let last: String = lines[8].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(last, "   25 of 25 · ↑↓ for more");
        // few rows: no overflow line, descriptions dropped when narrow
        let few = vec![("/a".to_string(), "/a".to_string(), "d".to_string())];
        let lines = menu_lines(&few, 0, 20);
        assert_eq!(lines.len(), 1);
    }

    #[test]
    fn picker_lines_mark_selected_row() {
        let rows = vec![
            ("gpt-a".to_string(), "current".to_string()),
            ("gpt-b".to_string(), String::new()),
        ];
        let frags = crate::tui::picker_body("Model", &rows, &[0, 1], 1, 60, "", "hint", None);
        let lines = fragments_to_lines(&frags);
        let text: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect();
        let sel = text.iter().position(|l| l.contains("gpt-b")).unwrap();
        // the selected row's spans are reversed (the band)
        assert!(
            lines[sel].spans.iter().any(|s| s.style.add_modifier.contains(Modifier::REVERSED)),
            "{:?}",
            lines[sel].spans
        );
        let other = text.iter().position(|l| l.contains("gpt-a")).unwrap();
        assert!(
            !lines[other].spans.iter().any(|s| s.style.add_modifier.contains(Modifier::REVERSED)),
            "{:?}",
            lines[other].spans
        );
    }

    #[test]
    fn commands_table_matches_groups() {
        let grouped: Vec<(&str, &str)> =
            ui::COMMAND_GROUPS.iter().flat_map(|(_, rows)| rows.iter().copied()).collect();
        assert_eq!(grouped, ui::COMMANDS);
        assert_eq!(ui::COMMANDS[0].0, "/diff");
        assert_eq!(ui::COMMANDS[ui::COMMANDS.len() - 1].0, "/help");
    }

    #[test]
    fn image_tokens_unique_in_order() {
        assert_eq!(image_tokens("look [Image #2] and [Image #1] then [Image #2]"), vec![2, 1]);
        assert_eq!(image_tokens("[Image #] [Image x] [Image #12]"), vec![12]);
        assert!(image_tokens("no images here").is_empty());
        assert_eq!(strip_image_tokens("a [Image #1] b [Image #22]c"), "a b c");
        assert_eq!(strip_image_tokens("[Image #3]"), "");
    }

    #[test]
    fn help_lines_columns_and_paging() {
        // wide + tall: 3 columns filled down, one page, no indicator
        let (lines, page) = help_text_lines(100, 28, false, 0);
        assert_eq!(page, 0);
        assert_eq!(lines.len(), 6);
        let first = &lines[0];
        assert!(first.contains('/'), "{first}");
        assert!(first.contains("commands"), "{first}");
        assert!(first.contains("ctrl+r"), "{first}"); // column 2 starts at entry 6
        assert!(first.contains("ctrl+v"), "{first}"); // column 3 starts at entry 12
        assert!(lines.iter().all(|l| !l.contains("more · esc close")), "{lines:?}");
        // narrow: 1 column, 18 rows, still one page at 28 rows
        let (lines, _) = help_text_lines(30, 28, false, 0);
        assert_eq!(lines.len(), 18);
        assert!(lines[0].contains("commands"), "{:?}", lines[0]);
        assert!(lines[17].contains("quit"), "{:?}", lines[17]);
        // short screen: paged 4 + indicator, page clamped to the last
        let (lines, page) = help_text_lines(100, 10, false, 0);
        assert_eq!(page, 0);
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[4], " 1/2 · ↑↓ more · esc close");
        let (lines, page) = help_text_lines(100, 10, false, 1);
        assert_eq!(page, 1);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[2], " 2/2 · ↑↓ more · esc close");
        let (_, page) = help_text_lines(100, 10, false, 99);
        assert_eq!(page, 1);
        // busy reserves two more rows (upstream)
        let (lines, _) = help_text_lines(100, 12, true, 0);
        assert_eq!(lines.last().unwrap(), " 1/2 · ↑↓ more · esc close");
        let (lines, _) = help_text_lines(100, 12, false, 0);
        assert_eq!(lines.len(), 6); // idle at 12 rows: available 7, unpaged
    }
}

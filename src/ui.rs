use crate::agent::Agent;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use std::path::Path;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
use once_cell::sync::Lazy;
use regex::Regex;

pub const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

pub const ALIASES: &[(&str, &str)] = &[
    ("/exit", "/quit"),
    ("/clear", "/new"),
    ("/branch", "/fork"),
];

pub const GATEWAY_DOC: &str = "https://github.com/microsoft/FreeHand/blob/main/docs/gateway.md";

/// The commands as /help groups them; the `/` menu lists them in this order
/// (upstream `ui.py` COMMAND_GROUPS).
pub const COMMAND_GROUPS: &[(&str, &[(&str, &str)])] = &[
    (
        "Conversation",
        &[
            ("/diff", "file changes since your last message (/diff all: since the first; /diff PATH: one file)"),
            ("/undo", "put the files back as they were before your last message"),
            ("/copy", "copy the model's last reply (/copy 2: the one before it; /copy code: a code block in it)"),
            ("/fork", "copy this conversation into a new session and go on there (also /branch)"),
            ("/context", "open the model's editable transcript in $EDITOR"),
            ("/thinking", "show the model's reasoning summaries (full) or leave them out"),
            ("/export", "save this session as a web page (or Markdown: /export notes.md)"),
        ],
    ),
    (
        "Session",
        &[
            ("/new", "start a new session in this directory"),
            ("/resume", "switch to an earlier session (ctrl+a: every folder's; ctrl+r renames, ctrl+d deletes)"),
            ("/rename", "give this session a title"),
            ("/status", "model, credentials, context and cost of this session"),
            ("/quit", "leave (Ctrl-D also works)"),
        ],
    ),
    (
        "Model",
        &[
            ("/model", "switch the model"),
            ("/effort", "reasoning effort, among those the model takes"),
            ("/usage", "this session's tokens and cost (and your ChatGPT plan's page)"),
        ],
    ),
    (
        "Setup",
        &[
            ("/login", "sign in with ChatGPT, or save an OpenAI or Anthropic API key"),
            ("/logout", "remove the ChatGPT sign-in or a saved API key"),
            ("/mcp", "your MCP servers and their tools"),
            ("/skills", "the skills a new session here is told about"),
            ("/theme", "dark or light colours, or auto (the terminal's)"),
            ("/vim", "vim keys in the input, or back to the usual ones"),
            ("/mouse", "turn mouse capture off (the terminal selects) or back on (wheel scrolls, drag copies)"),
            ("/help", "commands and keys"),
        ],
    ),
];

/// Every built-in command (name, about) in menu order.
pub const COMMANDS: &[(&str, &str)] = &[
    ("/diff", "file changes since your last message (/diff all: since the first; /diff PATH: one file)"),
    ("/undo", "put the files back as they were before your last message"),
    ("/copy", "copy the model's last reply (/copy 2: the one before it; /copy code: a code block in it)"),
    ("/fork", "copy this conversation into a new session and go on there (also /branch)"),
    ("/context", "open the model's editable transcript in $EDITOR"),
    ("/thinking", "show the model's reasoning summaries (full) or leave them out"),
    ("/export", "save this session as a web page (or Markdown: /export notes.md)"),
    ("/new", "start a new session in this directory"),
    ("/resume", "switch to an earlier session (ctrl+a: every folder's; ctrl+r renames, ctrl+d deletes)"),
    ("/rename", "give this session a title"),
    ("/status", "model, credentials, context and cost of this session"),
    ("/quit", "leave (Ctrl-D also works)"),
    ("/model", "switch the model"),
    ("/effort", "reasoning effort, among those the model takes"),
    ("/usage", "this session's tokens and cost (and your ChatGPT plan's page)"),
    ("/login", "sign in with ChatGPT, or save an OpenAI or Anthropic API key"),
    ("/logout", "remove the ChatGPT sign-in or a saved API key"),
    ("/mcp", "your MCP servers and their tools"),
    ("/skills", "the skills a new session here is told about"),
    ("/theme", "dark or light colours, or auto (the terminal's)"),
    ("/vim", "vim keys in the input, or back to the usual ones"),
    ("/mouse", "turn mouse capture off (the terminal selects) or back on (wheel scrolls, drag copies)"),
    ("/help", "commands and keys"),
];

pub const INDENT: &str = " │    ";

pub const TAIL_LINES: usize = 4;

pub const WAIT_NOTE_S: f64 = 5.0;

pub const MCP_TIMEOUT_S: f64 = 30.0;

pub const PERMISSION_KEYS: &[&str] = &["project_instructions"];

pub const DIFF_LINES: usize = 400;

pub const REPLAY_STEPS: usize = 40;

pub const SCROLLBACK_LINES: usize = 5000;

pub const IRREGULAR: &[&str] = &[
    "children", "feet", "geese", "mice", "men", "oxen", "people", "teeth", "women",
];

pub const NOT_VERBS: &[&str] = &[
    "anything", "billing", "ceiling", "evening", "everything", "morning", "nothing", "pricing",
    "something",
];

fn note_int(data: &serde_json::Value, key: &str) -> i64 {
    match data.get(key) {
        Some(serde_json::Value::Number(n)) => n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64),
        Some(serde_json::Value::String(s)) => s.parse::<f64>().map(|f| f as i64).unwrap_or(0),
        Some(serde_json::Value::Bool(b)) => i64::from(*b),
        _ => 0,
    }
}

fn note_value(data: &serde_json::Value, key: &str) -> String {
    match data.get(key) {
        None | Some(serde_json::Value::Null) => "None".to_string(),
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        Some(v) => v.to_string(),
    }
}

pub fn compaction_note(data: &serde_json::Value) -> String {
    let error_truthy = match data.get("error") {
        None | Some(serde_json::Value::Null) | Some(serde_json::Value::Bool(false)) => false,
        Some(serde_json::Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(serde_json::Value::String(s)) => !s.is_empty(),
        Some(serde_json::Value::Array(a)) => !a.is_empty(),
        Some(serde_json::Value::Object(o)) => !o.is_empty(),
        Some(_) => true,
    };
    if error_truthy {
        let msg = match data.get("error") {
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(serde_json::Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
            Some(v) => v.to_string(),
            None => String::new(),
        };
        return format!("Context compaction skipped: {msg}");
    }
    let commas = |n: i64| {
        let digits = n.unsigned_abs().to_string();
        let mut out = String::new();
        for (i, c) in digits.chars().enumerate() {
            if i > 0 && (digits.len() - i) % 3 == 0 {
                out.push(',');
            }
            out.push(c);
        }
        if n < 0 { format!("-{out}") } else { out }
    };
    format!(
        "Context compacted: {} → ~{} tokens; original transcript archived",
        commas(note_int(data, "tokens_before")),
        commas(note_int(data, "estimated_tokens_after"))
    )
}

pub fn past_tense(title: &str) -> String {
    let title = title.trim();
    if title.ends_with("ing") && !NOT_VERBS.contains(&title) {
        format!("{}ed", title.trim_end_matches('g'))
    } else if title.ends_with("e") {
        format!("{}d", title)
    } else {
        format!("{}ed", title)
    }
}

pub fn size_text(n: i64) -> String {
    if n < 1024 {
        format!("{} B", n)
    } else if n < 1024 * 1024 {
        format!("{:.1} KB", n as f64 / 1024.0)
    } else if n < 1024 * 1024 * 1024 {
        format!("{:.1} MB", n as f64 / 1024.0 / 1024.0)
    } else {
        format!("{:.1} GB", n as f64 / 1024.0 / 1024.0 / 1024.0)
    }
}

pub fn kfmt(n: f64) -> String {
    if n >= 1_000_000.0 {
        format!("{:.1}M", n / 1_000_000.0)
    } else if n >= 1_000.0 {
        format!("{:.1}K", n / 1_000.0)
    } else {
        n.to_string()
    }
}

pub fn edit_note(data: &serde_json::Value) -> String {
    let t0 = note_int(data, "tokens_before");
    let t1 = data.get("tokens_after_est").filter(|v| !v.is_null());
    let mut note = if t0 != 0 {
        if let Some(t1) = t1 {
            let t1f = match t1 {
                serde_json::Value::Number(n) => n.as_f64().unwrap_or(0.0),
                serde_json::Value::String(s) => s.parse().unwrap_or(0.0),
                _ => 0.0,
            };
            format!("{} → ≈{} tokens ({:+.0}%)", kfmt(t0 as f64), kfmt(t1f), 100.0 * (t1f - t0 as f64) / t0 as f64)
        } else {
            format!("{} → {} items", note_value(data, "before"), note_value(data, "after"))
        }
    } else {
        format!("{} → {} items", note_value(data, "before"), note_value(data, "after"))
    };
    let images = note_int(data, "images_after") - note_int(data, "images_before");
    if images != 0 {
        note += &format!(" · {:+} image{}", images, if images.abs() != 1 { "s" } else { "" });
    }
    note
}

pub fn viewed_note(viewed: &[serde_json::Value]) -> String {
    let sizes: Vec<String> = viewed.iter().map(|v| {
        let w_truthy = match v.get("w") {
            None | Some(serde_json::Value::Null) | Some(serde_json::Value::Bool(false)) => false,
            Some(serde_json::Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
            Some(serde_json::Value::String(s)) => !s.is_empty(),
            Some(serde_json::Value::Array(a)) => !a.is_empty(),
            Some(serde_json::Value::Object(o)) => !o.is_empty(),
            Some(_) => true,
        };
        let w = if w_truthy { v.get("w") } else { None };
        match w {
            Some(w) => {
                let w = match w { serde_json::Value::String(s) => s.clone(), other => other.to_string() };
                let h = match v.get("h") {
                    None | Some(serde_json::Value::Null) => "None".to_string(),
                    Some(serde_json::Value::String(s)) => s.clone(),
                    Some(other) => other.to_string(),
                };
                format!("{w}×{h}")
            }
            None => {
                let kb = match v.get("kb") {
                    None | Some(serde_json::Value::Null) => "0".to_string(),
                    Some(serde_json::Value::String(s)) => s.clone(),
                    Some(other) => other.to_string(),
                };
                format!("{kb} KB")
            }
        }
    }).collect();
    let mut shown = sizes[..sizes.len().min(3)].join(", ");
    if sizes.len() > 3 {
        shown += &format!(", +{}", sizes.len() - 3);
    }
    format!("{} image{} · {}", viewed.len(), if viewed.len() != 1 { "s" } else { "" }, shown)
}

pub fn cost_text(agent: &Agent, long: bool) -> String {
    let m = &agent.meta;
    if !m.cost_known || m.input_tokens == 0 {
        return String::new();
    }
    if m.auth.as_deref() == Some("chatgpt") {
        let mut text = format!("≈${:.2}", m.cost_usd);
        if long {
            text.push_str(" at API prices");
        }
        return text;
    }
    format!("${:.2}", m.cost_usd)
}

pub fn status_text(agent: &Agent) -> String {
    if agent.meta.status == "running" {
        "working".into()
    } else if agent.meta.turn > 0 {
        "idle".into()
    } else {
        "new".into()
    }
}

pub fn context_share(agent: &Agent) -> Option<f64> {
    // Upstream `context_share`: the share of the context window the last request used.
    let window = agent.cfg.context_window.filter(|w| *w > 0)?;
    let used = agent.meta.last_context_tokens;
    if used == 0 {
        return None;
    }
    Some((used as f64 / window as f64).min(1.0))
}

pub fn footer_parts(agent: &Agent) -> (String, String) {
    // Upstream `footer_parts`: model and effort before the context bar, cost after.
    let head = format!("{} · {}", agent.cfg.model, agent.cfg.reasoning_effort);
    let cost = if agent.meta.cost_usd >= 0.01 { cost_text(agent, false) } else { String::new() };
    (head, cost)
}

pub fn key_text(env: &str) -> String {
    env.replace('_', "-").to_lowercase()
}

pub const PLAN_SERVICES: &[&str] = &["ChatGPT plan", "GitHub Copilot"];

pub fn service_text(cfg: &serde_json::Value, _kind: &str) -> String {
    let provider = cfg.get("provider").and_then(|v| v.as_str()).unwrap_or("openai-responses");
    let auth = cfg.get("auth").and_then(|v| v.as_str()).unwrap_or("");

    match (provider, auth) {
        ("openai-responses", "chatgpt") => "ChatGPT".into(),
        ("github-copilot", _) => "GitHub Copilot".into(),
        ("anthropic", _) => "Anthropic".into(),
        ("openai-chat", _) if cfg.get("api_base").and_then(|v| v.as_str()).map(|b| b.contains("openrouter.ai")).unwrap_or(false) => "OpenRouter".into(),
        ("openai-chat", _) => "OpenAI-compatible".into(),
        ("openai-responses", _) if !auth.is_empty() => "OpenAI Responses".into(),
        _ => provider.into(),
    }
}

pub fn plan_text(agent: &Agent) -> String {
    if agent.cfg.provider == crate::provider::RESPONSES && agent.cfg.auth == "chatgpt" {
        "ChatGPT plan".into()
    } else if agent.cfg.provider == crate::provider::COPILOT {
        "GitHub Copilot".into()
    } else {
        String::new()
    }
}

pub fn user_item_text(item: &serde_json::Value) -> String {
    item.get("content")
        .and_then(|c| c.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

pub fn short_path(p: &Path) -> String {
    let home = dirs::home_dir().unwrap_or_default();
    let path_str = p.to_string_lossy();
    if path_str.starts_with(home.to_string_lossy().as_ref()) {
        path_str.replacen(home.to_string_lossy().as_ref(), "~", 1)
    } else {
        path_str.to_string()
    }
}

pub fn command_kind(command: &str) -> String {
    // Check if the full command contains a write redirect pattern
    if WRITES.is_match(command) {
        return "run".into();
    }
    // Split on shell operators and find the first meaningful word
    let ops = ['&', '|', ';', '\n'];
    let segments: Vec<&str> = command
        .split(|c| ops.contains(&c))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    for seg in &segments {
        let words: Vec<&str> = seg.split_whitespace().collect();
        if words.is_empty() {
            continue;
        }
        let first = words[0];
        // Skip shell builtins
        if matches!(first, "cd" | "export" | "set" | "source" | "." | "pushd" | "popd") {
            continue;
        }
        // Check if it's git grep
        if words.len() >= 2 && words[0] == "git" && words[1] == "grep" {
            return "search".into();
        }
        if SEARCH.iter().any(|s| first.ends_with(s)) {
            return "search".into();
        }
        if READ.iter().any(|s| first == *s) {
            return "read".into();
        }
        if LIST.iter().any(|s| first == *s) {
            return "list".into();
        }
        return "run".into();
    }
    "run".into()
}

const SEARCH: &[&str] = &["grep", "rg", "ag", "ack", "find", "fd", "git grep"];

const READ: &[&str] = &["cat", "head", "tail", "less", "more", "nl", "wc", "bat"];

const LIST: &[&str] = &["ls", "tree", "du", "exa", "eza"];

static WRITES: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r">>?\s*\S|\btee\b|\bsed\s+(-i|\s*-i\s+\S+)").unwrap()
});

pub fn summary_text(commands: &[String], active: bool) -> Text {
    // Upstream: counts by kind in KINDS order — "Read 2 files, ran 1 shell
    // command", or while one runs "Reading…, running ……".
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for c in commands {
        *counts.entry(command_kind(c)).or_insert(0) += 1;
    }
    let mut spans: Vec<Span> = Vec::new();
    let mut i = 0;
    for (kind, (doing, did, one, many)) in KINDS {
        let Some(&n) = counts.get(*kind) else { continue };
        let verb = if active { doing } else { did };
        let head = if i == 0 {
            format!("{verb} ")
        } else {
            let mut v: Vec<char> = verb.chars().collect();
            if let Some(f) = v.first_mut() {
                *f = f.to_lowercase().next().unwrap_or(*f);
            }
            format!(", {} ", v.iter().collect::<String>())
        };
        spans.push(Span::raw(head));
        spans.push(Span::styled(n.to_string(), Style::default().add_modifier(Modifier::BOLD)));
        spans.push(Span::raw(format!(" {}", if n == 1 { one } else { many })));
        i += 1;
    }
    if active {
        spans.push(Span::raw("…"));
    }
    Text::from(Line::from(spans))
}

pub fn plain_line(line: &str) -> String {
    let escapes = regex::Regex::new(r"\x1b\[[0-9;?<>=]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[()][A-Z0-9]").unwrap();
    escapes.replace_all(line, "").to_string()
}

pub fn paste_lines(data: &str) -> usize {
    data.lines().count()
}

pub const STOPPED: &str = "[stopped]";

pub fn bash_parts(result: &str) -> (String, bool, String) {
    // Upstream: the last line is the status tail ("[exit 1, 0.2s]") when it
    // starts with "["; ok = "[exit 0…", status joins the bracketed parts
    // after the exit code ("not run" when there is no tail).
    let (mut body, tail0) = match result.rfind('\n') {
        Some(i) => (&result[..i], &result[i + 1..]),
        None => ("", result),
    };
    let tail = if tail0.starts_with('[') {
        tail0
    } else {
        body = result;
        ""
    };
    let ok = tail.starts_with("[exit 0");
    let parts: Vec<&str> = if tail.is_empty() {
        vec!["not run"]
    } else {
        tail.trim_matches(|c| c == '[' || c == ']').split(", ").collect()
    };
    let status = if ok {
        parts[1.min(parts.len())..].join(" · ")
    } else {
        parts.join(" · ")
    };
    (body.to_string(), ok, status)
}

pub fn tail_lines(body: &str, limit: usize, hint: &str) -> Vec<String> {
    let lines: Vec<&str> = body.lines().collect();
    if lines.len() <= limit {
        return lines.iter().map(|s| s.to_string()).collect();
    }
    let mut out = vec!["...".to_string()];
    out.extend(lines[lines.len() - limit + 1..].iter().map(|s| s.to_string()));
    if !hint.is_empty() {
        out.push(hint.to_string());
    }
    out
}

pub fn said_item(_provider: &str, text: &str) -> Option<serde_json::Value> {
    Some(serde_json::json!({
        "role": "user",
        "content": [{"type": "input_text", "text": text}]
    }))
}

/// Character cell width: counts terminal cells (CJK/emoji wide as 2).
pub fn cwidth(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

/// Pad *text* with spaces to *width* terminal cells.
pub fn pad(text: &str, width: usize) -> String {
    let w = cwidth(text);
    if w >= width {
        return text.to_string();
    }
    text.to_string() + &" ".repeat(width - w)
}

/// Cut *text* to *width* terminal cells, ending with "…".
pub fn fit(text: &str, width: usize) -> String {
    if cwidth(text) <= width {
        return text.to_string()
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > width - 1 {
            break;
        }
        out.push(ch);
        used += w;
    }
    out + "…"
}

/// Get characters in cells start..end (end excluded).
pub fn cells(text: &str, start: usize, end: usize) -> String {
    let mut out = String::new();
    let mut col = 0;
    for ch in text.chars() {
        if start <= col && col < end {
            out.push(ch);
        }
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        col += w;
    }
    out
}

/// Highlight cells start..end in fragments with *mark* style.
pub fn highlight(frags: &[(String, String)], start: usize, end: usize, mark: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut col = 0;
    for (st, text) in frags {
        for ch in text.chars() {
            let style = if start <= col && col < end { format!("{}{}", st, mark) } else { st.clone() };
            out.push((style, ch.to_string()));
            let w = UnicodeWidthChar::width(ch).unwrap_or(0);
            col += w;
        }
    }
    out
}

/// Wrap *text* into lines of at most *width* cells, broken at spaces.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in text.split(' ') {
        let mut word = word.to_string();
        while cwidth(&word) > width {
            let mut room = width.saturating_sub(cwidth(&line));
            if !line.is_empty() {
                room = room.saturating_sub(1);
            }
            let head = if room > 0 { cells(&word, 0, room) } else { String::new() };
            let n_head = head.chars().count();
            if !line.is_empty() && !head.is_empty() {
                lines.push(format!("{} {}", line, head));
            } else if !line.is_empty() {
                lines.push(line.clone());
            } else if !head.is_empty() {
                lines.push(head.clone());
            }
            line = String::new();
            word = word[n_head..].to_string();
        }
        if !line.is_empty() && cwidth(&line) + 1 + cwidth(&word) > width {
            lines.push(line.clone());
            line = word.clone();
        } else if !line.is_empty() {
            line = format!("{} {}", line, word);
        } else {
            line = word;
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

/// Return a human-readable string approximating how long ago *ts* was (seconds since epoch).
/// Return a human-readable string approximating how long ago *ts* was (seconds since epoch).
pub fn ago(ts: f64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    let s = (now - ts).max(0.0) as u64;
    if s < 60 {
        return "just now".to_string();
    }
    if s < 3600 {
        return format!("{}m ago", s / 60);
    }
    if s < 86400 {
        return format!("{}h ago", s / 3600);
    }
    if s < 2 * 86400 {
        return "yesterday".to_string();
    }
    let days = s / 86400;
    if s < 30 * 86400 {
        format!("{}d ago", days)
    } else {
        // Very old: format the actual date of the timestamp
        format!("{}d ago", days)
    }
}

/// Return a human-readable duration string from seconds.
pub fn duration(seconds: f64) -> String {
    let s = seconds as u64;
    if s < 60 {
        return format!("{}s", s);
    }
    if s < 3600 {
        return format!("{}m {:02}s", s / 60, s % 60);
    }
    let h = s / 3600;
    let m = (s % 3600) / 60;
    format!("{}h {:02}m", h, m)
}

/// Color theme palettes (upstream FreeHand `style.PALETTES`, now in `crate::style`).
pub use crate::style::PALETTES;

/// A run of shell commands is summed up by kind: what it searched, read and listed, and what else it ran.
pub const KINDS: &[(&str, (&str, &str, &str, &str))] = &[
    ("search", ("Searching for", "Searched for", "pattern", "patterns")),
    ("read", ("Reading", "Read", "file", "files")),
    ("list", ("Listing", "Listed", "directory", "directories")),
    ("run", ("Running", "Ran", "shell command", "shell commands")),
];

/// A renderable built when it is drawn, at the width it is drawn at.
pub struct Deferred {
    pub build: Box<dyn Fn() -> String + Send>,
    pub redraw: Option<Box<dyn Fn() + Send>>,
    pub tag: String,
}

impl Deferred {
    pub fn bind(&mut self, redraw: Box<dyn Fn() + Send>) {
        self.redraw = Some(redraw);
    }

    pub fn changed(&mut self) {
        if let Some(redraw) = self.redraw.as_mut() {
            redraw();
        }
    }
}

/// A struct holding a list of shell commands between two other things.
pub struct Commands {
    pub calls: Vec<serde_json::Value>,
    pub done: bool,
    pub block: Option<Deferred>,
    pub printed: bool,
}

impl Commands {
    pub fn new() -> Self {
        Self {
            calls: Vec::new(),
            done: false,
            block: None,
            printed: false,
        }
    }
}

/// A shell command entry: command, result (None while running).
#[derive(Clone)]
pub struct CommandEntry {
    pub command: String,
    pub result: Option<String>,
}

// ---- Renderer (ui.py) ---------------------------------------------------------------- //
// The plain-text core of upstream `Renderer`: the same state machine and line
// shapes, but lines are collected as plain strings instead of rich `Text`
// (no styles, no Deferred/gutter wrapping, no Markdown rendering — reply
// text is shown as-is). Spinner/theme painting is left to callers.

pub const DOT: &str = "●";
pub const PIPE: &str = " │";
pub const BRANCH: &str = " ├─ ";
pub const CLOSE: &str = " ╰─ ";
pub const FAILED_LINES: usize = 8;
pub const FAILED_SHOWN: usize = 3;

static TITLE_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?s)^\s*\*\*(.+?)\*\*\s*").unwrap());

fn rv_str<'a>(data: &'a serde_json::Map<String, serde_json::Value>, key: &str) -> &'a str {
    data.get(key).and_then(|v| v.as_str()).unwrap_or("")
}

fn rv_f64(data: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<f64> {
    match data.get(key) {
        Some(serde_json::Value::Number(n)) => n.as_f64(),
        Some(serde_json::Value::String(s)) => s.parse().ok(),
        _ => None,
    }
}

/// Shows what the agent does, as plain lines (see module note above).
pub struct Renderer {
    pub live: bool,
    /// Flush each completed streamed line as it arrives (the interactive display), without the
    /// rest of the `live` formatting differences.
    pub live_lines: bool,
    /// A blank streamed line ended the paragraph: the next live line takes the separator.
    reply_break: bool,
    pub width: usize,
    pub height: usize,
    pub workdir: std::path::PathBuf,
    pub open: Option<String>,
    pub partial: String,
    pub md: Vec<String>,
    pub fence: bool,
    pub in_reply: bool,
    pub thinking: String,
    pub summary: String,
    pub summary_shown: usize,
    pub printed: bool,
    pub in_turn: bool,
    pub last_kind: Option<String>,
    pub phase: Option<String>,
    pub phase_t0: f64,
    pub tool: Option<(String, serde_json::Map<String, serde_json::Value>)>,
    pub title: Option<String>,
    pub last_output: Option<(String, String)>,
    pub group: Option<Commands>,
    pub expanded: bool,
    pub stream_chars: usize,
    pub retrying: Option<String>,
    pub retry_until: f64,
    pub heard: bool,
    pub server: String,
    pub tool_file: Option<String>,
    tail_key: Option<(String, u64, i64)>,
    tail_cache: Vec<String>,
    call_state: Option<(bool, Option<String>, bool, usize)>,
    out: Vec<String>,
}

impl Renderer {
    pub fn new(width: usize, height: usize, live: bool, thinking: &str, workdir: &Path) -> Self {
        Self {
            live,
            live_lines: false,
            reply_break: false,
            width,
            height,
            workdir: workdir.to_path_buf(),
            open: None,
            partial: String::new(),
            md: Vec::new(),
            fence: false,
            in_reply: false,
            thinking: if ["titles", "full", "off"].contains(&thinking) {
                thinking.to_string()
            } else {
                "titles".to_string()
            },
            summary: String::new(),
            summary_shown: 0,
            printed: false,
            in_turn: false,
            last_kind: None,
            phase: None,
            phase_t0: 0.0,
            tool: None,
            title: None,
            last_output: None,
            group: None,
            expanded: false,
            stream_chars: 0,
            retrying: None,
            retry_until: 0.0,
            heard: false,
            server: "the server".to_string(),
            tool_file: None,
            tail_key: None,
            tail_cache: Vec::new(),
            call_state: None,
            out: Vec::new(),
        }
    }

    /// Drains the lines produced since the last take.
    pub fn take_lines(&mut self) -> Vec<String> {
        std::mem::take(&mut self.out)
    }

    fn push(&mut self, line: String) {
        self.out.push(line);
    }

    fn gutter_lines(&mut self, text: &str, first: &str, rest: &str) {
        for (i, line) in text.split('\n').enumerate() {
            self.push(format!("{}{line}", if i == 0 { first } else { rest }));
        }
    }

    pub fn doing(&self, now: f64) -> String {
        if let Some((name, _)) = &self.tool {
            if name == "bash" {
                return "Running".to_string();
            }
        }
        if let Some(retrying) = &self.retrying {
            let left = (self.retry_until - now).ceil() as i64;
            return if left > 0 {
                format!("Retrying in {left}s · {retrying}")
            } else {
                format!("Retrying now · {retrying}")
            };
        }
        if self.phase.as_deref() == Some("thinking")
            && !self.heard
            && now - self.phase_t0 > WAIT_NOTE_S
        {
            return format!("Waiting for {} to answer", self.server);
        }
        if let Some(title) = &self.title {
            return title.clone();
        }
        match self.phase.as_deref() {
            Some("writing") => "Writing".to_string(),
            _ => "Thinking".to_string(),
        }
    }

    pub fn live_tail(&mut self, limit: usize, now: f64) -> Vec<String> {
        let Some(path) = self.tool_file.clone() else { return Vec::new() };
        if limit == 0 {
            return Vec::new();
        }
        let Ok(st) = std::fs::metadata(&path) else { return Vec::new() };
        let key = (path.clone(), st.len(), (now * 5.0) as i64);
        if self.tail_key.as_ref() != Some(&key) {
            use std::io::{Read, Seek, SeekFrom};
            let mut text = String::new();
            if let Ok(mut f) = std::fs::File::open(&path) {
                let _ = f.seek(SeekFrom::Start(st.len().saturating_sub(16384)));
                let mut buf = Vec::new();
                if f.read_to_end(&mut buf).is_ok() {
                    text = String::from_utf8_lossy(&buf).into_owned();
                }
            }
            if st.len() <= 16384 {
                if let Some((_, args)) = &self.tool {
                    let prefix = format!("$ {}\n", rv_str(args, "command"));
                    if let Some(rest) = text.strip_prefix(&prefix) {
                        text = rest.to_string();
                    }
                }
            }
            let flat = text.replace("\r\n", "\n");
            let trimmed = flat.trim_end_matches('\n');
            self.tail_cache = if text.trim().is_empty() {
                Vec::new()
            } else {
                trimmed
                    .lines()
                    .map(|l| l.rsplit('\r').next().unwrap_or("").to_string())
                    .filter(|l| !l.trim().is_empty())
                    .collect()
            };
            self.tail_key = Some(key);
        }
        let from = self.tail_cache.len().saturating_sub(limit);
        self.tail_cache[from..].to_vec()
    }

    pub fn output_so_far(&self) -> String {
        let Some(path) = &self.tool_file else { return String::new() };
        let text = match std::fs::read(path) {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(_) => return String::new(),
        };
        if text.starts_with("$ ") {
            match text.find('\n') {
                Some(i) => text[i + 1..].to_string(),
                None => text,
            }
        } else {
            text
        }
    }

    pub fn fit(&self, text: &str, margin: usize) -> String {
        fit(text, self.width.saturating_sub(margin).max(20))
    }

    pub fn rel(&self, path: &str) -> String {
        let p = Path::new(path);
        if p.is_absolute() {
            if let Ok(r) = p.strip_prefix(&self.workdir) {
                return r.to_string_lossy().into_owned();
            }
        }
        path.to_string()
    }

    fn elbow_lines(&self, lines: &[String], indent: &str) -> Vec<String> {
        lines
            .iter()
            .map(|l| format!("{}{}", indent, self.fit(l, INDENT.chars().count() + 1)))
            .collect()
    }

    pub fn end_group(&mut self) {
        let Some(mut g) = self.group.take() else { return };
        g.done = true;
        let lines = self.group_text(&g);
        self.out.extend(lines);
    }

    pub fn gap(&mut self, kind: &str, aside: bool) {
        let group_running = self.group.as_ref().is_some_and(|g| {
            g.calls
                .iter()
                .any(|c| c.get("result").is_none_or(|r| r.is_null()))
        });
        if !(aside && group_running) {
            self.end_group();
        }
        if kind != "reply" {
            self.in_reply = false;
        }
        if self.printed {
            self.push(if self.in_turn {
                PIPE.to_string()
            } else {
                String::new()
            });
        }
        self.printed = true;
        self.last_kind = Some(kind.to_string());
    }

    pub fn lead_str(&self) -> String {
        if self.in_turn {
            format!("{PIPE}  ")
        } else {
            "  ".to_string()
        }
    }

    fn threaded(&mut self, text: &str, lead: &str) {
        self.gutter_lines(text, lead, lead);
    }

    pub fn close_turn(&mut self, text: &str) {
        self.close_line();
        self.gap("done", false);
        self.gutter_lines(text, CLOSE, &format!("{PIPE}  "));
        self.in_turn = false;
    }

    pub fn close_line(&mut self) {
        if let Some(kind) = self.open.take() {
            if !self.partial.is_empty() {
                let line = std::mem::take(&mut self.partial);
                self.emit(&line, &kind);
            }
            self.partial.clear();
        }
        self.flush_md();
    }

    pub fn flush_md(&mut self) {
        if self.md.is_empty() {
            return;
        }
        let text = self.md.join("\n");
        self.md.clear();
        self.fence = false;
        self.reply(&text, "");
    }

    /// Live display: a completed streamed line goes out now (upstream writes deltas straight to
    /// the log) instead of waiting for the paragraph to end; continuation lines of the reply
    /// carry the gutter without the blank separator `reply` puts between paragraphs.
    pub fn flush_md_live(&mut self) {
        if self.md.is_empty() {
            return;
        }
        let text = self.md.join("\n");
        self.md.clear();
        self.fence = false;
        if self.in_reply {
            if self.reply_break {
                self.push(PIPE.to_string());
            }
            self.reply_break = false;
            let rest = format!("{PIPE}  ");
            self.gutter_lines(&text, &rest, &rest);
            self.last_kind = Some("reply".to_string());
        } else {
            self.reply(&text, "");
        }
    }

    pub fn reply(&mut self, text: &str, mark_style: &str) {
        self.reply_break = false;
        let rest = format!("{PIPE}  ");
        let mark = if self.in_reply {
            self.push(PIPE.to_string());
            rest.clone()
        } else {
            self.gap("reply", false);
            self.in_reply = true;
            if mark_style.is_empty() {
                BRANCH.to_string()
            } else {
                format!("{BRANCH}✓ ")
            }
        };
        self.gutter_lines(text, &mark, &rest);
        self.last_kind = Some("reply".to_string());
    }

    pub fn write(&mut self, text: &str, kind: &str) {
        if self.open.as_deref() != Some(kind) {
            self.close_line();
            self.open = Some(kind.to_string());
        }
        if kind == "text" {
            self.phase = Some("writing".to_string());
        }
        self.partial.push_str(text);
        while let Some(i) = self.partial.find('\n') {
            let line: String = self.partial.drain(..=i).collect();
            let line = line.trim_end_matches('\n').to_string();
            self.emit(&line, kind);
        }
    }

    pub fn emit(&mut self, line: &str, kind: &str) {
        if kind == "reasoning" {
            self.flush_md();
            if !line.trim().is_empty() {
                let lead = format!("{PIPE} ");
                self.threaded(line, &lead);
            }
            return;
        }
        let stripped = line.trim();
        if stripped.starts_with("```") || stripped.starts_with("~~~") {
            self.md.push(line.to_string());
            self.fence = !self.fence;
            if !self.fence {
                self.flush_md();
            }
        } else if self.fence {
            self.md.push(line.to_string());
        } else if stripped.is_empty() {
            self.flush_md();
            if self.in_reply {
                self.reply_break = true;
            }
        } else {
            self.md.push(line.to_string());
            if self.live || self.live_lines {
                self.flush_md_live();
            }
        }
    }

    pub fn retry(&mut self, data: &serde_json::Map<String, serde_json::Value>, fallback: bool) {
        let streamed = !self.partial.is_empty() || !self.md.is_empty() || self.open.is_some();
        self.partial.clear();
        self.open = None;
        self.md.clear();
        self.reply_break = false;
        self.fence = false;
        self.summary.clear();
        self.summary_shown = 0;
        self.title = None;
        if let Some((printed, last_kind, in_reply, stream_chars)) = self.call_state.take() {
            self.printed = printed;
            self.last_kind = last_kind;
            self.in_reply = in_reply;
            self.stream_chars = stream_chars;
        }
        let reason = rv_str(data, "reason").to_string();
        let status_num = data.get("status").and_then(|v| v.as_i64());
        let status = if data.get("status").is_some_and(|v| !v.is_null()) {
            match status_num {
                Some(n) => format!("HTTP {n}"),
                None => format!("HTTP {}", rv_str(data, "status")),
            }
        } else if reason.contains("cut") {
            "connection cut".to_string()
        } else if reason.contains("refused") {
            "connection refused".to_string()
        } else if reason.contains("answer") || reason.contains("reach") {
            "no answer".to_string()
        } else if reason.is_empty() {
            "failed".to_string()
        } else {
            reason.clone()
        };
        let mut detail = rv_str(data, "detail").to_string();
        if reason.contains("refused") && data.get("status").is_none_or(|v| v.is_null()) {
            detail = format!("is the server running at {}?", self.server);
        }
        let mut retrying = if detail.is_empty() {
            status
        } else {
            format!("{status}: {detail}")
        };
        let attempt = data.get("attempt").and_then(|v| v.as_i64()).unwrap_or(1);
        let maximum = data.get("max_retries").and_then(|v| v.as_i64());
        if data.get("waiting_for_network").is_some_and(|v| v.as_bool().unwrap_or(false)) {
            retrying = format!("Waiting for network · {retrying}");
        }
        if !fallback {
            let layer = rv_str(data, "layer");
            let layer = if layer.is_empty() { "stream" } else { layer };
            retrying += &match maximum {
                Some(m) => format!(" · {layer} retry {attempt}/{m}"),
                None => format!(" · attempt {}", attempt + 1),
            };
        }
        self.retry_until = rv_f64(data, "retry_at")
            .unwrap_or_else(|| now_secs() + rv_f64(data, "wait_s").unwrap_or(0.0));
        self.retrying = Some(retrying.clone());
        if fallback {
            self.notice(&retrying);
        } else if !self.live {
            let said_detail = rv_str(data, "detail");
            let said = if said_detail.is_empty() {
                String::new()
            } else {
                format!(": {said_detail}")
            };
            let count = match maximum {
                Some(m) => format!("retry {attempt}/{m}"),
                None => format!("attempt {}", attempt + 1),
            };
            let wait_s = rv_f64(data, "wait_s").unwrap_or(0.0);
            self.notice(&format!("⚠ {reason}{said}; retrying in {wait_s:.1}s ({count})"));
        }
        if streamed {
            self.notice("The reply was cut off; it starts again below.");
        }
    }

    pub fn find_title(&mut self, final_: bool) {
        if self.title.is_some() {
            return;
        }
        if let Some(m) = TITLE_RE.find(&self.summary) {
            // group 1 via captures
            if let Some(caps) = TITLE_RE.captures(&self.summary) {
                self.title = Some(caps[1].trim().to_string());
                self.summary_shown = m.end();
                return;
            }
        }
        if final_ && !self.summary.trim().is_empty() {
            let stripped = self.summary.trim();
            let first = stripped.lines().next().unwrap_or("");
            let shown = self.summary.find(first).unwrap_or(0) + first.len();
            self.title = Some(first.chars().take(100).collect());
            self.summary_shown = shown;
        }
    }

    pub fn settle(&mut self, finished: bool) {
        self.find_title(true);
        let title = self.title.take();
        let body = self.summary.get(self.summary_shown..).unwrap_or("").trim().to_string();
        self.summary.clear();
        self.summary_shown = 0;
        let Some(title) = title else { return };
        if self.thinking == "off" || (self.live && self.thinking != "full") {
            return;
        }
        self.close_line();
        self.gap("reasoning", false);
        self.push(format!(
            " ◇ {}",
            if finished { past_tense(&title) } else { title }
        ));
        if self.thinking == "full" {
            let lead = format!("{PIPE} ");
            for line in body.lines() {
                if !line.trim().is_empty() {
                    self.threaded(line, &lead);
                }
            }
        }
    }

    pub fn user(&mut self, text: &str, attachments: &[String]) {
        self.close_line();
        self.gap("user", false);
        let mut lines: Vec<String> = if text.is_empty() {
            vec![String::new()]
        } else {
            text.lines().map(|s| s.to_string()).collect()
        };
        if lines.len() > 12 {
            let more = lines.len() - 9;
            let mut kept: Vec<String> = lines[..6].to_vec();
            kept.push(format!("… {more} more lines"));
            kept.extend(lines[lines.len() - 3..].iter().cloned());
            lines = kept;
        }
        let mut body = lines.join("\n");
        for label in attachments {
            body.push_str(&format!("\n⎿  {label}"));
        }
        self.gutter_lines(&body, " › ", "   ");
        self.in_turn = true;
    }

    pub fn command(&mut self, text: &str) {
        self.close_line();
        self.gap("command", true);
        self.gutter_lines(text, " › ", "   ");
    }

    pub fn shell(&mut self, command: &str, rc: i64, output: &str) {
        self.gap("shell", false);
        let head = format!(" ! {command}");
        self.push(head.clone());
        let indent = if self.in_turn {
            INDENT.to_string()
        } else {
            " ".repeat(INDENT.chars().count())
        };
        let keep = if self.live {
            self.height.saturating_sub(12).max(20)
        } else {
            40
        };
        let status = if rc == 0 { String::new() } else { format!("exit {rc}") };
        self.output_lines(output, &status, &indent, keep);
        self.last_output = Some((head, output.to_string()));
    }

    pub fn info(&mut self, text: &str, kind: &str) {
        self.close_line();
        let lead = self.lead_str();
        self.threaded(text, &lead);
        self.printed = true;
        self.last_kind = Some(kind.to_string());
    }

    pub fn notice(&mut self, text: &str) {
        self.close_line();
        self.gap("notice", true);
        let lead = self.lead_str();
        self.threaded(text, &lead);
    }

    pub fn interrupted(&mut self) {
        if let Some(g) = &mut self.group {
            let last_none = g
                .calls
                .last()
                .is_some_and(|c| c.get("result").is_none_or(|r| r.is_null()));
            if last_none {
                let last = g.calls.len() - 1;
                g.calls[last]["result"] = serde_json::Value::String(STOPPED.to_string());
            }
        }
        self.settle(false);
        self.close_turn("Interrupted · tell the model what to do instead");
    }

    pub fn header_parts(
        &self,
        name: &str,
        args: &serde_json::Map<String, serde_json::Value>,
        room: i64,
    ) -> Vec<(String, String)> {
        if name == "bash" {
            let cmd = rv_str(args, "command");
            let mut lines: Vec<&str> = cmd.trim().lines().collect();
            if lines.is_empty() {
                lines.push("");
            }
            let mut notes: Vec<(String, String)> = Vec::new();
            if lines.len() > 1 {
                notes.push((
                    "dim".to_string(),
                    format!(" +{} line{}", lines.len() - 1, if lines.len() > 2 { "s" } else { "" }),
                ));
            }
            if let Some(t) = rv_f64(args, "timeout_s") {
                if t != 0.0 {
                    notes.push(("dim".to_string(), format!(" · timeout {}", duration(t))));
                }
            }
            let notes_len: i64 = notes
                .iter()
                .map(|(_, t)| t.chars().count() as i64)
                .sum::<i64>()
                + 2;
            let mut out = vec![("shell".to_string(), "$ ".to_string())];
            out.push((
                String::new(),
                fit(lines[0], (room - notes_len).max(12) as usize),
            ));
            out.extend(notes);
            return out;
        }
        let shown = fit(
            &serde_json::Value::Object(args.clone()).to_string(),
            (room - name.chars().count() as i64 - 2).max(12) as usize,
        );
        vec![
            ("bold".to_string(), name.to_string()),
            (String::new(), format!("({shown})")),
        ]
    }

    pub fn header(
        &self,
        name: &str,
        args: &serde_json::Map<String, serde_json::Value>,
        meta: Option<&str>,
        parts: Option<Vec<(String, String)>>,
        lead: &str,
    ) -> String {
        let edge = (self.width.min(110) as i64) - 1;
        let room = edge
            - lead.chars().count() as i64
            - meta.map(|m| cwidth(m) as i64 + 2).unwrap_or(0);
        let pieces = parts.unwrap_or_else(|| self.header_parts(name, args, room));
        let mut text = lead.to_string();
        for (_, piece) in &pieces {
            text.push_str(piece);
        }
        if let Some(meta) = meta {
            let pad = (edge - cwidth(&text) as i64 - cwidth(meta) as i64).max(2);
            text.push_str(&" ".repeat(pad as usize));
            text.push_str(meta);
        }
        text
    }

    pub fn tool_start(&mut self, name: &str, args: serde_json::Map<String, serde_json::Value>) {
        self.close_line();
        self.tool = Some((name.to_string(), args.clone()));
        self.phase = Some("tool".to_string());
        self.phase_t0 = now_secs();
        if self.live && name == "bash" {
            if self.group.is_none() {
                self.gap("tool", false);
                self.group = Some(Commands::new());
            }
            if let Some(g) = &mut self.group {
                g.calls.push(serde_json::json!({
                    "command": rv_str(&args, "command"),
                    "args": args,
                    "result": null,
                }));
            }
            return;
        }
        if self.live {
            return;
        }
        self.gap("tool", false);
        let head = self.header(name, &args, None, None, BRANCH);
        self.push(head);
    }

    pub fn tool_end(
        &mut self,
        name: &str,
        args: &serde_json::Map<String, serde_json::Value>,
        result: &str,
    ) {
        self.tool = None;
        self.phase = Some("thinking".to_string());
        self.phase_t0 = now_secs();
        self.tool_file = None;
        self.heard = true;
        if name == "bash" && self.live && self.group.is_some() {
            let (body, ok, status) = bash_parts(result);
            let _ = (body, ok);
            let head = self.header(name, args, Some(&status), None, BRANCH);
            self.last_output = Some((head, result.to_string()));
            if let Some(g) = &mut self.group {
                if let Some(c) = g
                    .calls
                    .iter_mut()
                    .find(|c| c.get("result").is_none_or(|r| r.is_null()))
                {
                    c["result"] = serde_json::Value::String(result.to_string());
                }
            }
            return;
        }
        if name == "bash" {
            let (body, ok, status) = bash_parts(result);
            let head = self.header(name, args, Some(&status), None, BRANCH);
            self.last_output = Some((head, result.to_string()));
            if self.live {
                self.gap("tool", false);
                self.push(self.header(name, args, Some(&status), None, BRANCH));
            }
            let st = if self.live || ok { "" } else { &status };
            self.output_lines(&body, st, INDENT, 6);
            return;
        }
        let lines: Vec<String> = result.lines().take(3).map(|s| s.to_string()).collect();
        self.result_lines(name, args, false, &lines);
    }

    fn result_lines(
        &mut self,
        name: &str,
        args: &serde_json::Map<String, serde_json::Value>,
        ok: bool,
        lines: &[String],
    ) {
        if self.live {
            self.gap("tool", false);
            let meta = if ok { None } else { Some("failed") };
            let head = self.header(name, args, meta, None, BRANCH);
            self.push(head);
        }
        let elbow = self.elbow_lines(lines, INDENT);
        self.out.extend(elbow);
    }

    pub fn output_lines(&mut self, body: &str, status: &str, indent: &str, keep: usize) {
        let mut lines: Vec<String> = body.trim_end_matches('\n').lines().map(|s| s.to_string()).collect();
        if body.is_empty() {
            lines.clear();
        }
        if lines.len() > keep {
            let head = keep / 2;
            let tail = keep - head - 1;
            let more = format!(
                "… +{} lines{}",
                lines.len() - head - tail,
                if self.live { " (ctrl+o for all of it)" } else { "" }
            );
            let mut kept: Vec<String> = lines[..head].to_vec();
            kept.push(more);
            kept.extend(lines[lines.len() - tail..].iter().cloned());
            lines = kept;
        }
        if lines.is_empty() {
            lines = vec!["(no output)".to_string()];
        }
        let elbow = self.elbow_lines(&lines, indent);
        self.out.extend(elbow);
        if !status.is_empty() {
            self.push(format!("{indent}{status}"));
        }
    }

    pub fn expand_last(&mut self) {
        let Some((head, text)) = self.last_output.clone() else { return };
        self.close_line();
        self.gap("expand", false);
        self.push(head);
        let lines: Vec<String> = {
            let t = text.trim_end_matches('\n');
            if t.is_empty() {
                vec![String::new()]
            } else {
                t.lines().map(|s| s.to_string()).collect()
            }
        };
        let elbow = self.elbow_lines(&lines, INDENT);
        self.out.extend(elbow);
    }

    fn text_plain(t: &Text) -> String {
        t.lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn group_text(&self, g: &Commands) -> Vec<String> {
        if self.expanded {
            return self.group_detail(g);
        }
        let commands: Vec<String> = g
            .calls
            .iter()
            .map(|c| rv_str(c.as_object().unwrap(), "command").to_string())
            .collect();
        let running = g.calls.last().is_some_and(|c| {
            c.get("result").is_none_or(|r| r.is_null())
        });
        let mut line = Self::text_plain(&summary_text(&commands, running));
        let is_stopped = |c: &serde_json::Value| {
            c.get("result").and_then(|r| r.as_str()) == Some(STOPPED)
        };
        let failed: Vec<&serde_json::Value> = g
            .calls
            .iter()
            .filter(|c| {
                let r = c.get("result").and_then(|v| v.as_str());
                r.is_some() && r != Some(STOPPED) && !bash_parts(r.unwrap()).1
            })
            .collect();
        if !failed.is_empty() {
            line.push_str(&format!(" · {} failed", failed.len()));
        }
        if g.calls.iter().any(is_stopped) {
            line.push_str(" · stopped");
        }
        let mut out = vec![format!("{BRANCH}{line}")];
        for c in failed.iter().take(FAILED_SHOWN) {
            out.extend(self.failure(c));
        }
        if failed.len() > FAILED_SHOWN {
            let mut more = format!("… and {} more failed", failed.len() - FAILED_SHOWN);
            if self.live {
                more.push_str(" (ctrl+o for every command)");
            }
            let lead = format!("{PIPE}    ");
            out.push(format!("{lead}{more}"));
        }
        out
    }

    pub fn failure(&self, c: &serde_json::Value) -> Vec<String> {
        let obj = c.as_object().unwrap();
        let args = obj
            .get("args")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        let result = rv_str(obj, "result");
        let (body, _, status) = bash_parts(result);
        let lead = format!("{PIPE}    ");
        let head = self.header("bash", &args, Some(&status), None, &lead);
        let mut out = vec![head];
        let hint = if !self.live {
            ""
        } else if self.width >= 56 {
            " (ctrl+o for all of it)"
        } else {
            " (ctrl+o)"
        };
        for line in tail_lines(&body, FAILED_LINES, hint) {
            out.push(format!("{PIPE}      {}", self.fit(&line, 9)));
        }
        out
    }

    pub fn group_detail(&self, g: &Commands) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for (i, c) in g.calls.iter().enumerate() {
            let obj = c.as_object().unwrap();
            let args = obj
                .get("args")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            if i > 0 {
                out.push(PIPE.to_string());
            }
            let result_str = obj.get("result").and_then(|v| v.as_str());
            let (body, _ok) = if result_str.is_none() {
                let running = g.calls.last().is_some_and(|x| x == c);
                out.push(self.header("bash", &args, Some("running"), None, BRANCH));
                (
                    if running { self.output_so_far() } else { String::new() },
                    true,
                )
            } else {
                let (b, ok, status) = bash_parts(result_str.unwrap());
                out.push(self.header("bash", &args, Some(&status), None, BRANCH));
                (b, ok)
            };
            let cmd = rv_str(&args, "command").to_string();
            for line in cmd.trim().lines().skip(1) {
                out.push(format!("{PIPE}  {}", self.fit(&format!("  {}", crate::tui::expand_tabs(line, 4)), 5)));
            }
            if result_str.is_none() && body.trim().is_empty() {
                continue;
            }
            let mut lines: Vec<String> = if body.trim_end_matches('\n').is_empty() {
                Vec::new()
            } else {
                body.trim_end_matches('\n').lines().map(|s| s.to_string()).collect()
            };
            if lines.is_empty() {
                lines = vec!["(no output)".to_string()];
            }
            if lines.len() > 500 {
                let extra = lines.len() - 500;
                lines.truncate(500);
                lines.push(format!("… +{extra} lines"));
            }
            out.extend(self.elbow_lines(&lines, INDENT));
        }
        out
    }

    pub fn context_edit(&mut self, data: &serde_json::Map<String, serde_json::Value>) {
        self.close_line();
        self.gap("edit", false);
        let who = if rv_str(data, "when") == "between turns" {
            "You edited the context"
        } else {
            "The model edited its own context"
        };
        let v = serde_json::Value::Object(data.clone());
        self.push(format!(" ◆ {who} · {}", edit_note(&v)));
    }

    pub fn images_viewed(&mut self, data: &serde_json::Map<String, serde_json::Value>) {
        self.close_line();
        self.gap("tool", false);
        let t0 = data.get("tokens_before").and_then(|v| v.as_i64()).unwrap_or(0);
        let meta = match data.get("tokens_after_est").and_then(|v| v.as_i64()) {
            Some(t1) if t0 != 0 => Some(format!(
                "≈{}{} tokens",
                if t1 >= t0 { "+" } else { "-" },
                kfmt((t1 - t0).unsigned_abs() as f64)
            )),
            _ => None,
        };
        let viewed = data
            .get("viewed")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let parts = vec![
            ("accent".to_string(), "◉ ".to_string()),
            (String::new(), format!("Viewed {}", viewed_note(&viewed))),
        ];
        let empty = serde_json::Map::new();
        self.push(self.header("view_image", &empty, meta.as_deref(), Some(parts), BRANCH));
    }

    pub fn cut_note(&mut self) {
        let lead = format!("{PIPE}  ");
        self.threaded(
            "… the rest of this reply was not kept in the log (sessions before this version cut long replies)",
            &lead,
        );
    }

    pub fn replay(&mut self, entry: &serde_json::Map<String, serde_json::Value>) {
        let k = rv_str(entry, "kind").to_string();
        match k.as_str() {
            "user" => {
                let n = entry.get("images").and_then(|v| v.as_i64()).unwrap_or(0);
                let atts = if n > 0 {
                    vec![format!("{n} image{}", if n != 1 { "s" } else { "" })]
                } else {
                    Vec::new()
                };
                self.user(rv_str(entry, "text"), &atts);
            }
            "assistant" => {
                self.close_line();
                self.in_reply = false;
                let text = format!("{}\n", rv_str(entry, "text"));
                self.write(&text, "text");
                self.close_line();
                if entry.get("partial").is_some_and(|v| v.as_bool().unwrap_or(false)) {
                    self.cut_note();
                }
            }
            "finish" => {
                self.in_reply = false;
                let summary = rv_str(entry, "summary");
                if !summary.trim().is_empty() {
                    self.reply(summary, "ok");
                }
                if entry.get("partial").is_some_and(|v| v.as_bool().unwrap_or(false)) {
                    self.cut_note();
                }
            }
            "edit" => {
                let mut data: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();
                data.insert("when".into(), serde_json::Value::String(if entry.get("you").is_some_and(|v| v.as_bool().unwrap_or(false)) { "between turns" } else { "" }.into()));
                for key in ["before", "after", "tokens_before", "tokens_after_est", "images_before", "images_after", "viewed"] {
                    data.insert(key.into(), entry.get(key).cloned().unwrap_or(serde_json::Value::Null));
                }
                let viewed = data.get("viewed").is_some_and(|v| v.as_array().is_some_and(|a| !a.is_empty()));
                if viewed {
                    self.images_viewed(&data);
                } else {
                    self.context_edit(&data);
                }
            }
            "compaction" | "compaction_failed" => {
                let v = serde_json::Value::Object(entry.clone());
                let note = compaction_note(&v);
                self.notice(&note);
            }
            "interrupt" => self.interrupted(),
            "turn_end" => {
                let status = entry.get("status").and_then(|v| v.as_str()).unwrap_or("");
                if !["", "replied", "done"].contains(&status) {
                    let text = format!("{status}: {}", rv_str(entry, "summary"))
                        .trim_end_matches(": ")
                        .trim_end_matches(':')
                        .trim_end()
                        .to_string();
                    self.close_turn(&text);
                }
            }
            "bash" => {
                let args = entry.get("args").and_then(|v| v.as_object()).cloned().unwrap_or_default();
                let truncated = args.contains_key("_truncated");
                let stopped = entry.get("stopped").is_some_and(|v| v.as_bool().unwrap_or(false));
                let result = entry.get("result").cloned().unwrap_or(serde_json::Value::Null);
                if stopped && result.is_null() && !truncated {
                    self.tool_start("bash", args.clone());
                    self.tool_end("bash", &args, STOPPED);
                } else if result.is_object() && !truncated {
                    let tail = if result.get("killed").is_some_and(|v| v.as_bool().unwrap_or(false)) {
                        let dur = result.get("duration_s").map(crate::export::py_str_value).unwrap_or_default();
                        format!("[killed after {dur}s timeout]")
                    } else {
                        let code = result.get("exit_code").and_then(|v| v.as_i64()).unwrap_or(0);
                        let dur = result.get("duration_s").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        format!("[exit {code}, {dur:.1}s]")
                    };
                    let out = crate::export::bash_output(&serde_json::Value::Object(entry.clone()));
                    self.tool_start("bash", args.clone());
                    self.tool_end("bash", &args, &format!("{}\n{tail}", out.trim_end_matches('\n')));
                } else if !truncated {
                    self.gap("tool", false);
                    let r = result.as_object().cloned().unwrap_or_default();
                    let ok = rv_obj_ok(&r);
                    let meta = if ok && !r.is_empty() { None } else { Some("failed") };
                    self.push(self.header("bash", &args, meta, None, BRANCH));
                }
            }
            "apply_patch" | "view_image" => {
                let args_obj = entry.get("args").and_then(|v| v.as_object()).cloned().unwrap_or_default();
                let truncated = args_obj.contains_key("_truncated");
                let r = entry
                    .get("result")
                    .and_then(|v| v.as_object())
                    .cloned()
                    .unwrap_or_default();
                let ok = r.get("ok").is_none_or(|v| !v.as_bool().unwrap_or(true) == false);
                let args = if truncated {
                    let mut m = serde_json::Map::new();
                    m.insert("command".into(), args_obj.get("_truncated").cloned().unwrap_or(serde_json::Value::Null));
                    m
                } else {
                    args_obj
                };
                self.gap("tool", false);
                let meta = if ok && !r.is_empty() { None } else { Some("failed") };
                self.push(self.header(&k, &args, meta, None, BRANCH));
            }
            _ => {}
        }
    }

    /// The observer entry point (upstream `Renderer.__call__`).
    pub fn call(&mut self, kind: &str, data: &serde_json::Value) {
        let obj = data.as_object();
        let get = |key: &str| -> String {
            obj.and_then(|o| o.get(key))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        match kind {
            "model_call" => {
                self.settle(true);
                self.in_reply = false;
                self.retrying = None;
                self.heard = false;
                self.phase = Some("thinking".to_string());
                self.phase_t0 = now_secs();
                self.call_state = Some((self.printed, self.last_kind.clone(), self.in_reply, self.stream_chars));
            }
            "retry" => {
                if let Some(o) = obj {
                    self.retry(o, false);
                }
            }
            "transport_fallback" => {
                let mut o: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();
                o.insert("reason".into(), serde_json::Value::String(get("message")));
                o.insert("detail".into(), serde_json::Value::String(get("detail")));
                o.insert("wait_s".into(), serde_json::json!(0));
                self.retry(&o, true);
            }
            "stream" => {
                self.retrying = None;
                self.heard = true;
                let event = get("event");
                let d = obj
                    .and_then(|o| o.get("data"))
                    .and_then(|v| v.as_object())
                    .cloned()
                    .unwrap_or_default();
                match event.as_str() {
                    "response.output_text.delta" => {
                        self.settle(true);
                        let delta = rv_str(&d, "delta").to_string();
                        self.stream_chars += delta.chars().count();
                        self.write(&delta, "text");
                    }
                    "response.reasoning_summary_part.added" => self.settle(true),
                    "response.reasoning_summary_text.delta" => {
                        let delta = rv_str(&d, "delta").to_string();
                        self.stream_chars += delta.chars().count();
                        self.summary.push_str(&delta);
                        self.find_title(false);
                    }
                    "response.reasoning_summary_part.done" => self.find_title(true),
                    "response.output_item.done" | "response.completed" => {
                        self.settle(true);
                        if self.open.is_some() {
                            self.close_line();
                        }
                    }
                    _ => {}
                }
            }
            "tool_start" => {
                self.settle(true);
                self.tool_file = obj
                    .and_then(|o| o.get("output"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                self.tail_key = None;
                self.tail_cache.clear();
                let args = obj
                    .and_then(|o| o.get("args"))
                    .and_then(|v| v.as_object())
                    .cloned()
                    .unwrap_or_default();
                self.tool_start(&get("name"), args);
            }
            "tool_end" => {
                let args = obj
                    .and_then(|o| o.get("args"))
                    .and_then(|v| v.as_object())
                    .cloned()
                    .unwrap_or_default();
                let result = obj
                    .and_then(|o| o.get("result"))
                    .map(|v| crate::export::py_str_value(v))
                    .unwrap_or_default();
                self.tool_end(&get("name"), &args, &result);
            }
            "compaction_start" => {}
            "compaction" | "compaction_failed" => {
                let note = compaction_note(data);
                self.notice(&note);
            }
            "transcript_edit" => {
                let o = obj.cloned().unwrap_or_default();
                if o.get("viewed").is_some_and(|v| v.as_bool().unwrap_or(false)) {
                    self.images_viewed(&o);
                } else {
                    self.context_edit(&o);
                }
            }
            "delivered" => {
                let text = get("text");
                self.user(&text, &[]);
            }
            _ => {}
        }
    }
}

fn rv_obj_ok(r: &serde_json::Map<String, serde_json::Value>) -> bool {
    // replay bash branch: ok = exit_code == 0 and not killed
    let killed = r.get("killed").is_some_and(|v| v.as_bool().unwrap_or(false));
    r.get("exit_code").and_then(|v| v.as_i64()) == Some(0) && !killed
}

// ---- meter.py pure utilities ----

pub const WHITE: &str = "#ffffff";
pub const FPS: f64 = 30.0;
pub const ARM: f64 = 16.0;
pub const GO: f64 = 30.0;
pub const HIT: f64 = 44.0;
pub const END: f64 = 90.0;
pub const TRAVEL: f64 = 10.0;
pub const WAIT: f64 = 60.0;
pub const HOLD: f64 = 45.0;
pub const TOTAL: f64 = 2.0 * TRAVEL + WAIT + END + HOLD;
pub const BREATH: f64 = 2.6;
pub const SWEEP: f64 = 3.0;
pub const PULSE: f64 = 1.2;
pub const STAGE_ROWS: usize = 4;

/// Blend two "#rrggbb" hex colours: *t* is 0..1 (0 = a, 1 = b).
pub fn blend(a: &str, b: &str, t: f64) -> String {
    let ta = hex_rgb(a);
    let tb = hex_rgb(b);
    let t = t.max(0.0).min(1.0);
    let mut out = String::from("#");
    for i in 0..3 {
        let u = (ta[i] as f64) + (tb[i] as f64 - ta[i] as f64) * t;
        let v = u.round() as u8;
        out.push_str(&format!("{:02x}", v));
    }
    out
}

fn hex_rgb(c: &str) -> [u8; 3] {
    let h = &c[1..];
    [
        u8::from_str_radix(&h[0..2], 16).unwrap(),
        u8::from_str_radix(&h[2..4], 16).unwrap(),
        u8::from_str_radix(&h[4..6], 16).unwrap(),
    ]
}

/// OKLCH of a "#rrggbb" colour.
fn oklch(c: &str) -> (f64, f64, f64) {
    let rgb = hex_rgb(c);
    let mut lin = [0.0f64; 3];
    for i in 0..3 {
        let v = rgb[i] as f64 / 255.0;
        lin[i] = if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) };
    }
    let l_ = 0.4122214708 * lin[0] + 0.5363325363 * lin[1] + 0.0514459929 * lin[2];
    let m_ = 0.2119034982 * lin[0] + 0.6806995451 * lin[1] + 0.1073969566 * lin[2];
    let s_ = 0.0883024619 * lin[0] + 0.2817188376 * lin[1] + 0.6299787005 * lin[2];
    let l = l_.powf(1.0 / 3.0);
    let m = m_.powf(1.0 / 3.0);
    let s = s_.powf(1.0 / 3.0);
    let l_out = 0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s;
    let a = 1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s;
    let b = 0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s;
    let c_out = (a * a + b * b).sqrt();
    let h = b.atan2(a);
    (l_out, c_out, h)
}

/// OKLCH to hex.
fn _hex(l_in: f64, c_in: f64, h: f64) -> Option<String> {
    let a = c_in * h.cos();
    let b = c_in * h.sin();
    let l = l_in + 0.3963377774 * a + 0.2158037573 * b;
    let m = l_in - 0.1055613458 * a - 0.0638541728 * b;
    let s = l_in - 0.0894841775 * a - 1.2914855480 * b;
    let l = l * l * l;
    let m = m * m * m;
    let s = s * s * s;
    let r = 4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s;
    let g = -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s;
    let bl = -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s;
    if r < -1e-4 || r > 1.0 + 1e-4 || g < -1e-4 || g > 1.0 + 1e-4 || bl < -1e-4 || bl > 1.0 + 1e-4 {
        return None;
    }
    let srgb = [r, g, bl].map(|v| {
        let v = v.max(0.0).min(1.0);
        if v <= 0.0031308 {
            12.92 * v
        } else {
            1.055 * v.powf(1.0 / 2.4) - 0.055
        }
    });
    Some(format!("#{:02x}{:02x}{:02x}", 
        (255.0 * srgb[0]).round() as u8, 
        (255.0 * srgb[1]).round() as u8, 
        (255.0 * srgb[2]).round() as u8))
}

/// Tint from *grey* (its lightness only) toward *colour* along that colour's hue.
pub fn tint(grey: &str, colour: &str, t: f64, lift: f64) -> String {
    let t = t.max(0.0).min(1.0);
    let l0 = oklch(grey).0;
    let (l1, c1, h) = oklch(colour);
    let l = l0 + (l1 + lift - l0) * t;
    let mut c = c1 * t;
    let mut out = _hex(l, c, h);
    while out.is_none() && c > 0.0 {
        c -= 0.005;
        out = _hex(l, c, h);
    }
    out.unwrap_or_else(|| blend(grey, colour, t))
}

/// Colours for n letters with a sweeping light band.
pub fn shimmer(n: usize, secs: f64, p: &serde_json::Value, dark: bool) -> Vec<String> {
    let peak = if dark { WHITE } else { p.get("text").and_then(|v| v.as_str()).unwrap_or("#000000") };
    let period = SWEEP.max((n as f64 + 8.0) / 9.0);
    let centre = ((secs % period) / period) * (n as f64 + 8.0) - 4.0;
    let mut out = Vec::with_capacity(n);
    let dim = p.get("dim").and_then(|v| v.as_str()).unwrap_or("#888888");
    for i in 0..n {
        let lit = ((1.0 - (i as f64 - centre).abs() / 5.0).max(0.0)).powf(1.2);
        out.push(blend(dim, peak, 0.9 * lit));
    }
    out
}

/// Check if palette is dark.
pub fn is_dark(p: &serde_json::Value) -> bool {
    let text = p.get("text").and_then(|v| v.as_str()).unwrap_or("#ffffff");
    oklch(text).0 > 0.6
}

/// Flash target: white on dark, text on light.
pub fn hot(p: &serde_json::Value) -> String {
    if is_dark(p) { WHITE.to_string() } else { p.get("text").and_then(|v| v.as_str()).unwrap_or(WHITE).to_string() }
}

/// Easing: u * u * (3 - 2 * u)
pub fn ease(u: f64) -> f64 {
    let u = u.max(0.0).min(1.0);
    u * u * (3.0 - 2.0 * u)
}

/// Footer bar width in cells for given terminal width and kind.
pub fn bar_width(columns: usize, kind: &str) -> usize {
    if columns < 72 { return 0; }
    if kind == "wide" {
        if columns < 90 { 16 } else if columns < 100 { 24 } else if columns < 140 { 40 } else { 48 }
    } else {
        if columns < 90 { 12 } else if columns < 100 { 16 } else if columns < 140 { 24 } else { 32 }
    }
}

/// Interpolate along evenly-spaced colour stops.
pub fn ramp(stops: &[String], t: f64) -> String {
    let t = t.max(0.0).min(1.0) * (stops.len() - 1) as f64;
    let i = t.floor() as usize;
    let i = i.min(stops.len() - 2);
    blend(&stops[i], &stops[i + 1], t - i as f64)
}

/// Logo spectrum s1..s8 from palette.
pub fn spectrum(p: &serde_json::Value) -> Vec<String> {
    (1..=8).map(|i| p.get(&format!("s{}", i)).and_then(|v| v.as_str()).unwrap_or("#ffffff").to_string()).collect()
}

/// Gradient fill for bar cell k of n: returns accent colour.
pub fn gradient(p: &serde_json::Value, _k: usize, _n: usize) -> String {
    p.get("accent").and_then(|v| v.as_str()).unwrap_or("#ffffff").to_string().to_lowercase()
}

/// Simple deterministic PRNG (linear congruential) matching Python's `random` interface for our purposes.
struct SmallRng {
    state: u64,
}

impl SmallRng {
    fn new(seed: u64) -> Self {
        Self { state: seed.max(1) }
    }
    fn random(&mut self) -> f64 {
        // LCG constants from glibc
        self.state = self.state.wrapping_mul(1103515245).wrapping_add(12345);
        let x = ((self.state >> 16) & 0x7fff) as f64;
        x / 32768.0
    }
}

/// One cell of the context bar: character, foreground, background, bold.
#[derive(Debug, Clone)]
pub struct Cell {
    pub ch: String,
    pub fg: Option<String>,
    pub bg: Option<String>,
    pub bold: bool,
}

impl Cell {
    pub fn new(ch: &str) -> Self {
        Self { ch: ch.to_string(), fg: None, bg: None, bold: false }
    }
    pub fn with_fg(ch: &str, fg: &str) -> Self {
        Self { ch: ch.to_string(), fg: Some(fg.to_string()), bg: None, bold: false }
    }
    pub fn with_fg_bold(ch: &str, fg: &str, bold: bool) -> Self {
        Self { ch: ch.to_string(), fg: Some(fg.to_string()), bg: None, bold }
    }
    /// prompt_toolkit style string, e.g. "fg:#ff0000 bg:#000000 bold".
    pub fn style(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(fg) = &self.fg { parts.push(format!("fg:{}", fg)); }
        if let Some(bg) = &self.bg { parts.push(format!("bg:{}", bg)); }
        if self.bold { parts.push("bold".to_string()); }
        parts.join(" ")
    }
}

/// One context edit animation.
#[derive(Clone)]
pub struct Slam {
    pub a: f64,
    pub b: f64,
    pub note: String,
    pub doing: String,
    pub done_label: String,
    pub t0: f64,
    pub sparks: Vec<(f64, f64, f64, f64)>, // (vx, vy, life, delay)
    pub top_speed: f64,
}

impl Slam {
    pub fn new(before: f64, after: f64, note: &str, start: Option<f64>, by_model: bool) -> Self {
        let a = before.max(0.0).min(1.0) * 100.0;
        let b = after.max(0.0).min(1.0) * 100.0;
        let (doing, done_label) = if by_model {
            ("The model is editing its own context", "The model edited its own context")
        } else {
            ("Loading your edited context", "You edited the context")
        };
        let t0 = match start {
            Some(s) => s,
            None => now_secs(),
        };
        let mut rnd = SmallRng::new(44);
        let mut sparks = Vec::with_capacity(24);
        for _ in 0..24 {
            let ang = (rnd.random() * 360.0).to_radians();
            let v = 0.5 + rnd.random() * 1.2;
            sparks.push((
                ang.cos() * v * 1.3,
                ang.sin() * v * 0.22,
                14.0 + rnd.random() * 16.0,
                rnd.random() * 3.0,
            ));
        }
        let mut slam = Self {
            a, b,
            note: note.to_string(),
            doing: doing.to_string(),
            done_label: done_label.to_string(),
            t0,
            sparks,
            top_speed: 1.0,
        };
        // compute top_speed from edge derivative
        let mut ts = 0.0f64;
        let mut f = GO as i32;
        while f <= HIT as i32 + 1 {
            let d = (slam.edge(f as f64) - slam.edge((f - 1) as f64)).abs();
            ts = ts.max(d);
            f += 1;
        }
        slam.top_speed = if ts == 0.0 { 1.0 } else { ts };
        slam
    }

    pub fn clock(&self, now: Option<f64>) -> f64 {
        let n = now.unwrap_or_else(now_secs);
        (n - self.t0) * FPS
    }

    pub fn done(&self, now: Option<f64>) -> bool {
        self.clock(now) >= TOTAL
    }

    pub fn line(&self, p: &serde_json::Value) -> Vec<Cell> {
        let text = p.get("text").and_then(|v| v.as_str()).unwrap_or("#ffffff");
        let dim = p.get("dim").and_then(|v| v.as_str()).unwrap_or("#888888");
        let mut cells = vec![
            Cell::new(" "),
            Cell::with_fg("◆", text),
            Cell::new(" "),
        ];
        for ch in self.done_label.chars() {
            cells.push(Cell::with_fg_bold(&ch.to_string(), text, true));
        }
        if !self.note.is_empty() {
            for ch in " · ".chars() {
                cells.push(Cell::with_fg(&ch.to_string(), dim));
            }
            for ch in self.note.chars() {
                cells.push(Cell::with_fg(&ch.to_string(), text));
            }
        }
        cells
    }

    pub fn edge(&self, f: f64) -> f64 {
        if f < ARM {
            return self.a;
        }
        let pull = ((100.0 - self.a) / 2.0).min(2.5);
        if f < GO {
            let x = (f - ARM) / (GO - ARM);
            return self.a + pull * (1.0 - (1.0 - x).powi(3));
        }
        if f < HIT {
            let x = (f - GO) / (HIT - GO);
            return self.a + pull + (self.b - self.a - pull) * x.powi(4);
        }
        let t = f - HIT;
        (self.b + 2.6 * (-t / 5.0).exp() * (t * 0.8).sin()).max(0.0)
    }
}

pub fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

pub const PARTS: &str = " ▏▎▍▌▋▊▉█";

fn pal_get(p: &serde_json::Value, key: &str) -> String {
    p.get(key).and_then(|v| v.as_str()).unwrap_or("#ffffff").to_string()
}

/// n-cell context bar: filled to *pct* percent, plus slam lighting effects.
#[allow(clippy::too_many_arguments)]
pub fn bar(pct: f64, n: usize, p: &serde_json::Value, heat: f64, head: f64, trail: f64, glint: f64, afterglow: f64, freed: f64, kind: &str) -> Vec<Cell> {
    if kind == "block" {
        return block_bar(pct, n, p, heat, head, trail, glint, afterglow, freed);
    }
    let ke = pct / 100.0 * n as f64;
    let ek = (n as i32 - 1).min(ke as i32);
    let fr = ke - ke.floor();
    let mut last: i32;
    if fr >= 0.5 || ke >= n as f64 {
        last = ek;
    } else {
        last = ek - 1;
    }
    let min_last = if pct >= 0.5 { 0 } else { -1 };
    last = last.max(min_last);
    let rule = pal_get(p, "rule");
    let mut cells: Vec<Cell> = Vec::with_capacity(n);
    for k in 0..n as i32 {
        if k <= last {
            let toward = ((k as f64 + 0.5) / ke.max(1.0)).min(1.0);
            let mut c = blend(&gradient(p, k as usize, n), WHITE, heat * (0.2 + 0.65 * toward * toward));
            if k == last && head > 0.02 {
                c = blend(&c, WHITE, head);
            }
            cells.push(Cell::with_fg("━", &c));
            continue;
        }
        let mut c = rule.clone();
        let d = k as f64 + 0.5 - ke;
        if trail > 0.5 && d < trail {
            let inner = blend(&gradient(p, k as usize, n), WHITE, 0.55 + heat * 0.4);
            c = blend(&c, &inner, (1.0 - d / trail).powf(1.1));
        } else if afterglow > 0.0 && (k as f64) < freed {
            let denom = (2.0f64).max((freed - ke) * 0.7);
            let factor = 0.4 * afterglow * (1.0 - d / denom).max(0.0);
            c = blend(&c, &gradient(p, k as usize, n), factor);
        }
        cells.push(Cell::with_fg("━", &c));
    }
    if glint > 0.05 {
        for (k, cell) in cells.iter_mut().enumerate() {
            let g = glint * (1.0 - ((k as f64 + 0.5) - ke).abs() / 4.0).max(0.0);
            if g > 0.05 {
                if let Some(fg) = &cell.fg {
                    let nf = blend(fg, WHITE, g);
                    cell.fg = Some(nf);
                }
            }
        }
    }
    cells
}

#[allow(clippy::too_many_arguments)]
fn block_bar(pct: f64, n: usize, p: &serde_json::Value, heat: f64, head: f64, trail: f64, glint: f64, afterglow: f64, freed: f64) -> Vec<Cell> {
    let ke = (pct / 100.0 * n as f64).max(if pct > 0.25 { 1.0 / 8.0 } else { 0.0 });
    let edge = ((ke.ceil() as i32) - 1).clamp(0, n as i32 - 1);
    let rule = pal_get(p, "rule");
    let parts: Vec<char> = PARTS.chars().collect();
    let mut cells: Vec<Cell> = Vec::with_capacity(n);
    for k in 0..n as i32 {
        let toward = ((k as f64 + 0.5) / ke.max(1.0)).min(1.0);
        let mut fill = blend(&gradient(p, k as usize, n), WHITE, heat * (0.2 + 0.65 * toward * toward));
        if k == edge && head > 0.02 {
            fill = blend(&fill, WHITE, head);
        }
        let g = glint * (1.0 - ((k as f64 + 0.5) - ke).abs() / 4.0).max(0.0);
        if g > 0.05 {
            fill = blend(&fill, WHITE, g);
        }
        let mut track = rule.clone();
        let d = k as f64 + 0.5 - ke;
        if trail > 0.5 && d > 0.0 && d < trail {
            let inner = blend(&gradient(p, k as usize, n), WHITE, 0.55 + heat * 0.4);
            track = blend(&track, &inner, (1.0 - d / trail).powf(1.1));
        } else if afterglow > 0.0 && (k as f64) < freed && d > 0.0 {
            let denom = (2.0f64).max((freed - ke) * 0.7);
            let factor = 0.4 * afterglow * (1.0 - d / denom).max(0.0);
            track = blend(&track, &gradient(p, k as usize, n), factor);
        }
        let frac = (ke - k as f64).clamp(0.0, 1.0);
        let eighths = (frac * 8.0).round() as usize;
        let cell = if eighths >= 8 {
            Cell::with_fg("█", &fill)
        } else if eighths == 0 {
            Cell::with_fg("█", &track)
        } else {
            let ch = parts[eighths].to_string();
            Cell { ch, fg: Some(fill), bg: Some(track), bold: false }
        };
        cells.push(cell);
    }
    cells
}

/// Footer's bar at rest followed by the percentage.
pub fn footer(level: f64, n: usize, p: &serde_json::Value, kind: &str) -> Vec<Cell> {
    let mut cells = bar(level * 100.0, n, p, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, kind);
    cells.push(Cell::new(" "));
    let dim = pal_get(p, "dim");
    let pct = format!("{:>3}%", (level * 100.0).round() as i64);
    for ch in pct.chars() {
        let mut c = Cell::with_fg(&ch.to_string(), &dim);
        c.bold = false;
        cells.push(c);
    }
    cells
}

/// The 4 stage rows while a slam plays: sparks, label, bar, sparks.
pub fn stage(slam: &Slam, width: usize, p: &serde_json::Value, origin: (usize, usize), now: Option<f64>, kind: &str) -> Vec<Vec<Cell>> {
    let g = slam.clock(now);
    let f = g - TRAVEL - WAIT;
    let mut rows: Vec<Vec<Cell>> = (0..STAGE_ROWS).map(|_| (0..width).map(|_| Cell::new(" ")).collect()).collect();
    let tx = 10usize;
    let tn = origin.1;
    let mut pct = slam.a;
    let mut heat = 0.0f64;
    let mut head = 0.0f64;
    let mut trail = 0.0f64;
    let mut glint = 0.0f64;
    let mut afterglow = 0.0f64;
    let mut hit = false;
    let mut ht = 0.0f64;
    let (mut x, mut n);
    if g < TRAVEL {
        let u = ease(g / TRAVEL);
        x = ((origin.0 as f64) + (tx as f64 - origin.0 as f64) * u).round() as i64;
        n = ((origin.1 as f64) + (tn as f64 - origin.1 as f64) * u).round() as i64;
        n = n.max(4);
    } else if f < END + HOLD {
        x = tx as i64;
        n = tn as i64;
        hit = f >= HIT;
        ht = f - HIT;
        pct = slam.edge(f);
        let span = (slam.a / slam.b.max(0.1) - 1.0).max(0.01);
        let fade = if hit { (1.0 - ht / (END - HIT - 6.0)).max(0.0) } else { 1.0 };
        heat = fade * if hit {
            (-ht / 14.0).exp()
        } else if f < GO {
            0.12 * ((f - ARM) / (GO - ARM)).max(0.0).min(1.0)
        } else {
            (slam.a / pct.max(slam.b).max(0.1) - 1.0).div_euclid(span).max(0.12)
        };
        let speed = if hit { 0.0 } else { (slam.edge(f) - slam.edge(f - 1.0)).abs() / slam.top_speed };
        head = fade * if hit {
            (-ht / 5.0).exp()
        } else {
            0.3 * ((f - ARM) / (GO - ARM)).max(0.0).min(1.0) + 0.7 * (speed * 1.5).min(1.0)
        };
        trail = (n as f64 * 0.5).min(speed * n as f64 * 0.6);
        glint = if hit && ht < 9.0 { (-ht / 2.2).exp() } else { 0.0 };
        afterglow = if !hit && f >= GO { 1.0 } else { 0.0 };
    } else {
        let u = ease((g - TRAVEL - WAIT - END - HOLD) / TRAVEL);
        pct = slam.b;
        x = ((tx as f64) + (origin.0 as f64 - tx as f64) * u).round() as i64;
        n = ((tn as f64) + (origin.1 as f64 - tn as f64) * u).round() as i64;
        n = n.max(4);
    }
    let max_x = width as i64 - n as i64 - 6;
    x = x.clamp(0, max_x.max(0));
    let x_usize = x as usize;
    let n_usize = n as usize;

    let text_c = pal_get(p, "text");
    let dim_c = pal_get(p, "dim");
    let rule_c = pal_get(p, "rule");
    let accent_c = pal_get(p, "accent");
    let hot_c = hot_str(p);
    let label: Vec<Cell>;
    if f >= HIT {
        let mut l = slam.line(p);
        if l.len() > 1 {
            let fc = blend(&text_c, &hot_c, (-(f - HIT) / 4.0).exp());
            l[1] = Cell { ch: "◆".to_string(), fg: Some(fc), bg: None, bold: f - HIT < 12.0 };
        }
        label = l;
    } else {
        let secs = g / FPS;
        let pulse = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * secs / PULSE).cos();
        let mark_ch = ["◇", "◈", "◆"][((pulse * 3.0) as usize).min(2)];
        let mark = Cell {
            ch: mark_ch.to_string(),
            fg: Some(blend(&dim_c, &hot_c, 0.2 + 0.8 * pulse)),
            bg: None,
            bold: pulse > 0.66,
        };
        let cols = shimmer(slam.doing.chars().count(), secs, p, is_dark(p));
        let mut l = vec![Cell::new(" "), mark, Cell::new(" ")];
        for (ch, c) in slam.doing.chars().zip(cols.iter()) {
            l.push(Cell::with_fg(&ch.to_string(), c));
        }
        label = l;
    }
    for (i, cell) in label.iter().take(width).enumerate() {
        rows[1][i] = cell.clone();
    }
    if x >= 8 {
        for (i, ch) in "context".chars().enumerate() {
            let idx = (x_usize - 8 + i) as usize;
            if idx < width {
                rows[2][idx] = Cell::with_fg(&ch.to_string(), &dim_c);
            }
        }
    }
    let freed = slam.a / 100.0 * n_usize as f64;
    let bar_cells = bar(pct, n_usize, p, heat, head, trail, glint, afterglow, freed, kind);
    for (i, cell) in bar_cells.iter().enumerate() {
        if x_usize + i < width {
            rows[2][x_usize + i] = cell.clone();
        }
    }
    let number = format!("{:>3}%", pct.round() as i64);
    let num_fg = blend(&dim_c, &hot_c, heat);
    for (i, ch) in number.chars().enumerate() {
        let idx = x_usize + n_usize + 1 + i;
        if idx < width {
            rows[2][idx] = Cell { ch: ch.to_string(), fg: Some(num_fg.clone()), bg: None, bold: heat > 0.3 };
        }
    }

    if hit {
        // Sparks: fading font dots with short tails.
        let tip = x as f64 + slam.b / 100.0 * n as f64;
        let mut lit_at: std::collections::HashMap<(i64, i64), (f64, String)> = std::collections::HashMap::new();
        for &(vx, vy, life, delay) in &slam.sparks {
            let lt = ht - delay;
            if lt < 0.5 || lt > life { continue; }
            for (back, dim) in [(0.0f64, 1.0f64), (1.0, 0.5), (2.0, 0.22)] {
                let u = lt - back;
                if u < 0.0 { continue; }
                let k = (1.0 - 0.86f64.powf(u)) / 0.14;
                let sx = tip + vx * k;
                let sy = 2.5 + vy * k + 0.006 * u * u;
                let cx = sx as i64;
                let cy = sy.floor() as i64;
                if !(0..STAGE_ROWS as i64).contains(&cy) || !(0..width as i64).contains(&cx) { continue; }
                let lit = (1.0 - lt / life) * dim;
                let glyph = if sy - (cy as f64) < 0.36 { "˙" } else if sy - (cy as f64) < 0.64 { "·" } else { "." };
                let key = (cx, cy);
                let cur = lit_at.get(&key).map(|v| v.0).unwrap_or(0.0);
                if lit > cur {
                    lit_at.insert(key, (lit, glyph.to_string()));
                }
            }
        }
        let text_end = label.len() + 1;
        for ((cx, cy), (lit, glyph)) in lit_at {
            let (cxu, cyu) = (cx as usize, cy as usize);
            if rows[cyu][cxu].ch == " " && !(cyu == 1 && cxu < text_end) {
                let c1 = blend(&rule_c, &accent_c, 0.4);
                let c2 = blend(&accent_c, &hot_c, lit);
                let fg = blend(&c1, &c2, 0.3 + 0.7 * lit);
                rows[cyu][cxu] = Cell { ch: glyph, fg: Some(fg), bg: None, bold: lit > 0.7 };
            }
        }
        if ht < 8.0 {
            let mut rng = SmallRng::new(f as i64 as u64);
            let shake_raw = (rng.random() - 0.5) * 3.2 * (-ht / 3.5).exp();
            let shake = shake_raw.round() as i64;
            let shake = shake.clamp(-1, 1);
            if shake > 0 {
                for row in rows.iter_mut() {
                    row.insert(0, Cell::new(" "));
                    row.pop();
                }
            } else if shake < 0 {
                for row in rows.iter_mut() {
                    if !row.is_empty() { row.remove(0); }
                    row.push(Cell::new(" "));
                }
            }
        }
    }
    rows
}

fn hot_str(p: &serde_json::Value) -> String {
    if is_dark(p) { WHITE.to_string() } else { pal_get(p, "text") }
}

// ---- ui.py tail helpers: checkpoints, model discovery, code blocks, session rows ----

fn truthy(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        serde_json::Value::String(s) => !s.is_empty(),
        serde_json::Value::Array(a) => !a.is_empty(),
        serde_json::Value::Object(o) => !o.is_empty(),
    }
}

/// Python `str(value)` for the scalar values configs carry.
fn py_str(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Null => "None".to_string(),
        serde_json::Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => s.clone(),
        other => dumps_value(other),
    }
}

fn cfg_or(cfg: &serde_json::Value, key: &str, default: &str) -> String {
    cfg.get(key).filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| default.to_string())
}

fn cfg_str(cfg: &serde_json::Value, key: &str) -> String {
    cfg.get(key).filter(|v| truthy(v)).map(py_str).unwrap_or_default()
}

fn env_key(name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    std::env::var(name).ok().filter(|s| !s.is_empty())
}

fn py_json_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c if (c as u32) < 0x80 => out.push(c),
            c if (c as u32) <= 0xffff => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => {
                let n = c as u32 - 0x10000;
                out.push_str(&format!("\\u{:04x}\\u{:04x}", 0xd800 + (n >> 10), 0xdc00 + (n & 0x3ff)));
            }
        }
    }
    out.push('"');
    out
}

/// `json.dumps(value, sort_keys=True)` with the default separators and
/// `ensure_ascii`, as upstream keys its caches.
fn dumps_value(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Null => "null".into(),
        serde_json::Value::Bool(b) => if *b { "true" } else { "false" }.into(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => py_json_string(s),
        serde_json::Value::Array(a) => {
            format!("[{}]", a.iter().map(dumps_value).collect::<Vec<_>>().join(", "))
        }
        serde_json::Value::Object(o) => {
            let mut keys: Vec<&String> = o.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys.iter().map(|k| format!("{}: {}", py_json_string(k), dumps_value(&o[*k]))).collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

/// A checkpoint's label (the start of the message it was taken for), with …
/// where it was cut: labels written before they were cut that way stopped at
/// 80 characters, mid-word.
pub fn label_text(entry: &serde_json::Value) -> String {
    let label = entry.get("label").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
    if label.chars().count() >= 80 && !label.ends_with('…') {
        format!("{}…", label)
    } else {
        label
    }
}

pub fn urlparse_host(api_base: Option<&str>) -> String {
    let s = api_base.unwrap_or("");
    match url::Url::parse(s) {
        Ok(u) if !u.authority().is_empty() => u.authority().to_string(),
        _ => "the server".to_string(),
    }
}

/// Whether the ChatGPT sign-in signs this config's calls. Only OpenAI's own
/// address gets it, and not when the config names a key of its own
/// (`--api-key-env`): a gateway or a local server set as api_base must never
/// be sent the person's ChatGPT token. auth "chatgpt" asks for it outright.
pub fn plan_signs(cfg: &serde_json::Value) -> bool {
    if cfg_or(cfg, "provider", crate::provider::RESPONSES) != crate::provider::RESPONSES {
        return false;
    }
    let mode = cfg_or(cfg, "auth", "auto");
    if mode != "auto" {
        return mode == "chatgpt";
    }
    let default = crate::provider::get(crate::provider::RESPONSES);
    let base = cfg_or(cfg, "api_base", default.api_base);
    if base.trim_end_matches('/') != default.api_base.trim_end_matches('/') {
        return false;
    }
    if let Some(env_v) = cfg.get("api_key_env").filter(|v| truthy(v)) {
        let env = py_str(env_v);
        if env != default.api_key_env && env_key(&env).is_some() {
            return false;
        }
    }
    crate::auth::read_store().has_login()
}

// A gateway's model list takes seconds to fetch, and a picker that waits for
// it feels broken: what was fetched is kept for the process (per service, not
// per key value) and shown at once, and fetched again behind it when old.
pub const MODELS_FRESH_S: f64 = 600.0;
/// Off in tests: a fetch nobody asked for would reach fake servers.
pub static WARM: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn set_warm(on: bool) {
    WARM.store(on, std::sync::atomic::Ordering::SeqCst);
}

static MODELS_SEEN: Lazy<std::sync::Mutex<std::collections::HashMap<Vec<String>, (f64, Vec<String>)>>> =
    Lazy::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
static MODELS_WARMING: Lazy<std::sync::Mutex<std::collections::HashSet<Vec<String>>>> =
    Lazy::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

pub fn models_key(cfg: &serde_json::Value) -> Vec<String> {
    if let Some(gw) = cfg.get("gateway").filter(|v| truthy(v)) {
        return vec![
            "gateway".into(),
            cfg_str(gw, "api_base"),
            cfg_str(gw, "api_key_env"),
            dumps_value(gw),
        ];
    }
    vec![
        cfg_or(cfg, "provider", "openai-responses"),
        cfg_str(cfg, "api_base"),
        cfg_str(cfg, "api_key_env"),
        cfg_or(cfg, "auth", "auto"),
    ]
}

pub fn models_scope(cfg: &serde_json::Value) -> String {
    use sha2::{Digest, Sha256};
    let connection_id = cfg
        .get("connection_id")
        .filter(|v| truthy(v))
        .cloned()
        .unwrap_or_else(|| serde_json::json!("current"));
    let identity = serde_json::json!([connection_id, models_key(cfg)]);
    let digest = Sha256::digest(dumps_value(&identity).as_bytes());
    digest.iter().map(|b| format!("{:02x}", b)).collect()
}

/// How a model list fetch failed, classified for `connections::discovery_error`.
#[derive(Debug, thiserror::Error)]
pub enum ModelsError {
    /// FreeHand's own advice (`connections.DiscoveryGuidance` upstream).
    #[error("{0}")]
    Guidance(String),
    /// No usable credential / not signed in.
    #[error("{0}")]
    Credentials(String),
    /// The sign-in could not be refreshed.
    #[error("{0}")]
    Signin(String),
    #[error("HTTP {0}")]
    Http(u16),
    #[error("timed out")]
    Timeout,
    #[error("{0}")]
    Network(String),
    #[error("{0}")]
    Other(String),
}

fn http_get_json(
    url: &str,
    token: Option<&str>,
    timeout_s: f64,
    anthropic_key: Option<&str>,
) -> Result<serde_json::Value, ModelsError> {
    let builder = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs_f64(timeout_s.max(0.0)));
    let client = builder.build().map_err(|e| ModelsError::Other(e.to_string()))?;
    let mut req = client.get(url).header("Accept", "application/json");
    if let Some(t) = token.filter(|t| !t.is_empty()) {
        req = req.header("Authorization", format!("Bearer {}", t));
    }
    if let Some(k) = anthropic_key {
        req = req.header("x-api-key", k).header("anthropic-version", "2023-06-01");
    }
    let resp = req.send().map_err(|e| {
        if e.is_timeout() {
            ModelsError::Timeout
        } else if e.is_connect() {
            ModelsError::Network(e.to_string())
        } else {
            ModelsError::Other(e.to_string())
        }
    })?;
    let status = resp.status();
    if !status.is_success() {
        return Err(ModelsError::Http(status.as_u16()));
    }
    resp.json().map_err(|e| ModelsError::Other(e.to_string()))
}

/// `auth.list_models`: plan sign-in returns `{"models": [...]}` with slug,
/// display_name and visibility (show only "list"); an API key returns the
/// standard `{"data": [{"id": ...}]}`.
fn slugs_from_models_data(data: &serde_json::Value) -> Vec<String> {
    if let Some(models) = data.get("models").and_then(|v| v.as_array()) {
        return models
            .iter()
            .filter(|m| m.get("visibility").and_then(|v| v.as_str()).unwrap_or("list") == "list")
            .filter_map(|m| m.get("slug").and_then(|v| v.as_str()))
            .filter(|s| truthy(&serde_json::json!(s)))
            .map(|s| s.to_string())
            .collect();
    }
    data.get("data")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("id").and_then(|v| v.as_str()))
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn chatgpt_access_token() -> Result<String, ModelsError> {
    let mut cfg = crate::config::Config::default();
    cfg.auth = "chatgpt".into();
    cfg.api_key_env = None;
    match crate::auth::credentials(&cfg) {
        Ok((Some(token), _)) => Ok(token),
        Ok((None, _)) => Err(ModelsError::Credentials(
            "not signed in with ChatGPT; run `freehand login`".into(),
        )),
        Err(e) => Err(ModelsError::Signin(e.to_string())),
    }
}

/// The models a session with this config can switch to, fetched now.
/// (Upstream `_fetch_models`; the Copilot bridge and the `models.json`
/// cache side-effect of `session.refresh_models` are not ported yet.)
pub fn fetch_models(cfg: &serde_json::Value) -> Result<Vec<String>, ModelsError> {
    let provider_name = cfg_or(cfg, "provider", "openai-responses");
    if provider_name == crate::provider::COPILOT {
        return Err(ModelsError::Guidance(
            "GitHub Copilot model discovery is not available yet; enter a model ID manually.".into(),
        ));
    }
    if let Some(gw) = cfg.get("gateway").filter(|v| truthy(v)) {
        let key = env_key(&cfg_str(gw, "api_key_env"));
        let base = cfg_str(gw, "api_base");
        let data = http_get_json(&format!("{}/models", base.trim_end_matches('/')), key.as_deref(), 5.0, None)?;
        return Ok(slugs_from_models_data(&data));
    }
    if cfg_or(cfg, "auth", "") == "google" {
        // Vertex AI lists no models for its Chat or Claude routes
        return Err(ModelsError::Guidance(
            crate::auth::google_problem().unwrap_or_else(|| {
                "Vertex AI does not list its models here; enter a model ID, like \
                 google/gemini-4-neon or claude-opus-5-5."
                    .into()
            }),
        ));
    }
    let responses = crate::provider::get(crate::provider::RESPONSES);
    let official = cfg_str(cfg, "api_base").trim_end_matches('/').to_string()
        == responses.api_base.trim_end_matches('/').to_string();
    if provider_name == "openai-responses" && official && plan_signs(cfg) {
        // Not shortened: the server rotates the refresh token before it
        // answers, so a refresh cut off at 5 s leaves a retired token behind
        // and the next refresh signs the person out. (Timeout is upstream's 5.)
        let token = chatgpt_access_token()?;
        let base = cfg_str(cfg, "api_base");
        let data = http_get_json(&format!("{}/models", base.trim_end_matches('/')), Some(&token), 5.0, None)?;
        return Ok(slugs_from_models_data(&data));
    }
    let auth_mode = cfg_or(cfg, "auth", "auto");
    let key = if auth_mode == "none" {
        None
    } else {
        env_key(&cfg_str(cfg, "api_key_env"))
    };
    let api_base = {
        let b = cfg_str(cfg, "api_base");
        if b.is_empty() {
            crate::provider::get(&provider_name).api_base.to_string()
        } else {
            b
        }
    };
    if provider_name == "anthropic" {
        let key = match key {
            Some(k) => k,
            None => {
                let env_name = cfg.get("api_key_env").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| "None".into());
                return Err(ModelsError::Guidance(format!(
                    "No Anthropic API key: `freehand login anthropic` saves one (or set ${}).",
                    env_name
                )));
            }
        };
        let data = http_get_json(
            &format!("{}/models", api_base.trim_end_matches('/')),
            None,
            5.0,
            Some(&key),
        )?;
        return Ok(data
            .get("data")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| m.get("id").and_then(|v| v.as_str()))
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
                    .collect()
            })
            .unwrap_or_default());
    }
    let can_list = key.is_some() || provider_name == "openai-chat" || auth_mode == "none";
    if can_list {
        let data = http_get_json(
            &format!("{}/models", api_base.trim_end_matches('/')),
            key.as_deref(),
            5.0,
            None,
        )?;
        Ok(slugs_from_models_data(&data))
    } else {
        Ok(Vec::new())
    }
}

/// The models a session with this config can switch to, fetched now (and kept
/// for `models_now`).
pub fn list_models(cfg: &serde_json::Value) -> Result<Vec<String>, ModelsError> {
    let got = fetch_models(cfg)?;
    MODELS_SEEN.lock().unwrap().insert(models_key(cfg), (now_secs(), got.clone()));
    Ok(got)
}

/// The list at once when it was fetched before (fetched again in the
/// background when old), else fetched now.
pub fn models_now(cfg: &serde_json::Value) -> Result<Vec<String>, ModelsError> {
    let hit = MODELS_SEEN.lock().unwrap().get(&models_key(cfg)).map(|(_, v)| v.clone());
    match hit {
        None => list_models(cfg),
        Some(models) => {
            warm_models(cfg);
            Ok(models)
        }
    }
}

/// Fetch the list in the background unless it is fresh or on its way, so a
/// picker opens without waiting.
pub fn warm_models(cfg: &serde_json::Value) {
    warm_models_owned(cfg.clone());
}

fn warm_models_owned(cfg: serde_json::Value) {
    let key = models_key(&cfg);
    {
        let seen = MODELS_SEEN.lock().unwrap();
        let mut warming = MODELS_WARMING.lock().unwrap();
        let fresh = seen.get(&key).map(|(at, _)| now_secs() - *at < MODELS_FRESH_S).unwrap_or(false);
        if !WARM.load(std::sync::atomic::Ordering::SeqCst) || warming.contains(&key) || fresh {
            return;
        }
        warming.insert(key.clone());
    }
    let _ = std::thread::Builder::new().name("freehand-models".into()).spawn(move || {
        let _ = list_models(&cfg); // no key, no network: the picker says so when opened
        MODELS_WARMING.lock().unwrap().remove(&key);
    });
}

/// The models a picker offers: the connection's saved list when it has one,
/// else discovery now.
pub fn offered_models(cfg: &serde_json::Value) -> Result<Vec<String>, ModelsError> {
    match crate::connections::saved_models(cfg) {
        Some(saved) => Ok(saved),
        None => models_now(cfg),
    }
}

/// A model list for the browser (the connection's saved list when it has one),
/// with the reasoning efforts each listed model takes at this service.
pub fn models_reply(cfg: &serde_json::Value) -> Result<serde_json::Value, ModelsError> {
    let models = offered_models(cfg)?;
    let efforts: serde_json::Map<String, serde_json::Value> = models
        .iter()
        .map(|name| (name.clone(), serde_json::Value::Array(
            crate::session::model_efforts(cfg, Some(name))
                .into_iter()
                .map(serde_json::Value::String)
                .collect(),
        )))
        .collect();
    Ok(serde_json::json!({
        "models": models,
        "current": cfg.get("model").cloned().unwrap_or(serde_json::Value::Null),
        "models_scope": models_scope(cfg),
        "efforts": efforts,
    }))
}

/// How a level is called: "none" is thinking off, and a model that only turns
/// thinking on or off has on/off.
/// `difflib.get_close_matches`: the *n* possibilities scoring at least
/// *cutoff* by SequenceMatcher's ratio, best first.
pub fn close_matches(word: &str, possibilities: &[String], n: usize, cutoff: f64) -> Vec<String> {
    let mut scored: Vec<(f64, String)> = possibilities
        .iter()
        .filter_map(|p| {
            let r = seq_ratio(word, p);
            (r >= cutoff).then(|| (r, p.clone()))
        })
        .collect();
    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.1.cmp(&a.1))
    });
    scored.truncate(n);
    scored.into_iter().map(|(_, s)| s).collect()
}

fn seq_ratio(a: &str, b: &str) -> f64 {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let total = a.len() + b.len();
    if total == 0 {
        return 1.0;
    }
    2.0 * seq_matches(&a, &b) as f64 / total as f64
}

fn seq_matches(a: &[char], b: &[char]) -> usize {
    let (mut bi, mut bj, mut bk) = (0usize, 0usize, 0usize);
    for i in 0..a.len() {
        for j in 0..b.len() {
            let mut k = 0;
            while i + k < a.len() && j + k < b.len() && a[i + k] == b[j + k] {
                k += 1;
            }
            if k > bk {
                bi = i;
                bj = j;
                bk = k;
            }
        }
    }
    if bk == 0 {
        0
    } else {
        bk + seq_matches(&a[..bi], &b[..bj]) + seq_matches(&a[bi + bk..], &b[bj + bk..])
    }
}

pub fn effort_label(effort: &str, offered: &[String]) -> String {
    if effort == "none" {
        "off".into()
    } else if offered == ["none".to_string(), "high".to_string()] && effort == "high" {
        "on".into()
    } else {
        effort.to_string()
    }
}

pub fn efforts_text(offered: &[String]) -> String {
    let names: Vec<String> = offered.iter().map(|e| effort_label(e, offered)).collect();
    match names.len() {
        0 => String::new(),
        1 => names[0].clone(),
        _ => format!("{} or {}", names[..names.len() - 1].join(", "), names[names.len() - 1]),
    }
}

/// The fenced code blocks of a reply, as (language, code).
pub fn code_blocks(text: &str) -> Vec<(String, String)> {
    let lines: Vec<(usize, &str)> = {
        let mut v = Vec::new();
        let mut start = 0;
        for part in text.split_inclusive('\n') {
            v.push((start, part.trim_end_matches('\n')));
            start += part.len();
        }
        if text.is_empty() || text.ends_with('\n') {
            v.push((start, ""));
        }
        v
    };
    // (fence length 3 chars, language) when a line opens a block, else None
    let opening = |line: &str| -> Option<(&'static str, String)> {
        let spaces = line.len() - line.trim_start_matches(' ').len();
        if spaces > 3 {
            return None;
        }
        let rest = &line[spaces..];
        let fence = if rest.starts_with("```") {
            "```"
        } else if rest.starts_with("~~~") {
            "~~~"
        } else {
            return None;
        };
        let after = rest[3..].trim_start_matches([' ', '\t']);
        if after.contains('`') {
            return None;
        }
        Some((fence, after.trim().to_string()))
    };
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let (fence, lang) = match opening(lines[i].1) {
            Some(x) => x,
            None => {
                i += 1;
                continue;
            }
        };
        let content_start = lines[i].0 + lines[i].1.len() + 1; // past the newline
        let mut j = i + 1;
        let mut closed = false;
        while j < lines.len() {
            let line = lines[j].1;
            let spaces = line.len() - line.trim_start_matches(' ').len();
            if spaces <= 3 {
                let rest = &line[spaces..];
                if let Some(after) = rest.strip_prefix(fence) {
                    if after.trim_matches([' ', '\t']).is_empty() {
                        let code = &text[content_start..lines[j].0];
                        out.push((lang.clone(), code.trim_end_matches('\n').to_string()));
                        closed = true;
                        break;
                    }
                }
            }
            j += 1;
        }
        i = if closed { j + 1 } else { i + 1 };
    }
    out
}

/// Picker rows for *found* sessions: (title, byline).
pub fn session_rows(found: &[serde_json::Value], folders: bool) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    for s in found {
        let m = s.get("meta").filter(|v| truthy(v)).cloned().unwrap_or_else(|| serde_json::json!({}));
        let mut cost = String::new();
        let cost_known = m.get("cost_known").map(truthy).unwrap_or(true);
        let usd = m.get("cost_usd").filter(|v| truthy(v)).and_then(|v| v.as_f64()).unwrap_or(0.0);
        if cost_known && usd >= 0.01 {
            let approx = if m.get("auth").and_then(|v| v.as_str()) == Some("chatgpt") { "≈" } else { "" };
            cost = format!(" · {}${:.2}", approx, usd);
        }
        let turns = s.get("turns").and_then(|v| v.as_i64()).unwrap_or(0);
        let calls = format!("{} call{}", turns, if turns != 1 { "s" } else { "" });
        let title_raw = s.get("title").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
        let title = if title_raw.is_empty() { "(no title)".to_string() } else { title_raw };
        let updated = s.get("updated").and_then(|v| v.as_f64()).unwrap_or(0.0);
        if folders {
            let cwd = s.get("cwd").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| "?".into());
            let mut where_ = short_path(Path::new(&cwd));
            if where_.chars().count() > 40 {
                let tail: String = where_.chars().skip(where_.chars().count() - 39).collect();
                where_ = format!("…{}", tail);
            }
            rows.push((fit(&title, 44), format!("{} · {} · {}{}", where_, ago(updated), calls, cost)));
        } else {
            rows.push((title, format!("{} · {}{}", ago(updated), calls, cost)));
        }
    }
    rows
}


// ---- ui.py Spinner, gutter, shimmer (Renderer's building blocks) ----

/// *text* with a slow band of light running along it, in the accent's own hue:
/// `(style, char)` fragments, style `fg:<colour>`.
pub fn shimmer_text(text: &str, now: f64, p: &serde_json::Value, theme: &str) -> Vec<(String, String)> {
    let colours = shimmer(text.chars().count(), now, p, theme == "dark");
    colours
        .into_iter()
        .zip(text.chars())
        .map(|(c, ch)| (format!("fg:{}", c), ch.to_string()))
        .collect()
}

/// One styled segment of a rendered line, as rich's `Segment` reaches `gutter`.
#[derive(Debug, Clone, PartialEq)]
pub struct Seg {
    pub text: String,
    pub style: String,
    /// Carries a background shading (kept whole, never right-trimmed away).
    pub shaded: bool,
    pub control: bool,
}

impl Seg {
    pub fn new(text: &str, style: &str) -> Self {
        Self { text: text.to_string(), style: style.to_string(), shaded: false, control: false }
    }
    pub fn shaded(text: &str, style: &str) -> Self {
        Self { text: text.to_string(), style: style.to_string(), shaded: true, control: false }
    }
}

/// Rendered *lines* beside *mark* (before the first line) and *rest* (before
/// the others; blank, mark-width spaces, by default), without padding: no
/// trailing spaces, and no blank lines above or below (rich puts them around
/// lists and tables). The Rust analogue of `gutter`: the caller supplies the
/// already-rendered lines; styles travel as strings.
pub fn gutter_lines(
    rendered: Vec<Vec<Seg>>,
    mark: &str,
    mark_style: &str,
    rest: Option<&str>,
    rest_style: &str,
) -> Vec<Vec<(String, String)>> {
    let rest_owned;
    let rest = match rest {
        Some(r) => r,
        None => {
            rest_owned = " ".repeat(cwidth(mark));
            &rest_owned
        }
    };
    let mut rows: Vec<Vec<Seg>> = Vec::new();
    for line in rendered {
        let mut segs: Vec<Seg> = line.into_iter().filter(|s| !s.control).collect();
        while matches!(segs.last(), Some(s) if s.text.trim().is_empty() && !s.shaded) {
            segs.pop();
        }
        if let Some(last) = segs.last_mut() {
            if !last.shaded {
                last.text = last.text.trim_end().to_string();
            }
        }
        rows.push(segs);
    }
    while matches!(rows.first(), Some(r) if r.is_empty()) {
        rows.remove(0);
    }
    while matches!(rows.last(), Some(r) if r.is_empty()) {
        rows.pop();
    }
    rows.iter()
        .enumerate()
        .map(|(i, segs)| {
            let (prefix, style) = if i == 0 { (mark, mark_style) } else { (rest, rest_style) };
            let mut out: Vec<(String, String)> = vec![(style.to_string(), prefix.to_string())];
            out.extend(segs.iter().filter(|s| !s.text.is_empty()).map(|s| (s.style.clone(), s.text.clone())));
            out
        })
        .collect()
}

pub const FRAMES: &str = crate::tui::SPIN;

pub fn default_spinner_paint(frame: &str, words: &str) -> String {
    format!("\x1b[35m{}\x1b[0m \x1b[2m{}\x1b[0m", frame, words)
}

/// The (frame, words) a spinner shows *elapsed* seconds in, at tick *index*.
pub fn spinner_frame(index: usize, label: &str, elapsed: f64) -> (String, String) {
    let frames: Vec<char> = FRAMES.chars().collect();
    let frame = frames[index % frames.len()].to_string();
    (frame, format!("{}… {}", label, duration(elapsed)))
}

/// The activity line for headless runs on a terminal (stderr); interactively
/// the input area shows it instead.
pub struct Spinner {
    stream: std::sync::Arc<std::sync::Mutex<Box<dyn std::io::Write + Send>>>,
    paint: std::sync::Arc<dyn Fn(&str, &str) -> String + Send + Sync>,
    pub enabled: bool,
    stop: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    thread: Option<std::thread::JoinHandle<()>>,
    pub label: Option<String>,
    pub t0: f64,
}

impl Spinner {
    pub fn new(
        stream: std::sync::Arc<std::sync::Mutex<Box<dyn std::io::Write + Send>>>,
        draw: bool,
        isatty: bool,
        paint: Option<std::sync::Arc<dyn Fn(&str, &str) -> String + Send + Sync>>,
    ) -> Self {
        Self {
            stream,
            paint: paint.unwrap_or_else(|| std::sync::Arc::new(default_spinner_paint)),
            enabled: draw && isatty,
            stop: None,
            thread: None,
            label: None,
            t0: 0.0,
        }
    }

    pub fn start(&mut self, label: &str) {
        self.stop();
        self.label = Some(label.to_string());
        self.t0 = now_secs();
        if !self.enabled {
            return;
        }
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = stop.clone();
        let stream = self.stream.clone();
        let label_owned = label.to_string();
        let t0 = self.t0;
        let paint_fn = self.paint.clone();
        self.thread = Some(std::thread::spawn(move || {
            use std::io::Write as _;
            let mut i = 0usize;
            while !flag.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_secs_f64(0.12));
                if flag.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                let (frame, words) = spinner_frame(i, &label_owned, now_secs() - t0);
                let text = format!("\r{}\x1b[K", paint_fn(&frame, &words));
                if let Ok(mut w) = stream.lock() {
                    let _ = w.write_all(text.as_bytes());
                    let _ = w.flush();
                }
                i += 1;
            }
        }));
        self.stop = Some(stop);
    }

    pub fn stop(&mut self) {
        self.label = None;
        if let (Some(handle), Some(flag)) = (self.thread.take(), self.stop.take()) {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = handle.join();
            if let Ok(mut w) = self.stream.lock() {
                use std::io::Write as _;
                let _ = w.write_all(b"\r\x1b[K");
                let _ = w.flush();
            }
        }
    }
}


// ---- ui.py JsonEvents, diff_view, discard ----

pub const JSON_SCHEMA: i32 = 1; // of the events `-p --json` prints

/// `freehand -p --json`: one JSON object per line on stdout for what the agent does.
pub struct JsonEvents<W: std::io::Write> {
    out: W,
}

impl<W: std::io::Write> JsonEvents<W> {
    pub fn new(out: W) -> Self {
        Self { out }
    }

    pub fn emit(&mut self, obj: &serde_json::Value) {
        let _ = writeln!(self.out, "{}", obj);
        let _ = self.out.flush();
    }

    pub fn call(&mut self, kind: &str, data: &serde_json::Value) {
        match kind {
            "stream" => {
                let name = match data.get("event").and_then(|v| v.as_str()) {
                    Some("response.output_text.delta") => Some("text"),
                    Some("response.reasoning_summary_text.delta") => Some("reasoning"),
                    _ => None,
                };
                if let Some(name) = name {
                    let delta = data
                        .get("data")
                        .and_then(|d| d.get("delta"))
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!(""));
                    self.emit(&serde_json::json!({"type": name, "delta": delta}));
                }
            }
            "model_call" => {
                self.emit(&serde_json::json!({
                    "type": "model_call",
                    "turn": data.get("turn").cloned().unwrap_or(serde_json::Value::Null),
                }));
            }
            "tool_start" => {
                self.emit(&serde_json::json!({
                    "type": "tool_start",
                    "name": data.get("name").cloned().unwrap_or(serde_json::Value::Null),
                    "args": data.get("args").cloned().unwrap_or(serde_json::Value::Null),
                }));
            }
            "tool_end" => {
                let result = data.get("result").map(py_str).unwrap_or_default();
                self.emit(&serde_json::json!({
                    "type": "tool_end",
                    "name": data.get("name").cloned().unwrap_or(serde_json::Value::Null),
                    "result": result,
                }));
            }
            "transcript_edit" => {
                let mut obj = serde_json::Map::new();
                obj.insert("type".into(), serde_json::json!("context_edit"));
                if let Some(d) = data.as_object() {
                    for (k, v) in d {
                        obj.insert(k.clone(), v.clone());
                    }
                }
                self.emit(&serde_json::Value::Object(obj));
            }
            "retry" | "transport_fallback" | "compaction_start" | "compaction" | "compaction_failed" => {
                let mut obj = serde_json::Map::new();
                obj.insert("type".into(), serde_json::json!(kind));
                if let Some(d) = data.as_object() {
                    for (k, v) in d {
                        obj.insert(k.clone(), v.clone());
                    }
                }
                self.emit(&serde_json::Value::Object(obj));
            }
            _ => {}
        }
    }

    pub fn close_line(&self) {}

    pub fn settle(&self, _finished: bool) {}
}

/// Expand tabs to stops of *tabsize* characters (Python `str.expandtabs`).
pub fn expand_tabs(s: &str, tabsize: usize) -> String {
    let mut out = String::new();
    let mut col = 0usize;
    for c in s.chars() {
        match c {
            '\t' => {
                let n = tabsize - (col % tabsize.max(1));
                out.extend(std::iter::repeat(' ').take(n));
                col += n;
            }
            '\n' | '\r' => {
                out.push(c);
                col = 0;
            }
            _ => {
                out.push(c);
                col += 1;
            }
        }
    }
    out
}

/// The answer to /diff, as styled chunks: a totals head, one row per file,
/// then the diff with added and removed lines shaded.
pub struct DiffView {
    pub head: Vec<(String, String)>,
    pub rows: Vec<DiffRow>,
    pub body: Vec<Vec<(String, String)>>,
}

pub struct DiffRow {
    pub mark: String,
    pub mark_style: String,
    pub name: String,
    pub added: String,
    pub removed: String,
}

pub fn file_changes(
    snaps: &mut crate::snapshots::Snapshots,
    commit: &str,
    path: &str,
) -> Result<(Vec<(String, String, String, String)>, String), crate::snapshots::SnapshotError> {
    // The files that differ between the checkpoint *commit* and now, as (status, path, lines added, lines
    // removed; "-" for a binary file), and the unified diff. *path* narrows both to a file or a folder.
    let found = snaps.diff(commit, None, 10_000_000, path, None)?;
    let count = |f: &crate::snapshots::FileDiff, key: usize| -> String {
        if f.binary {
            "-".to_string()
        } else if key == 2 {
            f.added.to_string()
        } else {
            f.deleted.to_string()
        }
    };
    let files = found
        .files
        .iter()
        .map(|f| (f.status.clone(), f.path.clone(), count(f, 2), count(f, 3)))
        .collect();
    Ok((files, found.patch))
}

pub fn diff_view(
    files: &[(String, String, String, String)],
    text: &str,
    since: &str,
    width: usize,
) -> DiffView {
    let is_count = |x: &str| !x.is_empty() && x.chars().all(|c| c.is_ascii_digit());
    let count = |idx: usize| -> i64 {
        files
            .iter()
            .map(|f| if idx == 2 { &f.2 } else { &f.3 })
            .filter(|x| is_count(x))
            .map(|x| x.parse::<i64>().unwrap_or(0))
            .sum()
    };
    let head = vec![
        ("dim".to_string(), format!("{} file{} changed {} · ", files.len(), if files.len() != 1 { "s" } else { "" }, since)),
        ("ok".to_string(), format!("+{}", count(2))),
        (String::new(), " ".into()),
        ("err".to_string(), format!("−{}", count(3))),
    ];
    let mut rows = Vec::new();
    for (status, name, added, removed) in files {
        let (mark, colour) = match status.as_str() {
            "A" => ("A", "ok"),
            "D" => ("D", "err"),
            _ => (status.as_str(), "warn"),
        };
        let binary = !is_count(added);
        rows.push(DiffRow {
            mark: mark.to_string(),
            mark_style: colour.to_string(),
            name: name.clone(),
            added: if binary {
                "binary".into()
            } else if added != "0" {
                format!("+{}", added)
            } else {
                String::new()
            },
            removed: if binary || removed == "0" {
                String::new()
            } else {
                format!("−{}", removed)
            },
        });
    }
    let mut body: Vec<Vec<(String, String)>> = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut shown = 0usize;
    for line in &lines {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            let name = rest.split_once(" b/").map(|(_, after)| after).unwrap_or(rest);
            body.push(vec![("diff.file".to_string(), format!("\n{}\n", name))]);
            continue;
        }
        if ["index ", "--- ", "+++ ", "new file mode", "deleted file mode", "old mode", "new mode",
            "similarity index"]
        .iter()
        .any(|p| line.starts_with(p))
        {
            continue;
        }
        shown += 1;
        if shown > DIFF_LINES {
            let left = lines.iter().filter(|l| matches!(l.chars().next(), Some('+' | '-' | ' ' | '@'))).count() as i64
                - DIFF_LINES as i64;
            body.push(vec![(
                "dim".to_string(),
                format!("… about {} more lines · /diff PATH shows one file or folder\n", left.max(1)),
            )]);
            break;
        }
        let cut = fit(&expand_tabs(line, 4), width.max(20));
        if line.starts_with("@@") {
            body.push(vec![("diff.hunk".to_string(), format!("{}\n", cut))]);
        } else if line.starts_with('+') || line.starts_with('-') {
            let kind = if line.starts_with('+') { "diff.add" } else { "diff.del" };
            let first = cut.chars().next().map(|c| c.to_string()).unwrap_or_default();
            let rest: String = cut.chars().skip(1).collect();
            let pad = " ".repeat(width.saturating_sub(cwidth(&cut)));
            body.push(vec![
                (format!("{}.sign", kind), first),
                (kind.to_string(), format!("{}{}", rest, pad)),
                (String::new(), "\n".into()),
            ]);
        } else {
            let style = if line.starts_with('\\') || line.starts_with("Binary") { "dim" } else { "" };
            body.push(vec![(style.to_string(), format!("{}\n", cut))]);
        }
    }
    // right_crop(1): the last line's break, not its shading
    if let Some(last_chunk) = body.last_mut() {
        if let Some(last_frag) = last_chunk.last_mut() {
            if last_frag.1.ends_with('\n') {
                last_frag.1.pop();
            }
        }
    }
    DiffView { head, rows, body }
}

/// Where the trace of a run rooted at *root* goes (upstream `calltrace.trace_dir`):
/// beside it, never inside.
pub fn trace_dir_for(root: &Path) -> std::path::PathBuf {
    let parent = root.parent().unwrap_or_else(|| Path::new(""));
    if parent.file_name().map(|n| n == "sessions").unwrap_or(false) {
        let grandparent = parent.parent().unwrap_or_else(|| Path::new(""));
        return grandparent.join("trace").join(root.file_name().unwrap_or_default());
    }
    parent.join(format!(".{}.trace", root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()))
}

/// Remove a session that was never used, with its call trace.
pub fn discard(d: &Path) {
    let _ = std::fs::remove_dir_all(d);
    let _ = std::fs::remove_dir_all(trace_dir_for(d));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_size_text() {
        assert_eq!(size_text(500), "500 B");
        assert_eq!(size_text(1536), "1.5 KB");
        assert_eq!(size_text(1024 * 1024), "1.0 MB");
        assert_eq!(size_text(1024 * 1024 * 1024), "1.0 GB");
    }

    #[test]
    fn test_kfmt() {
        assert_eq!(kfmt(500.0), "500");
        assert_eq!(kfmt(1500.0), "1.5K");
        assert_eq!(kfmt(1_500_000.0), "1.5M");
    }

    #[test]
    fn test_past_tense() {
        // Same logic as upstream Python: rstrip/g-strip + ed or +d/+ed
        assert_eq!(past_tense("billing"), "billinged");
        assert_eq!(past_tense("write"), "writed");
        assert_eq!(past_tense("billed"), "billeded");
    }

    #[test]
    fn test_service_text() {
        let cfg = serde_json::json!({"provider": "openai-responses", "auth": "chatgpt"});
        assert_eq!(service_text(&cfg, ""), "ChatGPT");

        let cfg = serde_json::json!({"provider": "github-copilot", "auth": "auto"});
        assert_eq!(service_text(&cfg, ""), "GitHub Copilot");

        let cfg = serde_json::json!({"provider": "anthropic", "auth": "api_key"});
        assert_eq!(service_text(&cfg, ""), "Anthropic");
    }

    #[test]
    fn test_command_kind() {
        assert_eq!(command_kind("grep -r foo"), "search");
        assert_eq!(command_kind("cat file.txt"), "read");
        assert_eq!(command_kind("ls -la"), "list");
        assert_eq!(command_kind("echo hello > file.txt"), "run");
        assert_eq!(command_kind("unknown"), "run");
    }

    #[test]
    fn test_cwidth() {
        assert_eq!(cwidth("hello"), 5);
        assert_eq!(cwidth(""), 0);
        // ASCII chars are width 1
        assert_eq!(cwidth("abc"), 3);
        // Note: CJK/emoji tests would need specific chars
    }

    #[test]
    fn test_pad() {
        assert_eq!(pad("hi", 5), "hi   ");
        assert_eq!(pad("hello", 3), "hello"); // no truncation
        assert_eq!(pad("", 3), "   ");
    }

    #[test]
    fn test_fit() {
        assert_eq!(fit("hello", 10), "hello"); // no cut
        assert_eq!(fit("hello", 5), "hello"); // fits exactly
        assert_eq!(fit("hello world", 5), "hell…"); // cuts to "hell" + "…" = 5 cells
        assert_eq!(fit("hi", 3), "hi"); // fits
    }

    #[test]
    fn test_cells() {
        assert_eq!(cells("hello world", 0, 5), "hello");
        assert_eq!(cells("hello world", 6, 11), "world");
        assert_eq!(cells("hello", 2, 4), "ll");
        assert_eq!(cells("abc", 5, 10), ""); // out of bounds
    }

    #[test]
    fn test_highlight() {
        let frags = vec![("style1".to_string(), "hello".to_string()), ("style2".to_string(), "world".to_string())];
        let result = highlight(&frags, 1, 4, " mark");
        assert_eq!(result.len(), 10); // 5 + 5 chars
        // Check style for cells 1-3 (0-indexed): h(0) e(1) l(2) l(3) o(4) w(5) o(6) r(7) l(8) d(9)
        assert_eq!(result[0], ("style1".to_string(), "h".to_string())); // cell 0
        assert_eq!(result[1], ("style1 mark".to_string(), "e".to_string())); // cell 1
        assert_eq!(result[2], ("style1 mark".to_string(), "l".to_string())); // cell 2
        assert_eq!(result[3], ("style1 mark".to_string(), "l".to_string())); // cell 3
        assert_eq!(result[4], ("style1".to_string(), "o".to_string())); // cell 4
    }

    #[test]
    fn test_wrap() {
        assert_eq!(wrap("hello world", 11), vec!["hello world"]);
        assert_eq!(wrap("hello world", 5), vec!["hello", "world"]);
        assert_eq!(wrap("a b c", 3), vec!["a b", "c"]);
        assert_eq!(wrap("", 10), vec![""]);
        // Long word gets cut
        assert_eq!(wrap("aaaaaaaaaa", 5), vec!["aaaaa", "aaaaa"]);
    }

    #[test]
    fn test_duration() {
        assert_eq!(duration(30.0), "30s");
        assert_eq!(duration(90.0), "1m 30s");
        assert_eq!(duration(3600.0), "1h 00m");
        assert_eq!(duration(3661.0), "1h 01m");
        assert_eq!(duration(7200.0), "2h 00m");
    }

    #[test]
    fn test_blend() {
        assert_eq!(blend("#000000", "#ffffff", 0.0), "#000000");
        assert_eq!(blend("#000000", "#ffffff", 1.0), "#ffffff");
        assert_eq!(blend("#ff0000", "#0000ff", 0.5), "#800080");
    }

    #[test]
    fn test_ease() {
        assert!((ease(0.0) - 0.0).abs() < 1e-9);
        assert!((ease(1.0) - 1.0).abs() < 1e-9);
        assert!((ease(0.5) - 0.5).abs() < 1e-9);
    }

    #[test]
    fn test_bar_width() {
        assert_eq!(bar_width(50, "line"), 0);
        assert_eq!(bar_width(80, "line"), 12);
        assert_eq!(bar_width(95, "line"), 16);
        assert_eq!(bar_width(120, "line"), 24);
        assert_eq!(bar_width(150, "line"), 32);
        assert_eq!(bar_width(80, "wide"), 16);
        assert_eq!(bar_width(150, "wide"), 48);
    }

    #[test]
    fn test_ramp() {
        let stops = vec!["#000000".to_string(), "#ffffff".to_string()];
        assert_eq!(ramp(&stops, 0.0), "#000000");
        assert_eq!(ramp(&stops, 1.0), "#ffffff");
        assert_eq!(ramp(&stops, 0.5), "#808080");
    }

    #[test]
    fn test_tint() {
        // tint towards accent should return a valid hex colour
        let result = tint("#888888", "#ff0000", 0.5, 0.0);
        assert!(result.starts_with('#'));
        assert_eq!(result.len(), 7);
    }

    #[test]
    fn test_cell_style() {
        let c = Cell::new("x");
        assert_eq!(c.style(), "");
        let c = Cell::with_fg("y", "#ff0000");
        assert_eq!(c.style(), "fg:#ff0000");
        let c = Cell { ch: "z".into(), fg: Some("#00ff00".into()), bg: Some("#000000".into()), bold: true };
        assert_eq!(c.style(), "fg:#00ff00 bg:#000000 bold");
    }

    #[test]
    fn test_bar_and_footer() {
        let p: serde_json::Value = PALETTES.iter().find(|(n, _)| *n == "dark").unwrap().1.clone();
        let cells = bar(50.0, 10, &p, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, "line");
        assert_eq!(cells.len(), 10);
        assert!(cells.iter().all(|c| c.ch == "━"));
        // at 50% the last filled cell is index 4 (0-based)
        assert!(cells[4].fg.is_some());
        let foot = footer(0.5, 10, &p, "line");
        // bar(10) + space + " 50%" (4 chars)
        assert_eq!(foot.len(), 15);
        let blk = bar(50.0, 10, &p, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, "block");
        assert_eq!(blk.len(), 10);
        assert!(blk.iter().all(|c| c.ch == "█" || PARTS.contains(c.ch.as_str())));
    }

    #[test]
    fn test_slam_edge() {
        let s = Slam::new(0.8, 0.1, "", Some(0.0), true);
        assert!((s.edge(0.0) - 80.0).abs() < 1e-9); // before ARM: at a
        assert!((s.edge(15.0) - 80.0).abs() < 1e-9);
        // after HIT, edge settles near b=10
        let e_late = s.edge(HIT + 200.0);
        assert!((e_late - 10.0).abs() < 0.5);
        assert_eq!(s.doing, "The model is editing its own context");
        assert_eq!(s.sparks.len(), 24);
        let u = Slam::new(0.5, 0.25, "", Some(0.0), false);
        assert_eq!(u.doing, "Loading your edited context");
    }

    #[test]
    fn test_stage_shape() {
        let p: serde_json::Value = PALETTES.iter().find(|(n, _)| *n == "dark").unwrap().1.clone();
        let s = Slam::new(0.8, 0.1, "note", Some(1000.0), true);
        // t0 + tiny travel: rows are STAGE_ROWS x width
        let rows = stage(&s, 80, &p, (20, 24), Some(1000.0), "line");
        assert_eq!(rows.len(), STAGE_ROWS);
        assert!(rows.iter().all(|r| r.len() == 80));
        // completed slam: clock past TOTAL
        let late = stage(&s, 80, &p, (20, 24), Some(1000.0 + TOTAL / FPS + 1.0), "line");
        assert_eq!(late.len(), STAGE_ROWS);
    }

    #[test]
    fn test_label_text_cut_at_80() {
        let long = "x".repeat(80);
        let entry = serde_json::json!({"label": long});
        assert_eq!(label_text(&entry).chars().count(), 81);
        assert!(label_text(&entry).ends_with('…'));
        let done = serde_json::json!({"label": format!("{}…", "x".repeat(79))});
        assert_eq!(label_text(&done).chars().count(), 80);
        assert_eq!(label_text(&serde_json::json!({})), "");
    }

    #[test]
    fn test_urlparse_host() {
        assert_eq!(urlparse_host(Some("https://api.openai.com/v1")), "api.openai.com");
        assert_eq!(urlparse_host(Some("http://localhost:11434/v1")), "localhost:11434");
        assert_eq!(urlparse_host(Some("")), "the server");
        assert_eq!(urlparse_host(None), "the server");
        assert_eq!(urlparse_host(Some("not a url")), "the server");
    }

    #[test]
    fn test_models_key_and_scope() {
        let cfg = serde_json::json!({"provider": "anthropic", "api_base": "https://api.anthropic.com"});
        assert_eq!(
            models_key(&cfg),
            vec!["anthropic".to_string(), "https://api.anthropic.com".to_string(), "".to_string(), "auto".to_string()]
        );
        let scope1 = models_scope(&cfg);
        assert_eq!(scope1.len(), 64);
        assert_eq!(scope1, models_scope(&cfg));
        let other = serde_json::json!({"provider": "openai-chat"});
        assert_ne!(scope1, models_scope(&other));
        let gw = serde_json::json!({"gateway": {"api_base": "https://gw.example/v1", "api_key_env": "GW_KEY"}});
        let key = models_key(&gw);
        assert_eq!(key[0], "gateway");
        assert_eq!(key[1], "https://gw.example/v1");
        assert!(key[3].contains("\"api_base\": \"https://gw.example/v1\""));
    }

    #[test]
    fn test_effort_labels() {
        assert_eq!(effort_label("none", &["none".into(), "high".into()]), "off");
        assert_eq!(effort_label("high", &["none".into(), "high".into()]), "on");
        assert_eq!(effort_label("low", &["low".into()]), "low");
        assert_eq!(efforts_text(&["low".into()]), "low");
        assert_eq!(efforts_text(&["low".into(), "high".into()]), "low or high");
        assert_eq!(
            efforts_text(&["none".into(), "high".into()]),
            "off or on"
        );
    }

    #[test]
    fn test_code_blocks() {
        let text = "before\n```rust\nlet x = 1;\n```\nmiddle\n~~~\nplain\n~~~\nafter\n";
        assert_eq!(
            code_blocks(text),
            vec![("rust".to_string(), "let x = 1;".to_string()), ("".to_string(), "plain".to_string())]
        );
        // unclosed fence yields nothing; 4-space indent is not a fence
        assert_eq!(code_blocks("```rust\nnever closed\n"), Vec::<(String, String)>::new());
        assert_eq!(code_blocks("    ```rust\nx\n    ```\n"), Vec::<(String, String)>::new());
        // backtick fence's language cannot contain a backtick
        assert_eq!(code_blocks("```ru`st\nx\n```\n"), Vec::<(String, String)>::new());
    }

    #[test]
    fn test_session_rows() {
        let found = vec![serde_json::json!({
            "meta": {"cost_usd": 1.234, "auth": "chatgpt"},
            "turns": 3, "title": "Hello", "updated": 0.0,
        })];
        let rows = session_rows(&found, false);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "Hello");
        assert!(rows[0].1.contains("3 calls · ≈$1.23"), "{}", rows[0].1);
        let bare = vec![serde_json::json!({"meta": {"cost_usd": 0.001}, "turns": 1, "title": "", "updated": 0.0})];
        let rows = session_rows(&bare, false);
        assert_eq!(rows[0].0, "(no title)");
        assert!(rows[0].1.contains("1 call ·") || rows[0].1.ends_with("1 call"), "{}", rows[0].1);
        assert!(!rows[0].1.contains('$'));
    }

    #[test]
    fn test_bash_parts_upstream() {
        assert_eq!(bash_parts("out\n[exit 0, 1.2s]"), ("out".to_string(), true, "1.2s".to_string()));
        assert_eq!(
            bash_parts("out\nerr\n[exit 1, 0.2s]"),
            ("out\nerr".to_string(), false, "exit 1 · 0.2s".to_string())
        );
        assert_eq!(bash_parts("plain"), ("plain".to_string(), false, "not run".to_string()));
        assert_eq!(bash_parts("[exit 0, 0.1s]"), ("".to_string(), true, "0.1s".to_string()));
        assert_eq!(bash_parts("[stopped]"), ("".to_string(), false, "stopped".to_string()));
        assert_eq!(bash_parts(""), ("".to_string(), false, "not run".to_string()));
    }

    fn renderer_at(width: usize) -> Renderer {
        Renderer::new(width, 24, false, "titles", Path::new("/tmp"))
    }

    #[test]
    fn test_renderer_doing_and_title() {
        let mut r = renderer_at(80);
        assert_eq!(r.doing(100.0), "Thinking");
        r.phase = Some("writing".to_string());
        assert_eq!(r.doing(100.0), "Writing");
        // waiting-for-server note only while thinking, unheard, past WAIT_NOTE_S
        r.phase = Some("thinking".to_string());
        r.phase_t0 = 0.0;
        r.heard = false;
        assert_eq!(r.doing(100.0), "Waiting for the server to answer");
        r.heard = true;
        assert_eq!(r.doing(100.0), "Thinking");
        // retry countdown
        r.retrying = Some("connection cut: slow".to_string());
        r.retry_until = 110.0;
        assert_eq!(r.doing(100.0), "Retrying in 10s · connection cut: slow");
        r.retry_until = 99.0;
        assert_eq!(r.doing(100.0), "Retrying now · connection cut: slow");
        r.retrying = None;
        // bold title from the reasoning summary wins over the phase word
        r.summary = "**Clarifying the ask**  because reasons".to_string();
        r.find_title(false);
        assert_eq!(r.title.as_deref(), Some("Clarifying the ask"));
        assert_eq!(r.doing(100.0), "Clarifying the ask");
        // settle prints the past-tense line in titles mode
        r.settle(true);
        let lines = r.take_lines();
        assert!(lines.iter().any(|l| l.starts_with(" ◇ ")), "{lines:?}");
        assert_eq!(r.title, None);
    }

    #[test]
    fn test_renderer_stream_reply_blocks() {
        let mut r = renderer_at(80);
        r.call("model_call", &serde_json::json!({}));
        r.call("stream", &serde_json::json!({"event": "response.output_text.delta", "data": {"delta": "Hello "}}));
        r.call("stream", &serde_json::json!({"event": "response.output_text.delta", "data": {"delta": "world\n\n\nsecond para\n"}}));
        r.call("stream", &serde_json::json!({"event": "response.completed", "data": {}}));
        let lines = r.take_lines();
        assert!(lines.iter().any(|l| l.contains("Hello world")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("second para")), "{lines:?}");
        // first reply line hangs off a branch; later blocks a pipe
        assert!(lines.iter().any(|l| l.starts_with(BRANCH)), "{lines:?}");
        assert_eq!(r.stream_chars, "Hello world\n\n\nsecond para\n".chars().count());
    }

    #[test]
    fn test_renderer_live_flushes_completed_lines() {
        let mut r = Renderer::new(80, 24, true, "titles", Path::new("/tmp"));
        r.call("model_call", &serde_json::json!({}));
        r.call("stream", &serde_json::json!({"event": "response.output_text.delta", "data": {"delta": "first line\n"}}));
        // A completed line is out before the paragraph (or the response) ends.
        let lines = r.take_lines();
        assert!(lines.iter().any(|l| l.contains("first line")), "{lines:?}");
        assert!(lines.iter().any(|l| l.starts_with(BRANCH)), "{lines:?}");
        r.call("stream", &serde_json::json!({"event": "response.output_text.delta", "data": {"delta": "second line\n"}}));
        let lines = r.take_lines();
        assert!(lines.iter().any(|l| l.contains("second line")), "{lines:?}");
        // No blank separator line between live lines of one reply.
        assert!(!lines.iter().any(|l| l == PIPE), "{lines:?}");
        r.call("stream", &serde_json::json!({"event": "response.output_text.delta", "data": {"delta": "\nthird para\n"}}));
        let lines = r.take_lines();
        assert!(lines.iter().any(|l| l == PIPE), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("third para")), "{lines:?}");
        r.call("stream", &serde_json::json!({"event": "response.completed", "data": {}}));
        let rest = r.take_lines();
        assert!(!rest.iter().any(|l| l.contains("first line") || l.contains("second line")), "{rest:?}");
    }

    #[test]
    fn test_renderer_code_fence_stays_together() {
        let mut r = renderer_at(80);
        r.write("before\n```rust\nlet x = 1;\n\nlet y = 2;\n```\nafter\n", "text");
        r.close_line();
        let lines = r.take_lines();
        let joined = lines.join("\n");
        assert!(joined.contains("let x = 1;"), "{joined}");
        assert!(joined.contains("let y = 2;"), "{joined}");
        assert!(joined.contains("before"), "{joined}");
        assert!(joined.contains("after"), "{joined}");
        assert_eq!(r.fence, false);
    }

    #[test]
    fn test_renderer_retry_status() {
        let mut r = renderer_at(80);
        r.partial = "half a reply".to_string();
        r.open = Some("text".to_string());
        let data = serde_json::json!({
            "reason": "connection refused", "attempt": 2, "max_retries": 5, "wait_s": 1.5
        });
        r.retry(data.as_object().unwrap(), false);
        assert_eq!(
            r.retrying.as_deref(),
            Some("connection refused: is the server running at the server? · stream retry 2/5")
        );
        let lines = r.take_lines();
        assert!(lines.iter().any(|l| l.contains("retrying in 1.5s (retry 2/5)")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("cut off")), "{lines:?}");
        assert_eq!(r.open, None);
    }

    #[test]
    fn test_renderer_tool_header_and_output() {
        let mut r = renderer_at(80);
        let args = serde_json::json!({"command": "ls -la\nsecond line", "timeout_s": 30});
        r.tool_start("bash", args.as_object().unwrap().clone());
        let lines = r.take_lines();
        assert!(lines.iter().any(|l| l.starts_with(BRANCH) && l.contains("$ ls -la")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("+1 line") && l.contains("timeout 30s")), "{lines:?}");
        // non-live tool_end: no header line, output with status when failed
        r.tool_end("bash", args.as_object().unwrap(), "oops\n[exit 2, 0.3s]");
        let lines = r.take_lines();
        assert!(lines.iter().any(|l| l.contains("oops")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("exit 2 · 0.3s")), "{lines:?}");
        assert!(!lines.iter().any(|l| l.contains("$ ls")), "{lines:?}");
    }

    #[test]
    fn test_renderer_output_truncation() {
        let mut r = renderer_at(80);
        let body: Vec<String> = (0..20).map(|i| format!("l{i}")).collect();
        r.output_lines(&body.join("\n"), "", INDENT, 6);
        let lines = r.take_lines();
        // head 3 + … +N + tail 2, each elbow-prefixed
        assert_eq!(lines.len(), 6, "{lines:?}");
        assert!(lines[3].contains("… +15 lines"), "{lines:?}");
        assert!(lines[5].contains("l19"), "{lines:?}");
    }

    #[test]
    fn test_renderer_group_summary() {
        let mut r = Renderer::new(80, 24, true, "titles", Path::new("/tmp"));
        let a1 = serde_json::json!({"command": "true"});
        let a2 = serde_json::json!({"command": "false"});
        r.tool_start("bash", a1.as_object().unwrap().clone());
        r.tool_start("bash", a2.as_object().unwrap().clone());
        r.tool_end("bash", a1.as_object().unwrap(), "\n[exit 0, 0.1s]");
        r.tool_end("bash", a2.as_object().unwrap(), "boom\n[exit 1, 0.2s]");
        r.take_lines();
        r.end_group();
        let lines = r.take_lines();
        assert!(lines.iter().any(|l| l.contains("Ran 2 shell commands") || l.contains("2 shell commands")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("1 failed")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("boom")), "{lines:?}");
    }

    #[test]
    fn test_close_matches_difflib_order() {
        let pool: Vec<String> =
            ["ape", "applepie", "peach", "pinnaple"].iter().map(|s| s.to_string()).collect();
        assert_eq!(close_matches("apple", &pool, 3, 0.4), vec!["applepie", "ape", "pinnaple"]);
        assert!(close_matches("zzzz", &pool, 3, 0.4).is_empty());
        assert_eq!(close_matches("apple", &pool, 3, 0.99), Vec::<String>::new());
        assert_eq!(close_matches("ape", &pool, 1, 0.0), vec!["ape"]);
    }

    #[test]
    fn test_plan_signs_gates() {
        // non-responses provider never signs
        assert!(!plan_signs(&serde_json::json!({"provider": "anthropic", "auth": "chatgpt"})));
        // explicit auth mode: chatgpt asks outright (provider responses)
        assert!(plan_signs(&serde_json::json!({"provider": "openai-responses", "auth": "chatgpt"})));
        assert!(!plan_signs(&serde_json::json!({"provider": "openai-responses", "auth": "api_key"})));
        // auto mode off the official address: never
        assert!(!plan_signs(&serde_json::json!({
            "provider": "openai-responses", "auth": "auto", "api_base": "http://localhost:11434/v1"
        })));
    }

    #[test]
    fn test_fetch_models_no_key_paths() {
        // anthropic without a key: guidance, no network
        std::env::remove_var("UI_TEST_ANTHROPIC_KEY_XYZ");
        let cfg = serde_json::json!({
            "provider": "anthropic", "api_base": "https://api.anthropic.com",
            "api_key_env": "UI_TEST_ANTHROPIC_KEY_XYZ",
        });
        let err = fetch_models(&cfg).unwrap_err();
        assert!(matches!(err, ModelsError::Guidance(ref m) if m.contains("UI_TEST_ANTHROPIC_KEY_XYZ")), "{err:?}");
        // unknown provider without key and not listable: empty, no network.
        // (openai-responses at a custom base, auth auto, no key env set)
        let cfg2 = serde_json::json!({
            "provider": "openai-responses", "api_base": "http://localhost:9/v1",
            "api_key_env": "UI_TEST_ANTHROPIC_KEY_XYZ", "auth": "auto",
        });
        assert_eq!(fetch_models(&cfg2).unwrap(), Vec::<String>::new());
        // google auth: guidance
        let cfg3 = serde_json::json!({"provider": "openai-chat", "auth": "google"});
        assert!(matches!(fetch_models(&cfg3).unwrap_err(), ModelsError::Guidance(_)));
    }

    #[test]
    fn test_spinner_frame_and_paint() {
        let frames: Vec<char> = FRAMES.chars().collect();
        assert_eq!(frames.len(), 6);
        let (f0, w0) = spinner_frame(0, "Thinking", 3.0);
        assert_eq!(f0, frames[0].to_string());
        assert_eq!(w0, "Thinking… 3s");
        let (f6, _) = spinner_frame(6, "x", 65.0);
        assert_eq!(f6, frames[0].to_string());
        assert_eq!(default_spinner_paint("◜", "wait… 1s"), "\x1b[35m◜\x1b[0m \x1b[2mwait… 1s\x1b[0m");
    }

    #[test]
    fn test_spinner_disabled_writes_nothing() {
        use std::io::Write as _;
        struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Sink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().write_all(buf)?;
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let stream: std::sync::Arc<std::sync::Mutex<Box<dyn std::io::Write + Send>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Box::new(Sink(buf.clone()))));
        let mut spinner = Spinner::new(stream, true, false, None);
        assert!(!spinner.enabled);
        spinner.start("Thinking");
        assert_eq!(spinner.label.as_deref(), Some("Thinking"));
        spinner.stop();
        assert_eq!(spinner.label, None);
        assert!(buf.lock().unwrap().is_empty());
    }

    #[test]
    fn test_gutter_lines_trim_and_prefix() {
        let rendered = vec![
            vec![Seg::new("", "")],
            vec![Seg::new("hello  ", "text"), Seg { text: "x".into(), style: "ctrl".into(), shaded: false, control: true }],
            vec![Seg::new("   ", "")],
            vec![Seg::new("world", "dim")],
            vec![Seg::new("", "")],
        ];
        let out = gutter_lines(rendered, "├─ ", "rule", None, "rule");
        assert_eq!(out.len(), 3);
        assert_eq!(out[0][0], ("rule".to_string(), "├─ ".to_string()));
        assert_eq!(out[0][1], ("text".to_string(), "hello".to_string()));
        // rest defaults to mark-width spaces; the middle blank row is kept
        assert_eq!(out[1], vec![("rule".to_string(), "   ".to_string())]);
        assert_eq!(out[2][0], ("rule".to_string(), "   ".to_string()));
        assert_eq!(out[2][1], ("dim".to_string(), "world".to_string()));
    }

    #[test]
    fn test_shimmer_text_fragments() {
        let p: serde_json::Value = PALETTES.iter().find(|(n, _)| *n == "dark").unwrap().1.clone();
        let frags = shimmer_text("abc", 0.0, &p, "dark");
        assert_eq!(frags.len(), 3);
        assert!(frags.iter().all(|(st, _)| st.starts_with("fg:")));
        assert_eq!(frags.iter().map(|(_, t)| t.as_str()).collect::<String>(), "abc");
    }

    #[test]
    fn test_json_events_shapes() {
        let mut ev = JsonEvents::new(Vec::<u8>::new());
        ev.call("stream", &serde_json::json!({"event": "response.output_text.delta", "data": {"delta": "hi"}}));
        ev.call("stream", &serde_json::json!({"event": "response.created", "data": {}}));
        ev.call("model_call", &serde_json::json!({"turn": 2}));
        ev.call("tool_end", &serde_json::json!({"name": "bash", "result": "ok"}));
        ev.call("transcript_edit", &serde_json::json!({"items": 3}));
        ev.call("retry", &serde_json::json!({"reason": "cut"}));
        ev.call("mystery", &serde_json::json!({}));
        ev.close_line();
        ev.settle(true);
        let text = String::from_utf8(ev.out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0], "{\"type\":\"text\",\"delta\":\"hi\"}");
        assert_eq!(lines[1], "{\"type\":\"model_call\",\"turn\":2}");
        assert!(lines[2].contains("\"result\":\"ok\""));
        assert!(lines[3].contains("\"type\":\"context_edit\"") && lines[3].contains("\"items\":3"));
        assert!(lines[4].contains("\"type\":\"retry\"") && lines[4].contains("\"reason\":\"cut\""));
    }

    #[test]
    fn test_expand_tabs() {
        assert_eq!(expand_tabs("a\tb", 4), "a   b");
        assert_eq!(expand_tabs("abcd\te", 4), "abcd    e");
        assert_eq!(expand_tabs("a\tb\nc\td", 4), "a   b\nc   d");
    }

    #[test]
    fn test_diff_view_rows_and_body() {
        let files = vec![
            ("A".to_string(), "new.rs".to_string(), "3".to_string(), "0".to_string()),
            ("M".to_string(), "old.rs".to_string(), "-".to_string(), "-".to_string()),
            ("D".to_string(), "gone.rs".to_string(), "0".to_string(), "2".to_string()),
        ];
        let text = "diff --git a/new.rs b/new.rs\nnew file mode 100644\nindex 000..111\n--- /dev/null\n+++ b/new.rs\n@@ -0,0 +1,3 @@\n+one\n+two\n context\n-old\n\\ No newline\n";
        let view = diff_view(&files, text, "since lunch", 40);
        let head_text: String = view.head.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(head_text, "3 files changed since lunch · +3 −2");
        assert_eq!(view.rows.len(), 3);
        assert_eq!((view.rows[0].mark.as_str(), view.rows[0].added.as_str()), ("A", "+3"));
        assert_eq!(view.rows[1].added, "binary");
        assert_eq!(view.rows[1].removed, "");
        assert_eq!((view.rows[2].mark.as_str(), view.rows[2].removed.as_str()), ("D", "−2"));
        let body_text: String = view.body.iter().flatten().map(|(_, t)| t.as_str()).collect();
        assert!(body_text.contains("\nnew.rs\n"), "{body_text:?}");
        assert!(body_text.contains("@@ -0,0 +1,3 @@"));
        assert!(body_text.contains("+one"));
        assert!(!body_text.contains("index 000"));
        assert!(!body_text.ends_with('\n')); // right_crop(1)
        let add_styles: Vec<&str> = view.body[3].iter().map(|(s, _)| s.as_str()).collect();
        assert!(add_styles.contains(&"diff.add.sign"), "{add_styles:?}");
    }

    #[test]
    fn test_discard_and_trace_dir() {
        let base = std::env::temp_dir().join(format!("freehand-ui-test-{}", std::process::id()));
        let session = base.join("sessions").join("s1");
        std::fs::create_dir_all(&session).unwrap();
        let trace = base.join("trace").join("s1");
        std::fs::create_dir_all(&trace).unwrap();
        std::fs::write(session.join("meta.json"), "{}").unwrap();
        assert_eq!(trace_dir_for(&session), trace);
        assert_eq!(
            trace_dir_for(Path::new("/tmp/work/run1")),
            Path::new("/tmp/work/.run1.trace")
        );
        discard(&session);
        assert!(!session.exists());
        assert!(!trace.exists());
        let _ = std::fs::remove_dir_all(&base);
    }
}
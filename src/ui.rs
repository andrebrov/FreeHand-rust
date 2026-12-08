use crate::agent::Agent;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use std::path::Path;

pub const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

pub const ALIASES: &[(&str, &str)] = &[
    ("/exit", "/quit"),
    ("/clear", "/new"),
    ("/branch", "/fork"),
];

pub const GATEWAY_DOC: &str = "https://github.com/microsoft/FreeHand/blob/main/docs/gateway.md";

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

pub fn compaction_note(data: &serde_json::Value) -> String {
    let items = data.get("items").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
    format!("[compaction: {} items]", items)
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
    let path = data.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let op = data.get("op").and_then(|v| v.as_str()).unwrap_or("");
    format!("[{} {}]", op, path)
}

pub fn viewed_note(viewed: &[serde_json::Value]) -> String {
    format!("[viewed {} files]", viewed.len())
}

pub fn cost_text(agent: &Agent, long: bool) -> String {
    let cost = agent.meta.cost_usd;
    if long {
        format!("${:.4}", cost)
    } else {
        kfmt(cost * 100.0) + "¢"
    }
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
    if let Some(est) = agent.context_est {
        if est > 0 {
            return Some(agent.meta.last_context_tokens as f64 / est as f64);
        }
    }
    None
}

pub fn footer_parts(agent: &Agent) -> (String, String) {
    let status = status_text(agent);
    let cost = cost_text(agent, true);
    (status, cost)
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

use once_cell::sync::Lazy;
use regex::Regex;

static WRITES: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r">>?\s*\S|\btee\b|\bsed\s+(-i|\s*-i\s+\S+)").unwrap()
});

pub fn summary_text(commands: &[String], active: bool) -> Text {
    let mut lines: Vec<Line> = Vec::new();
    for (i, cmd) in commands.iter().enumerate() {
        if i > 0 {
            lines.push(Line::from(Span::styled(" | ", Style::default().fg(Color::DarkGray))));
        }
        let style = if active {
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };
        lines.push(Line::from(Span::styled(cmd, style)));
    }
    Text::from(lines)
}

pub fn plain_line(line: &str) -> String {
    let escapes = regex::Regex::new(r"\x1b\[[0-9;?<>=]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[()][A-Z0-9]").unwrap();
    escapes.replace_all(line, "").to_string()
}

pub fn paste_lines(data: &str) -> usize {
    data.lines().count()
}

const STOPPED: &str = "[stopped]";

pub fn bash_parts(result: &str) -> (String, bool, String) {
    let stopped = result.trim_end() == STOPPED;
    let output = result.trim_end_matches(STOPPED).trim_end().to_string();
    (output, stopped, "".into())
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

/// A run of shell commands is summed up by kind: what it searched, read and listed, and what else it ran.
pub const KINDS: &[(&str, (&str, &str, &str, &str))] = &[
    ("search", ("Searching for", "Searched for", "pattern", "patterns")),
    ("read", ("Reading", "Read", "file", "files")),
    ("list", ("Listing", "Listed", "directory", "directories")),
    ("run", ("Running", "Ran", "shell command", "shell commands")),
];

/// A renderable built when it is drawn, at the width it is drawn at.
pub struct Deferred {
    pub build: Box<dyn Fn() -> String>,
    pub redraw: Option<Box<dyn Fn()>>,
    pub tag: String,
}

impl Deferred {
    pub fn bind(&mut self, redraw: Box<dyn Fn()>) {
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
}
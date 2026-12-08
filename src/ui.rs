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

/// Color theme palettes (mapping to upstream FreeHand `style.PALETTES`).
pub static PALETTES: Lazy<Vec<(&'static str, serde_json::Value)>> = Lazy::new(|| {
    vec![
        ("dark", serde_json::json!({
            "accent": "#A48BFF", "text": "#F5F5F2", "dim": "#9C9CA1", "rule": "#55555C", "ok": "#5CC98B",
            "err": "#FF6B6B", "warn": "#F2B84B", "code": "#8FB6FF", "shell": "#FF4D8D", "str": "#9AD9AE", "num": "#EDC27A",
            "add_bg": "#14361F", "del_bg": "#451A20", "add": "#7EE2A8", "del": "#FFA8B4", "band": "#26262B",
        })),
        ("light", serde_json::json!({
            "accent": "#6B3FF2", "text": "#0B0B0C", "dim": "#66666B", "rule": "#B4B4AE", "ok": "#1A7F37",
            "err": "#CF222E", "warn": "#8F5F00", "code": "#2A5FD1", "shell": "#D92A5E", "str": "#22723F", "num": "#8A5300",
            "add_bg": "#DCF3E0", "del_bg": "#FBE2E0", "add": "#1A7F37", "del": "#CF222E", "band": "#E9E9E4",
        })),
    ]
});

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
}
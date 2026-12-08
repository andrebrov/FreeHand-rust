//! Token use over a period: Freehand sessions, and for comparison Codex and Claude Code from their local logs.
//!
//! Port of upstream `stats.py`. Codex: `~/.codex/sessions/**/rollout-*.jsonl`, the last `token_count` event of
//! each rollout (cumulative usage; input includes cached). Claude Code: `~/.claude/projects/*/*.jsonl`,
//! assistant entries' `message.usage`, deduplicated by message ID and request ID (input excludes cache reads
//! and writes, which are added here). Costs are estimates at API prices from the runtime's price table; models
//! without a price are counted but not priced (and, as upstream, the long-context tier does not apply here).

use crate::config::Pricing;
use crate::pricing;
use crate::session;
use crate::util;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

#[derive(Debug, Default, Clone)]
pub struct Totals {
    pub sessions: HashSet<String>,
    pub calls: i64,
    pub input: i64,
    pub cached: i64,
    pub written: i64,
    pub output: i64,
    pub cost: f64,
    /// Input tokens of models without a price.
    pub unpriced: i64,
}

impl Totals {
    pub fn add(
        &mut self,
        sid: &str,
        model: Option<&str>,
        calls: i64,
        inp: i64,
        cached: i64,
        written: i64,
        out: i64,
        cost: Option<f64>,
    ) {
        self.sessions.insert(sid.to_string());
        self.calls += calls;
        self.input += inp;
        self.cached += cached;
        self.written += written;
        self.output += out;
        let cost = match cost {
            Some(c) => Some(c),
            None => estimate(model, inp, cached, written, out),
        };
        match cost {
            Some(c) => self.cost += c,
            None => self.unpriced += inp,
        }
    }
}

/// The cost of one call's usage at *pr*'s per-token prices; the long-context tier never applies here,
/// matching upstream (`stats.estimate` reads the base rates only).
pub fn estimate_priced(pr: Option<&Pricing>, inp: i64, cached: i64, written: i64, out: i64) -> Option<f64> {
    let pr = pr?;
    let plain = (inp - cached - written).max(0) as f64;
    Some(
        plain * pr.input
            + cached as f64 * pr.cached_input
            + written as f64 * pr.cache_write.unwrap_or(pr.input)
            + out as f64 * pr.output,
    )
}

pub fn estimate(model: Option<&str>, inp: i64, cached: i64, written: i64, out: i64) -> Option<f64> {
    let name = model.unwrap_or("");
    // Built-in table (by base model), then the synced models.json prices: upstream's
    // `PRICING.get(name) or PRICING.get(base_model(name)) or cached_pricing(name)`.
    let pr = pricing::pricing_for(name).or_else(|| cached_pricing(name));
    estimate_priced(pr.as_ref(), inp, cached, written, out)
}

/// Per-token pricing from models.json (populated by `freehand models --sync`), when not in the built-in table.
pub fn cached_pricing(model: &str) -> Option<Pricing> {
    cached_pricing_at(&crate::config::home(), model)
}

/// `cached_pricing` rooted at *home* (its `models.json`).
pub fn cached_pricing_at(home: &Path, model: &str) -> Option<Pricing> {
    let data: Value = serde_json::from_slice(&fs::read(home.join("models.json")).ok()?).ok()?;
    let models = data.get("models").and_then(Value::as_object)?;
    let bm = pricing::base_model(model);
    for key in [model.to_string(), bm.clone(), bm.to_lowercase()] {
        if let Some(pr) = models.get(&key).and_then(|e| e.get("pricing")) {
            if let Ok(p) = serde_json::from_value::<Pricing>(pr.clone()) {
                return Some(p);
            }
        }
    }
    None
}

fn is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Upstream's `int(x or 0)`.
fn int_of(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n.as_i64().unwrap_or_else(|| n.as_f64().map(|f| f as i64).unwrap_or(0)),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => 0,
    }
}

fn float_of(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        Some(Value::Bool(b)) => f64::from(*b),
        _ => 0.0,
    }
}

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn mtime(path: &Path) -> f64 {
    path.metadata()
        .and_then(|m| m.modified())
        .map(|t| t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64())
        .unwrap_or(0.0)
}

fn stem(path: &Path) -> String {
    path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Each valid JSON line of *path* that is an object; a missing or unreadable file yields nothing.
fn lines(path: &Path) -> Vec<Value> {
    let Ok(bytes) = fs::read(path) else { return Vec::new() };
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|v| v.is_object())
        .collect()
}

/// How upstream's f-string renders a model that is not a string (`None`, `True`, `5`, ...).
fn model_key(model: &Value) -> String {
    match model {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}

fn session_model(path: &str) -> Option<Value> {
    if path.is_empty() {
        return None;
    }
    let text = fs::read_to_string(Path::new(path).join("config.json")).ok()?;
    let cfg: Value = serde_json::from_str(&text).ok()?;
    cfg.get("model").filter(|v| !v.is_null()).cloned()
}

pub fn freehand(since: f64, by: &mut BTreeMap<String, Totals>) {
    freehand_from(since, by, &session::all_sessions());
}

/// Freehand totals from *sessions* (as `session::all_sessions()` returns) instead of the on-disk sessions.
pub fn freehand_from(since: f64, by: &mut BTreeMap<String, Totals>, sessions: &[Value]) {
    for s in sessions {
        if float_of(s.get("updated")) < since {
            continue;
        }
        let m = s.get("meta").filter(|v| v.is_object());
        let path = s.get("path").and_then(Value::as_str).unwrap_or("");
        let model_value = session_model(path);
        let model: Option<String> = model_value.as_ref().and_then(Value::as_str).map(String::from);
        let key_model = model_value.as_ref().map(model_key).unwrap_or_else(|| "None".to_string());
        let cost_known = m.and_then(|m| m.get("cost_known")).and_then(Value::as_bool).unwrap_or(true);
        let cost = if cost_known {
            Some(float_of(m.and_then(|m| m.get("cost_usd"))))
        } else {
            None // estimated from the session's model below, in `add`
        };
        let sid = s
            .get("id")
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_else(|| stem(Path::new(path)));
        let get = |k: &str| int_of(m.and_then(|m| m.get(k)));
        by.entry(format!("Freehand|{key_model}")).or_default().add(
            &sid,
            model.as_deref(),
            get("model_calls"),
            get("input_tokens"),
            get("cached_tokens"),
            get("cache_write_tokens"),
            get("output_tokens"),
            cost,
        );
    }
}

fn rollout_files(root: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path
                    .file_name()
                    .map(|n| {
                        let n = n.to_string_lossy();
                        n.starts_with("rollout-") && n.ends_with(".jsonl") && n.len() > "rollout-".len() + ".jsonl".len() - 1
                    })
                    .unwrap_or(false)
                {
                    out.push(path);
                }
            }
        }
    }
    out.sort();
    out
}

fn codex_root() -> PathBuf {
    dirs::home_dir().unwrap_or_default().join(".codex").join("sessions")
}

pub fn codex(since: f64, by: &mut BTreeMap<String, Totals>) {
    codex_at(since, by, &codex_root());
}

/// Codex totals from the rollout files under *root* (`~/.codex/sessions` by default).
pub fn codex_at(since: f64, by: &mut BTreeMap<String, Totals>, root: &Path) {
    if !root.is_dir() {
        return;
    }
    for path in rollout_files(root) {
        if mtime(&path) < since {
            continue;
        }
        let mut model: Option<String> = None;
        let mut total: Option<Value> = None;
        let mut calls: i64 = 0;
        for ev in lines(&path) {
            let payload = ev.get("payload").filter(|p| p.is_object());
            if str_of(&ev, "type") == Some("turn_context") {
                if let Some(m) = payload.and_then(|p| str_of(p, "model")).filter(|m| !m.is_empty()) {
                    model = Some(m.to_string());
                }
            } else if str_of(&ev, "type") == Some("event_msg")
                && payload.and_then(|p| str_of(p, "type")) == Some("token_count")
            {
                if let Some(info) = payload.and_then(|p| p.get("info")).filter(|i| is_truthy(i)) {
                    calls += 1;
                    // The last cumulative usage wins; a missing or empty one leaves the previous, as `or` does.
                    if let Some(t) = info.get("total_token_usage").filter(|t| is_truthy(t)) {
                        total = Some(t.clone());
                    }
                }
            }
        }
        if let Some(total) = total.filter(|t| is_truthy(t)) {
            let get = |k: &str| int_of(total.get(k));
            by.entry(format!("Codex|{}", model.as_deref().unwrap_or("None"))).or_default().add(
                &stem(&path),
                model.as_deref(),
                calls,
                get("input_tokens"),
                get("cached_input_tokens"),
                get("cache_write_input_tokens"),
                get("output_tokens"),
                None,
            );
        }
    }
}

fn claude_files(root: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    if let Ok(projects) = fs::read_dir(root) {
        for project in projects.flatten() {
            if !project.path().is_dir() {
                continue;
            }
            if let Ok(entries) = fs::read_dir(project.path()) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_file() && path.extension().map(|e| e == "jsonl").unwrap_or(false) {
                        out.push(path);
                    }
                }
            }
        }
    }
    out.sort();
    out
}

fn claude_root() -> PathBuf {
    dirs::home_dir().unwrap_or_default().join(".claude").join("projects")
}

pub fn claude_code(since: f64, by: &mut BTreeMap<String, Totals>) {
    claude_code_at(since, by, &claude_root());
}

/// Claude Code totals from `*/*.jsonl` under *root* (`~/.claude/projects` by default).
pub fn claude_code_at(since: f64, by: &mut BTreeMap<String, Totals>, root: &Path) {
    if !root.is_dir() {
        return;
    }
    fn key_of(v: Option<&Value>) -> String {
        match v {
            Some(Value::String(s)) => format!("s:{s}"),
            Some(Value::Number(n)) => format!("n:{n}"),
            Some(Value::Bool(b)) => format!("b:{b}"),
            _ => "null".to_string(),
        }
    }
    for path in claude_files(root) {
        if mtime(&path) < since {
            continue;
        }
        let mut seen: HashSet<(String, String)> = HashSet::new();
        for ev in lines(&path) {
            if str_of(&ev, "type") != Some("assistant") {
                continue;
            }
            let Some(msg) = ev.get("message").filter(|m| m.is_object()) else { continue };
            let Some(u) = msg.get("usage").filter(|u| is_truthy(u)) else { continue };
            if !seen.insert((key_of(msg.get("id")), key_of(ev.get("requestId")))) {
                continue;
            }
            let read = int_of(u.get("cache_read_input_tokens"));
            let written = int_of(u.get("cache_creation_input_tokens"));
            let model = str_of(msg, "model").map(String::from);
            by.entry(format!("Claude Code|{}", model.as_deref().unwrap_or("None"))).or_default().add(
                &stem(&path),
                model.as_deref(),
                1,
                int_of(u.get("input_tokens")) + read + written,
                read,
                written,
                int_of(u.get("output_tokens")),
                None,
            );
        }
    }
}

pub fn collect(days: f64) -> BTreeMap<String, Totals> {
    collect_at(days, &session::all_sessions(), &codex_root(), &claude_root())
}

/// `collect` over explicit sources, so tests need no home directory.
pub fn collect_at(
    days: f64,
    sessions: &[Value],
    codex_root: &Path,
    claude_root: &Path,
) -> BTreeMap<String, Totals> {
    let since = util::now() - days * 86400.0;
    let mut by: BTreeMap<String, Totals> = BTreeMap::new();
    freehand_from(since, &mut by, sessions);
    codex_at(since, &mut by, codex_root);
    claude_code_at(since, &mut by, claude_root);
    by
}

fn money(cost: f64) -> String {
    let raw = format!("{cost:.2}");
    let (sign, digits) = match raw.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", raw.as_str()),
    };
    let (int_part, frac) = digits.split_once('.').unwrap_or((digits, "00"));
    let mut grouped = String::new();
    for (i, ch) in int_part.chars().enumerate() {
        if i > 0 && (int_part.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    format!("${sign}{grouped}.{frac}")
}

pub fn report(by: &BTreeMap<String, Totals>, by_model: bool) -> Vec<String> {
    let mut groups: BTreeMap<String, Totals> = BTreeMap::new();
    for (key, t) in by {
        let (tool, model) = match key.split_once('|') {
            Some((tool, model)) => (tool, model),
            None => (key.as_str(), ""),
        };
        let name = if by_model { format!("{tool} · {model}") } else { tool.to_string() };
        let g = groups.entry(name).or_default();
        g.sessions.extend(t.sessions.iter().cloned());
        g.calls += t.calls;
        g.input += t.input;
        g.cached += t.cached;
        g.written += t.written;
        g.output += t.output;
        g.cost += t.cost;
        g.unpriced += t.unpriced;
    }
    let width = groups.keys().map(|n| n.chars().count()).max().unwrap_or(0).max(8);
    let mut rows = vec![format!(
        "{:<width$}  sessions   calls     input  cached    output  est. cost at API prices",
        "",
        width = width
    )];
    let mut ordered: Vec<(&String, &Totals)> = groups.iter().collect();
    // Stable, so equal inputs keep the BTreeMap's alphabetical order where upstream keeps first-seen order.
    ordered.sort_by(|a, b| b.1.input.cmp(&a.1.input));
    for (name, g) in ordered {
        let cached = if g.input != 0 {
            format!("{:.0}%", 100.0 * g.cached as f64 / g.input as f64)
        } else {
            "-".to_string()
        };
        let mut cost = money(g.cost);
        if g.unpriced != 0 {
            cost += " + unpriced";
        }
        let padded = format!("{}{}", name, " ".repeat(width - name.chars().count()));
        rows.push(format!(
            "{}  {:>8}  {:>6}  {:>7.2}M  {:>6}  {:>7.3}M  {}",
            padded,
            g.sessions.len(),
            g.calls,
            g.input as f64 / 1e6,
            cached,
            g.output as f64 / 1e6,
            cost
        ));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write as _;

    fn approx(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    fn pricing() -> Pricing {
        Pricing {
            input: 0.00001,
            cached_input: 0.000001,
            cache_write: Some(0.0000125),
            output: 0.00005,
            long: None,
            long_above: None,
        }
    }

    fn write_lines(path: &Path, lines: &[&str]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut f = fs::File::create(path).unwrap();
        for line in lines {
            writeln!(f, "{line}").unwrap();
        }
    }

    #[test]
    fn estimate_priced_math_and_fallbacks() {
        let pr = pricing();
        // plain 700k @1e-5 = 7; cached 200k @1e-6 = 0.2; written 100k @12.5e-6 = 1.25; output 500k @5e-5 = 25.
        assert!(approx(estimate_priced(Some(&pr), 1_000_000, 200_000, 100_000, 500_000).unwrap(), 33.45));
        // No cache-write price: written tokens are charged at the input rate.
        let mut no_write = pricing();
        no_write.cache_write = None;
        assert!(approx(estimate_priced(Some(&no_write), 100_000, 0, 100_000, 0).unwrap(), 1.0));
        // Cached + written beyond input: the plain part clamps at zero, never negative.
        assert!(approx(estimate_priced(Some(&pr), 100, 600, 600, 0).unwrap(), 600.0 * 0.000001 + 600.0 * 0.0000125));
        assert_eq!(estimate_priced(None, 1, 2, 3, 4), None);
    }

    #[test]
    fn estimate_resolves_gateway_prefixed_builtin() {
        // Upstream test_hardening: 1M input tokens of gpt-6-astra at API prices is $10.
        assert!(approx(estimate(Some("gw-gpt-6-astra"), 1_000_000, 0, 0, 0).unwrap(), 10.0));
        assert!(approx(estimate(Some("gpt-6-astra"), 1_000_000, 0, 0, 0).unwrap(), 10.0));
    }

    #[test]
    fn cached_pricing_from_synced_models_json() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("models.json"),
            r#"{"models":{"acme-coder-9":{"pricing":{"input":0.000005,"cached_input":0.0000005,"cache_write":0.00000625,"output":0.000005}}}}"#,
        )
        .unwrap();
        let pr = cached_pricing_at(dir.path(), "acme-coder-9").expect("synced pricing");
        // Upstream test_hardening: 1M in + 1M out at those rates is $10.
        assert!(approx(estimate_priced(Some(&pr), 1_000_000, 0, 0, 1_000_000).unwrap(), 10.0));
        assert!(cached_pricing_at(dir.path(), "no-such-model").is_none());
        let empty = tempfile::tempdir().unwrap();
        assert!(cached_pricing_at(empty.path(), "acme-coder-9").is_none());
    }

    #[test]
    fn totals_add_priced_estimated_and_unpriced() {
        let mut t = Totals::default();
        t.add("s1", Some("gw-gpt-6-astra"), 1, 1_000_000, 0, 0, 0, None);
        assert!(approx(t.cost, 10.0) && t.unpriced == 0);
        t.add("s2", None, 1, 500, 0, 0, 0, None); // no model: counted, not priced
        assert!(approx(t.cost, 10.0) && t.unpriced == 500);
        t.add("s3", Some("whatever"), 2, 100, 0, 0, 0, Some(1.5)); // a known cost wins outright
        assert!(approx(t.cost, 11.5) && t.calls == 4 && t.sessions.len() == 3);
    }

    #[test]
    fn freehand_totals_known_cost_estimated_and_old_skipped() {
        let dir = tempfile::tempdir().unwrap();
        for (name, model) in [("s1", "gpt-6-astra"), ("s2", "gw-gpt-6-astra")] {
            let d = dir.path().join(name);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("config.json"), json!({"model": model}).to_string()).unwrap();
        }
        let bare = dir.path().join("s3");
        fs::create_dir_all(&bare).unwrap(); // no config.json: the model is None, hence unpriced
        let sessions = vec![
            json!({"id":"s1","updated":1000.0,"path":dir.path().join("s1").display().to_string(),
                   "meta":{"model_calls":2,"input_tokens":1000,"cached_tokens":100,"cache_write_tokens":50,"output_tokens":200,"cost_usd":1.25,"cost_known":true}}),
            json!({"id":"s2","updated":1000.0,"path":dir.path().join("s2").display().to_string(),
                   "meta":{"model_calls":1,"input_tokens":1000000,"cached_tokens":0,"cache_write_tokens":0,"output_tokens":0,"cost_usd":999.0,"cost_known":false}}),
            json!({"id":"s3","updated":1000.0,"path":bare.display().to_string(),
                   "meta":{"model_calls":1,"input_tokens":5000,"output_tokens":10,"cost_known":false}}),
            json!({"id":"old","updated":1.0,"path":dir.path().join("s1").display().to_string(),
                   "meta":{"model_calls":9,"input_tokens":9}}),
        ];
        let mut by: BTreeMap<String, Totals> = BTreeMap::new();
        freehand_from(100.0, &mut by, &sessions);

        let known = &by["Freehand|gpt-6-astra"];
        assert!(known.sessions == HashSet::from(["s1".to_string()]));
        assert!(approx(known.cost, 1.25) && known.calls == 2 && known.cached == 100 && known.written == 50);

        let estimated = &by["Freehand|gw-gpt-6-astra"];
        assert!(approx(estimated.cost, 10.0), "cost_known false ignores cost_usd: {}", estimated.cost);

        let unpriced = &by["Freehand|None"];
        assert!(unpriced.cost == 0.0 && unpriced.unpriced == 5000 && unpriced.output == 10);
        assert_eq!(by.len(), 3);
    }

    #[test]
    fn codex_last_cumulative_usage_wins() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("2026").join("01").join("rollout-abc.jsonl");
        write_lines(
            &file,
            &[
                r#"{"type":"turn_context","payload":{"model":"gpt-6-astra"}}"#,
                r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":100,"cache_write_input_tokens":50,"output_tokens":200}}}}"#,
                "not json at all",
                r#"{"type":"event_msg","payload":{"type":"token_count","info":null}}"#,
                r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":3000,"cached_input_tokens":300,"cache_write_input_tokens":150,"output_tokens":600}}}}"#,
                // A token_count whose usage is empty still counts as a call; the total above stands.
                r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{}}}}"#,
            ],
        );
        write_lines(
            &dir.path().join("2026").join("01").join("other.jsonl"),
            &[r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":777}}}}"#],
        );
        let mut by: BTreeMap<String, Totals> = BTreeMap::new();
        codex_at(0.0, &mut by, dir.path());
        let t = &by["Codex|gpt-6-astra"];
        assert!(t.sessions == HashSet::from(["rollout-abc".to_string()]));
        assert_eq!((t.calls, t.input, t.cached, t.written, t.output), (3, 3000, 300, 150, 600));
        // plain 2550 @1e-5 + cached 300 @1e-6 + written 150 @12.5e-6 + output 600 @5e-5.
        assert!(approx(t.cost, 0.057675), "{}", t.cost);
        assert_eq!(by.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn codex_and_claude_skip_files_older_than_since() {
        let dir = tempfile::tempdir().unwrap();
        let codex_file = dir.path().join("rollout-old.jsonl");
        write_lines(
            &codex_file,
            &[r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10}}}}"#],
        );
        let claude_file = dir.path().join("proj").join("a.jsonl");
        write_lines(
            &claude_file,
            &[r#"{"type":"assistant","message":{"id":"m","model":"claude-opus-5-5","usage":{"input_tokens":10,"output_tokens":1}}}"#],
        );
        for f in [&codex_file, &claude_file] {
            assert!(std::process::Command::new("touch")
                .arg("-t")
                .arg("202001010000.00")
                .arg(f)
                .status()
                .unwrap()
                .success());
        }
        let since = util::now() - 86400.0;
        let mut by: BTreeMap<String, Totals> = BTreeMap::new();
        codex_at(since, &mut by, dir.path());
        claude_code_at(since, &mut by, dir.path().join("proj").parent().unwrap());
        assert!(by.is_empty(), "{by:?}");
    }

    #[test]
    fn claude_code_dedupes_by_message_and_request() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("proj-a").join("a.jsonl");
        write_lines(
            &a,
            &[
                r#"{"type":"assistant","requestId":"r1","message":{"id":"m1","model":"claude-opus-5-5","usage":{"input_tokens":100,"cache_read_input_tokens":900,"cache_creation_input_tokens":50,"output_tokens":200}}}"#,
                // Same message and request again: counted once.
                r#"{"type":"assistant","requestId":"r1","message":{"id":"m1","model":"claude-opus-5-5","usage":{"input_tokens":9999,"output_tokens":9999}}}"#,
                r#"{"type":"assistant","requestId":"r2","message":{"id":"m1","model":"claude-opus-5-5","usage":{"input_tokens":10,"output_tokens":5}}}"#,
                r#"{"type":"user","message":{"id":"m9","model":"claude-opus-5-5","usage":{"input_tokens":7,"output_tokens":7}}}"#,
                r#"{"type":"assistant","message":{"id":"m10","model":"claude-opus-5-5"}}"#,
                "garbage",
            ],
        );
        let b = dir.path().join("proj-b").join("b.jsonl");
        write_lines(
            &b,
            &[r#"{"type":"assistant","requestId":"r1","message":{"id":"m1","model":"claude-opus-5-5","usage":{"input_tokens":1000,"output_tokens":100}}}"#],
        );
        // One level too deep, and one file at the top level: neither is `*/*.jsonl`.
        write_lines(&dir.path().join("proj-a").join("deep").join("c.jsonl"), &[r#"{"type":"assistant","message":{"usage":{"input_tokens":5}}}"#]);
        write_lines(&dir.path().join("top.jsonl"), &[r#"{"type":"assistant","message":{"usage":{"input_tokens":5}}}"#]);

        let mut by: BTreeMap<String, Totals> = BTreeMap::new();
        claude_code_at(0.0, &mut by, dir.path());
        let t = &by["Claude Code|claude-opus-5-5"];
        assert!(t.sessions == HashSet::from(["a".to_string(), "b".to_string()]));
        assert_eq!((t.calls, t.input, t.cached, t.written, t.output), (3, 2060, 900, 50, 305));
        assert_eq!(by.len(), 1);
    }

    fn fixture() -> BTreeMap<String, Totals> {
        let mut by: BTreeMap<String, Totals> = BTreeMap::new();
        let mut a = Totals::default();
        a.sessions = HashSet::from(["s1".into(), "s2".into()]);
        a.calls = 10;
        a.input = 2_000_000;
        a.cached = 500_000;
        a.output = 1_500_000;
        a.cost = 1234.5;
        by.insert("Freehand|gpt-6-astra".into(), a);
        let mut b = Totals::default();
        b.sessions = HashSet::from(["s3".into()]);
        b.calls = 4;
        b.input = 1_000_000;
        b.output = 500_000;
        b.cost = 5.0;
        b.unpriced = 1000;
        by.insert("Freehand|claude-opus-5-5".into(), b);
        let mut c = Totals::default();
        c.sessions = HashSet::from(["rollout-x".into()]);
        c.calls = 2;
        c.input = 500_000;
        c.cached = 250_000;
        c.output = 100_000;
        c.unpriced = 500_000;
        by.insert("Codex|None".into(), c);
        by
    }

    #[test]
    fn report_matches_upstream_formatting() {
        // Expected rows are upstream stats.report's own output on this fixture (repr-verified).
        assert_eq!(
            report(&fixture(), false),
            vec![
                "          sessions   calls     input  cached    output  est. cost at API prices",
                "Freehand         3      14     3.00M     17%    2.000M  $1,239.50 + unpriced",
                "Codex            1       2     0.50M     50%    0.100M  $0.00 + unpriced",
            ]
        );
        assert_eq!(
            report(&fixture(), true),
            vec![
                "                            sessions   calls     input  cached    output  est. cost at API prices",
                "Freehand · gpt-6-astra             2      10     2.00M     25%    1.500M  $1,234.50",
                "Freehand · claude-opus-5-5         1       4     1.00M      0%    0.500M  $5.00 + unpriced",
                "Codex · None                       1       2     0.50M     50%    0.100M  $0.00 + unpriced",
            ]
        );
        assert_eq!(
            report(&BTreeMap::new(), false),
            vec!["          sessions   calls     input  cached    output  est. cost at API prices"]
        );
    }

    #[test]
    fn collect_at_combines_all_three_sources() {
        let dir = tempfile::tempdir().unwrap();
        let now = util::now();
        let sdir = dir.path().join("s1");
        fs::create_dir_all(&sdir).unwrap();
        fs::write(sdir.join("config.json"), json!({"model":"gpt-6-astra"}).to_string()).unwrap();
        let sessions = vec![json!({"id":"s1","updated":now,"path":sdir.display().to_string(),
            "meta":{"model_calls":1,"input_tokens":100,"output_tokens":10,"cost_usd":0.5,"cost_known":true}})];
        let codex_root = dir.path().join("codex");
        write_lines(
            &codex_root.join("rollout-x.jsonl"),
            &[r#"{"type":"turn_context","payload":{"model":"gpt-6-astra"}}"#, r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10,"output_tokens":1}}}}"#],
        );
        let claude_root = dir.path().join("claude");
        write_lines(
            &claude_root.join("proj").join("a.jsonl"),
            &[r#"{"type":"assistant","message":{"id":"m","model":"claude-opus-5-5","usage":{"input_tokens":10,"output_tokens":1}}}"#],
        );
        let by = collect_at(1.0, &sessions, &codex_root, &claude_root);
        assert!(by.contains_key("Freehand|gpt-6-astra"), "{by:?}");
        assert!(by.contains_key("Codex|gpt-6-astra"));
        assert!(by.contains_key("Claude Code|claude-opus-5-5"));
    }
}

//! Brand icons for model names in the browser interface: Claude's spark before claude-opus-5-5, OpenAI's mark before
//! gpt-6.1, without a table of models kept here.
//!
//! Port of upstream `modelicons.py`. The index and the icons ship with Freehand in `model-icons.json` (copied
//! verbatim from upstream, along with its LICENSE), written by upstream's script from the models.dev catalog and
//! the LobeHub icon set, so nothing is fetched while Freehand runs. A name neither source knows gets no icon.

use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

pub const BUNDLED_JSON: &str = include_str!("model-icons.json");
pub const LICENSE_TEXT: &str = include_str!("model-icons.LICENSE");

/// `"Claude-Opus-4.5"` and `"claude_opus_4_5"` are one name: lower case, words joined by `"-"`.
pub fn norm(name: &str) -> String {
    let mut words: Vec<String> = Vec::new();
    let mut current = String::new();
    for ch in name.chars().flat_map(|c| c.to_lowercase()) {
        if ch.is_ascii_alphanumeric() {
            current.push(ch);
        } else if !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words.join("-")
}

fn is_dated_rest(rest: &str) -> bool {
    if matches!(rest, "latest" | "preview" | "free" | "thinking" | "exp") {
        return true;
    }
    let bytes = rest.as_bytes();
    let digits = |b: &[u8]| b.iter().all(|c| c.is_ascii_digit());
    if bytes.len() == 8 && digits(bytes) {
        return true;
    }
    if bytes.len() == 4 && digits(bytes) {
        return true;
    }
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && digits(&bytes[0..4])
        && digits(&bytes[5..7])
        && digits(&bytes[8..10])
}

/// A model's own name, without the date, a `"latest"` or the `":free"` a service adds.
pub fn base(name: &str) -> String {
    let last = name.rsplit('/').next().unwrap_or(name);
    let before_colon = last.split(':').next().unwrap_or("");
    let mut name = norm(before_colon.trim_start_matches('~'));
    loop {
        let stripped_at = name
            .char_indices()
            .filter(|(_, ch)| *ch == '-')
            .map(|(idx, _)| idx)
            .find(|&idx| is_dated_rest(&name[idx + 1..]));
        match stripped_at {
            Some(pos) => name.truncate(pos),
            None => return name,
        }
    }
}

#[derive(Default)]
struct Counter {
    counts: Vec<(String, i64)>,
}

impl Counter {
    fn add(&mut self, maker: &str, weight: i64) {
        if let Some((_, n)) = self.counts.iter_mut().find(|(who, _)| who == maker) {
            *n += weight;
        } else {
            self.counts.push((maker.to_string(), weight));
        }
    }

    fn pick(&self) -> Option<&str> {
        let mut best: Option<(&String, i64)> = None;
        for (who, n) in &self.counts {
            if best.is_none_or(|(_, best_n)| *n > best_n) {
                best = Some((who, *n));
            }
        }
        best.map(|(who, _)| who.as_str())
    }

    fn keys(&self) -> impl Iterator<Item = &str> {
        self.counts.iter().map(|(who, _)| who.as_str())
    }
}

#[derive(Default)]
struct CounterTable {
    entries: Vec<(String, Counter)>,
}

impl CounterTable {
    fn vote(&mut self, key: &str, maker: &str, weight: i64) {
        if key.is_empty() || maker.is_empty() {
            return;
        }
        let counter = match self.entries.iter_mut().find(|(k, _)| k == key) {
            Some((_, counter)) => counter,
            None => {
                self.entries.push((key.to_string(), Counter::default()));
                &mut self.entries.last_mut().unwrap().1
            }
        };
        counter.add(maker, weight);
    }

    fn vote_one(&mut self, key: &str, maker: &str) {
        self.vote(key, maker, 1);
    }

    fn pick_map(&self) -> Map<String, Value> {
        let mut out = Map::new();
        for (key, counter) in &self.entries {
            if let Some(pick) = counter.pick() {
                out.insert(key.clone(), Value::String(pick.to_string()));
            }
        }
        out
    }

    fn keys(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|(key, _)| key.as_str())
    }
}

fn family_text(info: &Value) -> String {
    match info.get("family") {
        Some(Value::String(s)) => norm(s),
        Some(Value::Number(n)) if n.as_i64() != Some(0) && n.as_f64() != Some(0.0) => norm(&n.to_string()),
        _ => String::new(),
    }
}

/// The index the names are looked up in: model -> maker, family -> maker, model -> family, and the icons.
pub fn build(catalog: &Value, icons: &[&str], version: &str) -> Value {
    let mut models: CounterTable = CounterTable::default();
    let mut families: CounterTable = CounterTable::default();
    let mut family_of: CounterTable = CounterTable::default();

    // Providers keyed by normalized id; a later duplicate replaces the earlier (dict-comprehension semantics).
    let mut providers: Vec<(String, &Map<String, Value>)> = Vec::new();
    if let Some(catalog) = catalog.as_object() {
        for (key, value) in catalog {
            if let Some(models_map) = value.get("models").and_then(Value::as_object) {
                let pid = norm(key);
                if let Some((_, slot)) = providers.iter_mut().find(|(existing, _)| *existing == pid) {
                    *slot = models_map;
                } else {
                    providers.push((pid, models_map));
                }
            }
        }
    }

    // Who makes models: the words gateways put before them.
    let mut makers: HashMap<String, i64> = HashMap::new();
    for (_, provider_models) in &providers {
        for key in provider_models.keys() {
            if key.contains('/') && !key.starts_with('@') {
                let maker = norm(key.trim_start_matches('~').split('/').next().unwrap_or(""));
                *makers.entry(maker).or_insert(0) += 1;
            }
        }
    }

    for (pid, provider_models) in &providers {
        for (key, info) in provider_models.iter() {
            let info = if info.is_object() { info } else { &Value::Null };
            let maker = if key.contains('/') && !key.starts_with('@') {
                norm(key.trim_start_matches('~').split('/').next().unwrap_or(""))
            } else {
                String::new()
            };
            // A maker's own service names its models without a prefix: "anthropic" lists "claude-opus-4-5".
            let own = if maker.is_empty() && makers.get(pid).copied().unwrap_or(0) >= 2 {
                pid.as_str()
            } else {
                ""
            };
            let name = base(key);
            let family = family_text(info);
            for (who, weight) in [(maker.as_str(), 1i64), (own, 3i64)] {
                models.vote(&name, who, weight);
                families.vote(&family, who, weight);
            }
            if !family.is_empty() {
                family_of.vote_one(&name, &family);
            }
        }
    }

    let mut heads: BTreeSet<String> = BTreeSet::new();
    for family in families.keys() {
        heads.insert(family.split('-').next().unwrap_or("").to_string());
    }
    for (_, counter) in &family_of.entries {
        for family in counter.keys() {
            heads.insert(family.split('-').next().unwrap_or("").to_string());
        }
    }
    let heads: Vec<Value> = heads
        .iter()
        .filter(|head| has_letter_run(head, 3))
        .map(|head| Value::String(head.clone()))
        .collect();

    let mut sorted_icons: Vec<&str> = icons.to_vec();
    sorted_icons.sort();
    sorted_icons.dedup();

    let mut out = Map::new();
    out.insert("version".to_string(), Value::String(version.to_string()));
    out.insert(
        "icons".to_string(),
        Value::Array(sorted_icons.iter().map(|icon| Value::String(icon.to_string())).collect()),
    );
    out.insert("models".to_string(), Value::Object(models.pick_map()));
    out.insert("families".to_string(), Value::Object(families.pick_map()));
    out.insert("family_of".to_string(), Value::Object(family_of.pick_map()));
    out.insert("heads".to_string(), Value::Array(heads));
    Value::Object(out)
}

static INDEX: OnceLock<Value> = OnceLock::new();

/// The bundled index, read once.
pub fn index() -> &'static Value {
    INDEX.get_or_init(|| serde_json::from_str(BUNDLED_JSON).unwrap_or_else(|_| Value::Object(Map::new())))
}

fn strip_trailing_digits(word: &str) -> &str {
    word.trim_end_matches(|c: char| c.is_ascii_digit())
}

fn has_letter_run(word: &str, run: usize) -> bool {
    let mut streak = 0usize;
    for ch in word.chars() {
        if ch.is_ascii_lowercase() {
            streak += 1;
            if streak >= run {
                return true;
            }
        } else {
            streak = 0;
        }
    }
    false
}

/// The icon of a family or maker word: "qwen3" is qwen, "x-ai" xai, "mistralai" mistral, "meta-llama" meta;
/// *loose*, for a maker, also an icon named after it ("xiaomi" is xiaomimimo).
fn brand(word: &str, icons: &HashSet<String>, loose: bool) -> String {
    let word = norm(word);
    let mut tries: Vec<String> = vec![
        word.clone(),
        strip_trailing_digits(&word).to_string(),
        word.replace('-', ""),
        word.split('-').next().unwrap_or("").to_string(),
    ];
    let ai_stripped: Vec<String> = tries
        .iter()
        .filter(|t| t.ends_with("ai") && t.len() > 4)
        .map(|t| t[..t.len() - 2].to_string())
        .collect();
    tries.extend(ai_stripped);

    let mut seen: HashSet<&str> = HashSet::new();
    for t in tries.iter().map(|t| t.as_str()).filter(|t| !t.is_empty()) {
        if !seen.insert(t) {
            continue;
        }
        let colored = format!("{t}-color");
        if icons.contains(&colored) {
            return colored;
        }
        if icons.contains(t) {
            return t.to_string();
        }
    }
    if loose && word.chars().count() >= 4 {
        let compact = word.replace('-', "");
        let mut sorted: Vec<&String> = icons.iter().collect();
        sorted.sort();
        if let Some(icon) = sorted.iter().find(|icon| icon.starts_with(&compact) && icon.ends_with("-color")) {
            return (*icon).clone();
        }
        if let Some(icon) = sorted.iter().find(|icon| icon.starts_with(&compact)) {
            return (*icon).clone();
        }
    }
    String::new()
}

fn object_at<'a>(data: &'a Value, key: &str) -> Option<&'a Map<String, Value>> {
    data.as_object().and_then(|obj| obj.get(key)).and_then(Value::as_object)
}

fn lookup_str<'a>(table: Option<&'a Map<String, Value>>, key: &str) -> &'a str {
    table
        .and_then(|table| table.get(key))
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// The icon's name for a model's name, or `""` when neither source knows it.
///
/// "acme-dev-anthropic-claude-opus-5-5-20260101": the longest end of the name the catalog knows (or a family it
/// knows, for a model newer than the catalog) is the model, and what comes before it a gateway's words.
pub fn icon_for(model: &str, data: Option<&Value>) -> String {
    let bundled;
    let data = match data {
        Some(data) => data,
        None => {
            bundled = index();
            bundled
        }
    };
    let icons: HashSet<String> = data
        .get("icons")
        .and_then(Value::as_array)
        .map(|icons| icons.iter().filter_map(|icon| icon.as_str().map(String::from)).collect())
        .unwrap_or_default();
    if icons.is_empty() || model.is_empty() {
        return String::new();
    }
    let models = object_at(data, "models");
    let families = object_at(data, "families");
    let family_of = object_at(data, "family_of");

    let parts: Vec<&str> = model.split('/').collect();
    let hints: Vec<String> = if parts.len() <= 1 {
        Vec::new()
    } else {
        parts[..parts.len() - 1].iter().map(|part| norm(part)).collect()
    };
    let words: Vec<String> = base(model).split('-').map(String::from).collect();

    let mut found_at: Option<usize> = None;
    let mut maker = String::new();
    let mut family = String::new();
    for i in 0..words.len() {
        let name = words[i..].join("-");
        if let Some(mapped) = models.and_then(|models| models.get(&name)) {
            found_at = Some(i);
            maker = mapped.as_str().unwrap_or("").to_string();
            family = lookup_str(family_of, &name).to_string();
            break;
        }
        let mut fam = String::new();
        for len in (1..=3usize).rev() {
            let j = i + len;
            if j > words.len() {
                continue;
            }
            let candidate = words[i..j].join("-");
            if families.is_some_and(|families| families.contains_key(&candidate)) {
                fam = candidate;
                break;
            }
        }
        if !fam.is_empty() {
            found_at = Some(i);
            maker = lookup_str(families, &fam).to_string();
            family = fam;
            break;
        }
    }

    let heads: HashSet<String> = data
        .get("heads")
        .and_then(Value::as_array)
        .map(|heads| heads.iter().filter_map(|head| head.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let named: Vec<String> = words
        .iter()
        .filter(|word| heads.contains(strip_trailing_digits(word)))
        .cloned()
        .collect();

    let found_at = match found_at {
        Some(found_at) => found_at,
        None => {
            // Neither knows it (or there is no catalog): a word of the name that is a brand, a family's first
            // word, before the gateway words in front of the name.
            let mut candidates = named;
            candidates.extend(words.iter().cloned());
            for word in &candidates {
                let got = if has_letter_run(word, 3) {
                    brand(word, &icons, false)
                } else {
                    String::new()
                };
                if !got.is_empty() {
                    return got;
                }
            }
            for hint in &hints {
                let got = brand(hint, &icons, false);
                if !got.is_empty() {
                    return got;
                }
            }
            return String::new();
        }
    };

    // A family's own icon (Claude's spark, Gemini's) before its maker's (Anthropic's, Google's); a host that
    // serves a model under its own name (groq's llama-3.3-70b-versatile) is not its maker, the family's maker is.
    let mut tries: Vec<(String, bool)> = vec![(words[found_at].clone(), false)];
    tries.extend(named.iter().map(|word| (word.clone(), false)));
    tries.push((family.split('-').next().unwrap_or("").to_string(), false));
    tries.push((lookup_str(families, &family).to_string(), true));
    tries.push((maker.clone(), true));
    tries.extend(hints.iter().map(|hint| (hint.clone(), true)));
    for (word, loose) in &tries {
        let got = if !word.is_empty() && has_letter_run(word, 2) {
            brand(word, &icons, *loose)
        } else {
            String::new()
        };
        if !got.is_empty() {
            return got;
        }
    }
    String::new()
}

pub fn icons_for(names: &[&str]) -> Map<String, Value> {
    let data = index();
    let mut out = Map::new();
    for name in names {
        if !out.contains_key(*name) {
            out.insert(name.to_string(), Value::String(icon_for(name, Some(data))));
        }
    }
    out
}

fn valid_slug(slug: &str) -> bool {
    let bytes = slug.as_bytes();
    if bytes.is_empty() || bytes.len() > 61 {
        return false;
    }
    let first_ok = bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit();
    first_ok
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// The icon's SVG, as bundled.
pub fn svg(slug: &str) -> Option<Vec<u8>> {
    if !valid_slug(slug) {
        return None;
    }
    let body = index()
        .get("svg")
        .and_then(Value::as_object)
        .and_then(|svg| svg.get(slug))
        .and_then(Value::as_str)?;
    Some(body.as_bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn catalog() -> Value {
        json!({
            "anthropic": {"models": {"claude-opus-4-5": {"family": "claude-opus"},
                                     "claude-sonnet-4-5-20250929": {"family": "claude-sonnet"}}},
            "openai": {"models": {"gpt-5.2": {"family": "gpt"}, "o3-mini": {"family": "o"},
                                  "gpt-oss-120b": {"family": "gpt-oss"}}},
            "openrouter": {"models": {"anthropic/claude-opus-4.5": {"family": "claude-opus"},
                                      "openai/gpt-5.2": {"family": "gpt"}, "openai/o3-mini": {"family": "o"},
                                      "meta-llama/llama-4-maverick": {"family": "llama"},
                                      "x-ai/grok-4": {"family": "grok"}, "qwen/qwen3-coder": {"family": "qwen3"},
                                      "mistralai/mistral-large": {"family": "mistral-large"}}},
            "vercel": {"models": {"anthropic/claude-sonnet-4.5": {"family": "claude-sonnet"},
                                  "meta/llama-3.3-70b": {"family": "llama"}, "xai/grok-4": {"family": "grok"}}},
            "groq": {"models": {"llama-3.3-70b-versatile": {"family": "llama"}}}
        })
    }

    const ICONS: [&str; 15] = [
        "claude", "claude-color", "anthropic", "openai", "meta", "meta-color", "grok", "xai", "qwen", "qwen-color",
        "mistral", "mistral-color", "groq", "codex", "codex-color",
    ];

    fn fixture_index() -> Value {
        build(&catalog(), &ICONS, "1.0.0")
    }

    #[test]
    fn norm_and_base_match_upstream_rules() {
        assert_eq!(norm("Claude-Opus-4.5"), "claude-opus-4-5");
        assert_eq!(norm("claude_opus_4_5"), "claude-opus-4-5");
        assert_eq!(base("anthropic/claude-opus-4.5"), "claude-opus-4-5");
        assert_eq!(base("~vendor/model-20260101"), "model");
        assert_eq!(base("vendor/model:latest"), "model");
        assert_eq!(base("vendor/model-2026-01-01-preview"), "model");
        assert_eq!(base("vendor/model:free"), "model");
    }

    #[test]
    fn a_model_name_gets_the_icon_of_its_family_or_maker() {
        let index = fixture_index();
        let cases: [(&str, &str); 16] = [
            ("claude-opus-4-5", "claude-color"),
            ("claude-opus-9-1", "claude-color"),
            ("acme-dev-anthropic-claude-opus-4-5-20260101", "claude-color"),
            ("us.anthropic.claude-sonnet-4-5-20250929-v1:0", "claude-color"),
            ("gpt-5.2", "openai"),
            ("gpt-6.1-codex", "openai"),
            ("acme-gpt-6.1-sol", "openai"),
            ("o3-mini", "openai"),
            ("gpt-oss-120b", "openai"),
            ("llama-3.3-70b-versatile", "meta-color"),
            ("grok-4", "grok"),
            ("qwen3-coder-plus", "qwen-color"),
            ("mistral-large-latest", "mistral-color"),
            ("openrouter/anthropic/claude-opus-4.5", "claude-color"),
            ("totally-unknown-model", ""),
            ("", ""),
        ];
        for (name, icon) in cases {
            assert_eq!(icon_for(name, Some(&index)), icon, "{name}");
        }
    }

    #[test]
    fn without_a_catalog_a_brand_named_in_the_model_name_is_used() {
        let empty = build(&json!({}), &ICONS, "1.0.0");
        assert_eq!(icon_for("claude-opus-4-5", Some(&empty)), "claude-color");
        assert_eq!(icon_for("mystery-7b", Some(&empty)), "");
        let no_icons = build(&catalog(), &[], "1.0.0");
        assert_eq!(icon_for("gpt-5", Some(&no_icons)), "");
    }

    #[test]
    fn bundled_icons_answer_without_the_network() {
        let icons = icons_for(&["claude-opus-4-5", "gpt-5.2", "nobody-1"]);
        assert_eq!(icons.get("claude-opus-4-5").and_then(Value::as_str), Some("claude-color"));
        assert_eq!(icons.get("gpt-5.2").and_then(Value::as_str), Some("openai"));
        assert_eq!(icons.get("nobody-1").and_then(Value::as_str), Some(""));
        let body = svg("claude-color").expect("bundled claude-color svg");
        assert!(body.starts_with(b"<svg"), "{}", String::from_utf8_lossy(&body));
        assert!(svg("not-an-icon").is_none());
        assert!(svg("../auth").is_none());
        assert!(svg("..%2Fauth").is_none());
    }

    #[test]
    fn every_service_offered_has_a_bundled_brand() {
        let mut words: BTreeSet<String> = ["openai", "claude", "moonshot", "ollama", "lmstudio", "vertexai"]
            .iter()
            .map(|word| word.to_string())
            .collect();
        for key in crate::session::services().keys() {
            let word = key.strip_suffix("-cn").unwrap_or(key);
            if word != "kimi" && word != "vertex" {
                words.insert(word.to_string());
            }
        }
        for word in words {
            let slug = icon_for(&word, None);
            assert!(!slug.is_empty(), "{word}");
            assert!(svg(&slug).expect("svg for slug").starts_with(b"<svg"), "{word} -> {slug}");
        }
    }

    #[test]
    fn every_bundled_icon_draws_nothing_but_shapes() {
        let data = index();
        let icons: HashSet<&str> = data
            .get("icons")
            .and_then(Value::as_array)
            .map(|icons| icons.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let svgs = data.get("svg").and_then(Value::as_object).expect("bundled svg map");
        assert!(!icons.is_empty());
        assert_eq!(icons, svgs.keys().map(|slug| slug.as_str()).collect());
        for (slug, body) in svgs {
            let body = body.as_str().unwrap_or_default();
            assert!(body.starts_with("<svg"), "{slug}");
            let lowered = body.to_lowercase();
            for forbidden in ["<script", "javascript:", "<foreignobject"] {
                assert!(!lowered.contains(forbidden), "{slug} contains {forbidden}");
            }
            assert!(!lowered.split_whitespace().any(|token| token.starts_with("on") && token.contains('=')), "{slug}");
        }
        assert!(LICENSE_TEXT.contains("MIT License"));
    }
}

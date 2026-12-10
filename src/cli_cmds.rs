//! The `cli.py` subcommands that do not belong in `main.rs`'s clap dispatch: logout, status, models,
//! sessions export/rm, trace, skills, stats, doctor, gc, update, check, MCP add/remove and key-service
//! login. Each returns the process exit code upstream's `cmd_*` returns and prints exactly what it
//! prints. Deviations from upstream are noted where the Rust port has no counterpart (the Copilot SDK
//! runtime, the buffered provider's missing stream events).

use crate::export::py_json_dumps_utf8;
use crate::provider;
use crate::session;
use crate::{auth, config, ui, util, VERSION};
use anyhow::Result;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// `freehand login <service>` saves an API key under the variable the provider reads it from:
/// (service, label, provider, variable name). Upstream `KEY_SERVICES`.
pub const KEY_SERVICES: &[(&str, &str, &str, &str)] = &[
    ("openai", "OpenAI", provider::RESPONSES, "OPENAI_API_KEY"),
    ("anthropic", "Anthropic", provider::ANTHROPIC, "ANTHROPIC_API_KEY"),
    ("openrouter", "OpenRouter", provider::CHAT, "OPENROUTER_API_KEY"),
    ("gemini", "Google Gemini", provider::CHAT, "GEMINI_API_KEY"),
    ("deepseek", "DeepSeek", provider::CHAT, "DEEPSEEK_API_KEY"),
    ("kimi", "Moonshot Kimi", provider::CHAT, "MOONSHOT_API_KEY"),
    ("kimi-cn", "Moonshot Kimi (CN)", provider::CHAT, "MOONSHOT_API_KEY"),
    ("qwen", "Alibaba Qwen", provider::CHAT, "DASHSCOPE_API_KEY"),
    ("qwen-cn", "Alibaba Qwen (CN)", provider::CHAT, "DASHSCOPE_API_KEY"),
    ("zai", "Z.ai GLM", provider::CHAT, "ZAI_API_KEY"),
    ("zhipu", "Zhipu GLM (CN)", provider::CHAT, "ZHIPU_API_KEY"),
    ("minimax", "MiniMax", provider::CHAT, "MINIMAX_API_KEY"),
    ("minimax-cn", "MiniMax (CN)", provider::CHAT, "MINIMAX_API_KEY"),
    ("xai", "xAI", provider::CHAT, "XAI_API_KEY"),
    ("groq", "Groq", provider::CHAT, "GROQ_API_KEY"),
    ("mistral", "Mistral", provider::CHAT, "MISTRAL_API_KEY"),
    ("bedrock", "Amazon Bedrock", provider::ANTHROPIC, "AWS_BEARER_TOKEN_BEDROCK"),
    ("bedrock-openai", "Bedrock (OpenAI API)", provider::CHAT, "AWS_BEARER_TOKEN_BEDROCK"),
    ("azure", "Azure OpenAI", provider::RESPONSES, "AZURE_OPENAI_API_KEY"),
    ("azure-claude", "Azure Foundry Claude", provider::ANTHROPIC, "ANTHROPIC_FOUNDRY_API_KEY"),
];

/// Services that take the person's Google Cloud sign-in instead of a key (upstream `GOOGLE_SERVICES`).
pub const GOOGLE_SERVICES: &[(&str, &str, &str)] = &[
    ("vertex", "Google Vertex AI", provider::CHAT),
    ("vertex-claude", "Vertex AI Claude", provider::ANTHROPIC),
];

pub fn key_service(name: &str) -> Option<(&'static str, &'static str, &'static str)> {
    KEY_SERVICES.iter().find(|(s, ..)| *s == name).map(|(_, label, prov, env)| (*label, *prov, *env))
}

fn plan_line() -> String {
    format!("Using ChatGPT plan · Manage usage: {}", auth::USAGE_URL)
}

/// The (label, provider, variable) `login`/`logout` act on for an API key: `--key-env` names its own
/// variable with no provider; otherwise the service preset. Upstream `key_target`.
fn key_target(service: &str, key_env: Option<&str>) -> Option<(String, Option<&'static str>, String)> {
    if let Some(env) = key_env {
        return Some((env.to_string(), None, env.to_string()));
    }
    key_service(service).map(|(label, prov, env)| (label.to_string(), Some(prov), env.to_string()))
}

fn read_secret(prompt: &str) -> String {
    // Upstream reads a key typed without echo (getpass) on a tty, the first line of a pipe otherwise.
    // On a tty the Rust port asks through the hidden modal loop instead (dots, no echo).
    let tty = unsafe { libc::isatty(0) == 1 && libc::isatty(1) == 1 };
    if tty {
        return crate::tui::run_secret(prompt.trim_end(), "").unwrap_or_default();
    }
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    line.trim().to_string()
}

/// Apply `--region`/`--resource`/`--deployment`/`--project` places to a service preset's settings:
/// `{place}` placeholders in its address are filled in, and a deployment names the model.
fn apply_places(extra: &mut Value, places: &[(String, String)]) {
    for (place, value) in places {
        if let Some(base) = extra.get("api_base").and_then(Value::as_str).map(String::from) {
            let filled = base.replace(&format!("{{{place}}}"), value);
            extra["api_base"] = json!(filled);
        }
        if place == "deployment" {
            extra["model"] = json!(value);
        }
    }
}

/// `freehand login <service>`: save an API key. Upstream `login_key` + `save_key`.
pub fn cmd_login_key(
    service: &str,
    key_env: Option<&str>,
    api_key: Option<String>,
    make_default: bool,
    places: &[(String, String)],
) -> i32 {
    let Some((label, provider_name, env)) = key_target(service, key_env) else {
        eprintln!("Unknown service {service:?}.");
        return 2;
    };
    let key = match api_key {
        Some(k) => k,
        None => match session::saved_api_key(Some(&env)) {
            Some(k) if std::env::var(&env).map(|v| v == k).unwrap_or(false) => k,
            _ => {
                let typed = read_secret(&format!("{label} API key ({env}): "));
                if typed.is_empty() {
                    // No key typed and none in the environment under that name: say so instead of saving nothing.
                    if session::saved_api_key(Some(&env)).is_none() {
                        eprintln!("No API key given. Set {env}, or pass --api-key.");
                        return 1;
                    }
                    return 0;
                }
                typed
            }
        },
    };
    let mut store = auth::read_store();
    // Whether anything else is already there to use (upstream `save_key`'s `others`).
    let others = store.has_login()
        || KEY_SERVICES.iter().any(|(_, _, _, e)| session::saved_api_key(Some(e)).is_some());
    if let Err(e) = store.set_api_key(&env, Some(&key)) {
        eprintln!("Could not save the API key: {e}");
        return 1;
    }
    println!(
        "Saved in {} (only your account can read it). It is used when {env} is not set in the environment.",
        auth::auth_path().display()
    );
    let Some(provider_name) = provider_name else {
        println!("Name it in the settings that use it: \"api_key_env\": \"{env}\".");
        return 0;
    };
    if !others || make_default {
        let mut extra = session::service_settings(service);
        apply_places(&mut extra, places);
        match session::set_default_provider(provider_name, Some(&extra)) {
            Ok(_) => println!("New sessions use {provider_name}."),
            Err(e) => eprintln!("Saved the key, but the settings could not be updated: {e}"),
        }
    }
    0
}

/// Save an API key under *name* in auth.json (nowhere else) and, when it is the only credential there
/// is or *default* is set, make its provider (and service preset) the one new sessions use. Returns
/// what to tell the person, and whether another provider/service is still the default. Upstream
/// `save_key`.
#[allow(clippy::too_many_arguments)]
pub fn save_key(
    label: &str,
    provider_name: Option<&str>,
    name: &str,
    key: &str,
    default: bool,
    service: Option<&str>,
    places: &[(String, String)],
    model: Option<&str>,
) -> (Vec<String>, bool) {
    let mut store = auth::read_store();
    let copilot_ready = session::saved_api_key(Some("COPILOT_GITHUB_TOKEN")).is_some()
        || std::env::var("GH_TOKEN").map(|v| !v.is_empty()).unwrap_or(false);
    let others = store.has_login()
        || copilot_ready
        || KEY_SERVICES.iter().any(|(_, _, _, e)| session::saved_api_key(Some(e)).is_some());
    if let Err(e) = store.set_api_key(name, Some(key)) {
        return (vec![format!("Could not save the API key: {e}")], false);
    }
    let mut said = vec![format!(
        "Saved in {} (only your account can read it). It is used when {name} is not set in the environment.",
        auth::auth_path().display()
    )];
    let Some(provider_name) = provider_name else {
        said.push(format!("Name it in the settings that use it: \"api_key_env\": \"{name}\"."));
        return (said, false);
    };
    let extra = session::settings_for_service(service.unwrap_or(""), places, model);
    let settings = session::read_settings().unwrap_or_else(|_| json!({}));
    let current = settings.get("provider").and_then(Value::as_str).unwrap_or(provider::RESPONSES);
    let same_service = current == provider_name
        && extra
            .as_object()
            .map(|obj| obj.iter().all(|(k, v)| k == "model" || settings.get(k) == Some(v)))
            .unwrap_or(true);
    if default || (!same_service && !others) {
        match session::set_default_provider(provider_name, Some(&extra)) {
            Ok(dropped) => {
                let gone = if dropped.is_empty() {
                    ".".to_string()
                } else {
                    format!(
                        " (removed the previous provider's {} from {}).",
                        dropped.join(", "),
                        session::settings_path().display()
                    )
                };
                said.push(format!("New sessions use {label}{gone}"));
                return (said, false);
            }
            Err(e) => {
                said.push(format!("Saved the key, but the settings could not be updated: {e}"));
                return (said, false);
            }
        }
    }
    (said, !same_service)
}

/// On a machine reached over SSH, or in a container, the browser that signs in is on another
/// computer, and the sign-in ends at 127.0.0.1 on this one, which that browser cannot reach. What
/// to do about it, or None here (upstream `remote_sign_in`).
pub fn remote_sign_in(port: u16) -> Option<String> {
    if std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some() {
        return Some(format!(
            "This is a remote machine: the sign-in ends at 127.0.0.1:{port} here. Forward that port from \
             your own computer first (ssh -L {port}:127.0.0.1:{port} <this host>), then open the link there."
        ));
    }
    if Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists() {
        return Some(
            "This is a container: the sign-in ends at 127.0.0.1:{port} inside it, which your browser cannot \
             reach. Sign in on your own machine instead (see docs/container.md), or publish the port."
                .replace("{port}", &port.to_string()),
        );
    }
    None
}

/// `freehand login vertex[-claude]`: name the Google Cloud project; the sign-in itself is Google's
/// (`gcloud auth application-default login`), which Freehand only reads. Upstream `login_google`.
pub fn cmd_login_google(service: &str, places: &[(String, String)]) -> i32 {
    let Some((_, label, _)) = GOOGLE_SERVICES.iter().find(|(s, ..)| *s == service) else {
        eprintln!("Unknown service {service:?}.");
        return 2;
    };
    if let Some(problem) = auth::google_problem() {
        eprintln!("{problem}");
        return 1;
    }
    let mut extra = session::service_settings(service);
    apply_places(&mut extra, places);
    let mut settings = session::read_settings().unwrap_or_else(|_| json!({}));
    if let Some(obj) = extra.as_object() {
        for (k, v) in obj {
            settings[k] = v.clone();
        }
    }
    if let Err(e) = session::write_settings(&settings) {
        eprintln!("Could not save the settings: {e}");
        return 1;
    }
    println!("Google Cloud sign-in set up for {label}; new sessions use its credentials.");
    0
}

/// Revoke a refresh token at the issuer's revocation endpoint (discovered from the OpenID
/// configuration), three attempts with growing pauses. Upstream `auth.logout`'s first half.
fn revoke_refresh_token(account: &auth::Account) -> bool {
    let issuer = std::env::var("FREEHAND_AUTH_ISSUER").unwrap_or_else(|_| "https://auth.openai.com".into());
    let client = match reqwest::blocking::Client::builder().timeout(Duration::from_secs(15)).build() {
        Ok(c) => c,
        Err(_) => return false,
    };
    for attempt in 0..3 {
        let attempt_result = (|| -> Result<bool, Box<dyn std::error::Error>> {
            let config: Value = client.get(format!("{issuer}/.well-known/openid-configuration")).send()?.json()?;
            let endpoint = config.get("revocation_endpoint").and_then(Value::as_str).ok_or("no revocation endpoint")?;
            let resp = client
                .post(endpoint)
                .form(&[
                    ("token", account.refresh_token.as_str()),
                    ("token_type_hint", "refresh_token"),
                    ("client_id", account.client_id.as_str()),
                ])
                .send()?;
            Ok(resp.status().is_success())
        })();
        match attempt_result {
            Ok(true) => return true,
            Ok(false) => return false, // a 4xx: retrying will not change the answer
            Err(_) => std::thread::sleep(Duration::from_secs(attempt as u64 + 1)),
        }
    }
    false
}

/// Revoke the ChatGPT sign-in and clear it from the store; whether revocation was confirmed.
/// Upstream `auth.logout`.
pub fn logout_chatgpt() -> bool {
    let Some(account) = auth::active_account() else { return true };
    if account.refresh_token.is_empty() {
        return true;
    }
    let revoked = revoke_refresh_token(&account);
    let mut store = auth::read_store();
    store.accounts.remove(&account.subject);
    if store.active.as_deref() == Some(account.subject.as_str()) {
        store.active = None;
    }
    let _ = auth::write_store(&store);
    revoked
}

/// `freehand logout [service] [--key-env NAME]`. Upstream `cmd_logout`.
pub fn cmd_logout(service: &str, key_env: Option<&str>) -> i32 {
    if service == "copilot" && key_env.is_none() {
        // Deviation: upstream asks the official Copilot SDK runtime to sign out; this build has no
        // such runtime, so it can only drop a Copilot token saved under COPILOT_GITHUB_TOKEN.
        let env = "COPILOT_GITHUB_TOKEN";
        let mut store = auth::read_store();
        if store.api_keys().contains_key(env) {
            let _ = store.set_api_key(env, None);
            println!("Removed the saved {env} API key.");
        } else {
            println!("Not signed in with GitHub Copilot.");
        }
        return 0;
    }
    let mut store = auth::read_store();
    if let Some((label, _, env)) = key_target(service, key_env) {
        let had = store.api_keys().contains_key(&env);
        if had {
            let _ = store.set_api_key(&env, None);
        }
        println!(
            "{}",
            if had {
                format!("Removed the saved {label} API key.")
            } else {
                format!("No {label} API key is saved.")
            }
        );
        return 0;
    }
    let Some(account) = auth::active_account() else {
        println!("Not signed in.");
        return 0;
    };
    if account.refresh_token.is_empty() {
        println!("Not signed in.");
        return 0;
    }
    let revoked = logout_chatgpt();
    if revoked {
        println!("Signed out; the refresh token was revoked.");
    } else {
        println!(
            "Signed out locally, but revocation could not be confirmed. To be sure, disconnect Freehand in ChatGPT \
             Settings > Security and login > Sign in with ChatGPT."
        );
    }
    0
}

/// `freehand status`: every credential Freehand could use, without showing any of them. Upstream
/// `cmd_status` (the Copilot line reads token presence; there is no SDK runtime here).
pub fn cmd_status() -> i32 {
    let store = auth::read_store();
    let account = auth::active_account();
    let signed_in = account.as_ref().map(|a| !a.refresh_token.is_empty()).unwrap_or(false);
    if let Some(acct) = &account {
        if signed_in {
            let who = if acct.email.is_empty() { acct.subject.clone() } else { acct.email.clone() };
            println!("Signed in with ChatGPT as {who}");
            if acct.plan_usage {
                println!("{}", plan_line());
            } else {
                println!("Plan usage is not enabled for this sign-in; run `freehand login` again and allow it.");
            }
            let left = acct.expires_at - util::now();
            if left > 0.0 {
                println!("Access token: valid for {} min (refreshed automatically)", (left / 60.0) as i64);
            } else {
                println!("Access token: expired (refreshed automatically)");
            }
        }
    }
    if !signed_in {
        println!("Not signed in with ChatGPT (`freehand login`).");
    }
    let mut names: BTreeSet<String> = KEY_SERVICES.iter().map(|(_, _, _, e)| e.to_string()).collect();
    names.extend(store.api_keys().keys().cloned());
    let mut found_any = false;
    for name in &names {
        let in_env = std::env::var(name).map(|v| !v.is_empty()).unwrap_or(false);
        if in_env {
            println!("API key {name}: environment");
            found_any = true;
        } else if store.api_keys().contains_key(name) {
            println!("API key {name}: saved");
            found_any = true;
        }
    }
    if !found_any {
        println!("No API keys (`freehand login openai`, `freehand login anthropic`, or the environment).");
    }
    let copilot_ready = session::saved_api_key(Some("COPILOT_GITHUB_TOKEN")).is_some()
        || std::env::var("GH_TOKEN").map(|v| !v.is_empty()).unwrap_or(false);
    if copilot_ready {
        println!("GitHub Copilot: configured (official runtime verifies credentials when used).");
    }
    let settings = session::load_settings();
    let provider_name = settings.get("provider").and_then(Value::as_str).unwrap_or(provider::RESPONSES);
    println!(
        "Provider of new sessions: {provider_name}{}",
        if session::gateway().is_some() { " (through the gateway in config.json)" } else { "" }
    );
    println!("Credentials: {}", auth::auth_path().display());
    if signed_in || found_any || copilot_ready { 0 } else { 1 }
}

/// Sync pricing/context windows from the model catalog into `models.json`. Upstream
/// `session.sync_catalog`; returns how many entries were updated (0 also when sync is disabled).
fn sync_catalog(catalog_url: Option<&str>) -> Result<usize, String> {
    const DEFAULT_CATALOG_URL: &str = "https://models.dev/api.json";
    let settings = session::load_settings();
    let target: Option<String> = match catalog_url {
        Some(url) => Some(url.to_string()),
        None => match settings.get("model_catalog_url") {
            Some(Value::Null) => None,
            Some(Value::String(s)) if s.is_empty() => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(other) => Some(other.to_string()),
            None => Some(DEFAULT_CATALOG_URL.to_string()),
        },
    };
    let Some(target) = target.filter(|s| !s.is_empty()) else { return Ok(0) };
    let raw: Value = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())?
        .get(&target)
        .send()
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .json()
        .map_err(|e| e.to_string())?;
    if !raw.is_object() {
        return Ok(0);
    }
    let mut updates: Map<String, Value> = crate::modelmetadata::build(&raw)
        .as_object().cloned().unwrap_or_default();
    let efforts = crate::modelmetadata::build_efforts(&raw);
    for prov in raw.as_object().unwrap().values() {
        let Some(models) = prov.get("models").and_then(Value::as_object) else { continue };
        for (slug, info) in models {
            if !info.is_object() {
                continue;
            }
            let mut entry = Map::new();
            if let Some(name) = info.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                entry.insert("display_name".to_string(), json!(name));
            }
            if let Some(cost) = info.get("cost").filter(|c| c.is_object()) {
                if let (Some(inp), Some(out)) = (cost.get("input").and_then(Value::as_f64), cost.get("output").and_then(Value::as_f64)) {
                    let cr = cost.get("cache_read").and_then(Value::as_f64).unwrap_or(0.0);
                    let cw = cost.get("cache_write").and_then(Value::as_f64).unwrap_or(inp);
                    entry.insert(
                        "pricing".to_string(),
                        json!({"input": inp / 1e6, "cached_input": cr / 1e6, "cache_write": cw / 1e6, "output": out / 1e6}),
                    );
                }
            }
            if entry.is_empty() {
                continue;
            }
            let bare = slug.rsplit('/').next().unwrap_or(slug);
            for key in [slug.as_str(), bare] {
                let slot = updates.entry(key.to_string()).or_insert_with(|| json!({}));
                if let Some(slot_obj) = slot.as_object_mut() {
                    for (k, v) in &entry {
                        slot_obj.insert(k.clone(), v.clone());
                    }
                }
            }
        }
    }
    if updates.is_empty() {
        return Ok(0);
    }
    let cache = session::models_cache();
    let mut known: Map<String, Value> = cache.get("models").and_then(Value::as_object).cloned().unwrap_or_default();
    for (slug, entry) in &updates {
        let mut merged: Map<String, Value> = known.get(slug).and_then(Value::as_object).cloned().unwrap_or_default();
        if let Some(entry_obj) = entry.as_object() {
            for (k, v) in entry_obj {
                merged.insert(k.clone(), v.clone());
            }
        }
        known.insert(slug.clone(), Value::Object(merged));
    }
    let efforts_value = if efforts.is_empty() {
        cache.get("efforts").cloned().unwrap_or_else(|| json!({}))
    } else {
        serde_json::to_value(&efforts).unwrap_or_else(|_| json!({}))
    };
    let now = util::now();
    session::atomic_write_json(
        &config::home().join("models.json"),
        &json!({"fetched": now, "catalog_synced": now, "models": known, "efforts": efforts_value}),
    )
    .map_err(|e| e.to_string())?;
    Ok(updates.len())
}

/// `freehand models [--provider P] [--sync [--catalog-url URL]]`. Upstream `cmd_models`.
pub fn cmd_models(provider_arg: Option<&str>, sync: bool, catalog_url: Option<&str>) -> i32 {
    if sync {
        match sync_catalog(catalog_url) {
            Ok(count) => {
                if count > 0 {
                    println!("Synced {count} model entries into {}.", config::home().join("models.json").display());
                } else {
                    println!("Catalog sync is disabled (`model_catalog_url` is empty/null) or returned no entries.");
                }
                return 0;
            }
            Err(e) => {
                eprintln!("Could not sync model catalog: {e}");
                return 1;
            }
        }
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let settings = session::load_settings();
    let gw = if provider_arg.is_none() { session::gateway() } else { None };
    let name = provider_arg
        .map(String::from)
        .or_else(|| settings.get("provider").and_then(Value::as_str).map(String::from))
        .unwrap_or_else(|| provider::RESPONSES.to_string());
    if name == provider::COPILOT {
        // Deviation: listing Copilot models needs the official SDK runtime, which this build lacks.
        eprintln!(
            "Could not list Copilot models: the Copilot runtime is not available in this build; enter a model ID manually."
        );
        return 1;
    }
    let prov = provider::get(&name);
    let mine = settings.get("provider").and_then(Value::as_str).unwrap_or(provider::RESPONSES) == name;
    let base = gw
        .as_ref()
        .and_then(|g| g.get("api_base").and_then(Value::as_str).map(String::from))
        .or_else(|| if mine { settings.get("api_base").and_then(Value::as_str).map(String::from) } else { None })
        .unwrap_or_else(|| prov.api_base.to_string());
    let env = gw
        .as_ref()
        .and_then(|g| g.get("api_key_env").and_then(Value::as_str).map(String::from))
        .or_else(|| if mine { settings.get("api_key_env").and_then(Value::as_str).map(String::from) } else { None })
        .unwrap_or_else(|| prov.api_key_env.to_string());
    if base.is_empty() {
        eprintln!("This provider has no address of its own: set \"api_base\" in config.json.");
        return 1;
    }
    let mut overrides = json!({"provider": name, "api_base": base, "api_key_env": env});
    if name == provider::RESPONSES && gw.is_none() && auth::read_store().has_login() {
        overrides["auth"] = json!("chatgpt");
    }
    if overrides.get("auth").and_then(Value::as_str) != Some("chatgpt") {
        // Upstream: with no key for the provider's own address, say what is missing before any request.
        let no_key = session::saved_api_key(Some(&env)).is_none();
        let own_address = !prov.api_base.is_empty()
            && base.trim_end_matches('/') == prov.api_base.trim_end_matches('/');
        if no_key && own_address {
            eprintln!(
                "{}",
                session::credentials_problem(&json!({"provider": name}))
                    .unwrap_or_else(|| format!("Set {env}."))
            );
            return 1;
        }
    }
    let cfg = session::new_config(&cwd, false, Some(&overrides));
    match ui::fetch_models(&cfg) {
        Ok(models) => {
            for m in models {
                println!("{m}");
            }
            0
        }
        Err(e) => {
            let (_, message) = crate::connections::discovery_error(&e);
            eprintln!("{message}");
            1
        }
    }
}

fn find_session(id: &str) -> Option<PathBuf> {
    session::find(id)
        .or_else(|| session::resolve(id).ok())
        .filter(|p| p.is_dir())
}

fn fmt_local_time(epoch: f64) -> String {
    chrono::DateTime::from_timestamp(epoch as i64, 0)
        .map(|dt| dt.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

/// `freehand sessions [list|export|rm] [ID] [--all] [--limit N] [-o FILE] [--html] [-y]`.
/// Upstream `cmd_sessions`.
#[allow(clippy::too_many_arguments)]
pub fn cmd_sessions(
    action: Option<&str>,
    id: Option<&str>,
    all: bool,
    limit: usize,
    output: Option<&str>,
    html: bool,
    yes: bool,
) -> i32 {
    let action = action.unwrap_or("list");
    if action == "export" || action == "rm" {
        let Some(id) = id else {
            eprintln!("No single session matches {id:?} (see `freehand sessions`).");
            return 1;
        };
        let Some(d) = find_session(id) else {
            eprintln!("No single session matches {id:?} (see `freehand sessions`).");
            return 1;
        };
        if action == "export" {
            let to_html = html
                || output.map(|o| {
                    let lower = o.to_lowercase();
                    lower.ends_with(".html") || lower.ends_with(".htm")
                }).unwrap_or(false);
            let text = if to_html { crate::export::export_html(&d) } else { session::export_markdown(&d) };
            match output {
                Some(path) => {
                    if let Err(e) = std::fs::write(path, &text) {
                        eprintln!("Could not write {path}: {e}");
                        return 1;
                    }
                    println!("Exported to {path}");
                }
                None => println!("{text}"),
            }
            return 0;
        }
        // rm
        if !yes {
            let name = d.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let title = session::info(&d).get("title").and_then(Value::as_str).map(String::from).unwrap_or_default();
            print!("Delete session {name} ({})? [y/N] ", if title.is_empty() { "untitled" } else { &title });
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            let _ = std::io::stdin().lock().read_line(&mut line);
            if line.trim_end_matches(['\n', '\r']).to_lowercase() != "y" {
                return 1;
            }
        }
        let name = d.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        ui::discard(&d);
        println!("Deleted {name}");
        return 0;
    }
    // list
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let cwd_str = cwd.display().to_string();
    let mut rows = session::all_sessions();
    if !all {
        rows.retain(|r| r.get("cwd").and_then(Value::as_str).map(|c| c == cwd_str).unwrap_or(false));
    }
    for r in rows.iter().take(limit) {
        let sid = r
            .get("id")
            .and_then(Value::as_str)
            .map(String::from)
            .or_else(|| r.get("path").and_then(Value::as_str).and_then(|p| {
                Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned())
            }))
            .unwrap_or_default();
        let when = fmt_local_time(r.get("updated").and_then(Value::as_f64).unwrap_or(0.0));
        let meta = r.get("meta").cloned().unwrap_or_else(|| json!({}));
        let calls = meta.get("model_calls").and_then(Value::as_i64).unwrap_or(0);
        let input = meta.get("input_tokens").and_then(Value::as_f64).unwrap_or(0.0);
        let title: String = r
            .get("title")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .unwrap_or("(untitled)")
            .chars()
            .take(60)
            .collect();
        let where_ = if all { format!("  {}", r.get("cwd").and_then(Value::as_str).unwrap_or("")) } else { String::new() };
        println!("{sid}  {when}  {calls:>4} calls  {:>6.2}M in  {title}{where_}", input / 1e6);
    }
    if rows.is_empty() {
        println!("{}", if all { "No sessions yet." } else { "No sessions here yet." });
    }
    0
}

// ---- call trace reading (upstream runtime/calltrace.py Reader) ----------------------------------- //

fn lines_json(path: &Path) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).collect()
}

fn mark_cache_points(items: Vec<Value>, points: Option<&Value>) -> Vec<Value> {
    let Some(points) = points.and_then(Value::as_array) else { return items };
    let mut out = items;
    for point in points {
        let Some(idx) = point.as_u64().map(|n| n as usize) else { continue };
        if idx >= out.len() {
            continue;
        }
        if let Some(content) = out[idx].get("content").and_then(Value::as_array) {
            if let Some(last) = content.last().and_then(Value::as_object) {
                let mut marked = last.clone();
                marked.insert("cache_control".to_string(), json!({"type": "ephemeral"}));
                let mut new_content: Vec<Value> = content[..content.len() - 1].to_vec();
                new_content.push(Value::Object(marked));
                out[idx]["content"] = Value::Array(new_content);
            }
        }
    }
    out
}

/// Rebuilds what a run's model calls sent and received from its trace dir (upstream `calltrace.Reader`).
pub struct TraceReader {
    pub blobs: HashMap<String, Value>,
    pub requests: BTreeMap<i64, Value>,
    pub responses: HashMap<i64, Vec<Value>>,
    pub edits: Vec<Value>,
}

impl TraceReader {
    pub fn load(dir: &Path) -> Self {
        let mut blobs = HashMap::new();
        for rec in lines_json(&dir.join("blobs.jsonl")) {
            if let (Some(h), Some(v)) = (rec.get("h").and_then(Value::as_str), rec.get("v").cloned()) {
                blobs.insert(h.to_string(), v);
            }
        }
        let mut reader = Self { blobs, requests: BTreeMap::new(), responses: HashMap::new(), edits: Vec::new() };
        let mut last: Vec<String> = Vec::new();
        for mut rec in lines_json(&dir.join("requests.jsonl")) {
            match rec.get("kind").and_then(Value::as_str) {
                Some("request") => {
                    let keep = rec.get("keep").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let add: Vec<String> = rec
                        .get("add")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                        .unwrap_or_default();
                    let mut list: Vec<String> = last.iter().take(keep).cloned().collect();
                    list.extend(add);
                    last = list.clone();
                    rec["list"] = json!(list);
                    if let Some(n) = rec.get("n").and_then(Value::as_i64) {
                        reader.requests.insert(n, rec);
                    }
                }
                Some("edit") => reader.edits.push(rec),
                Some("response") => {
                    if let Some(n) = rec.get("n").and_then(Value::as_i64) {
                        reader.responses.entry(n).or_default().push(rec);
                    }
                }
                _ => {}
            }
        }
        reader
    }

    /// Request n exactly as it was sent.
    pub fn body(&self, n: i64) -> Option<Value> {
        let rec = self.requests.get(&n)?;
        let frame_hash = rec.get("frame").and_then(Value::as_str)?;
        let mut frame = match self.blobs.get(frame_hash)?.as_object()?.clone() {
            obj => obj,
        };
        let key = rec.get("key").and_then(Value::as_str)?.to_string();
        let items: Vec<Value> = rec
            .get("list")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|h| h.as_str().and_then(|hash| self.blobs.get(hash).cloned()))
                    .collect()
            })
            .unwrap_or_default();
        frame.insert(key, Value::Array(mark_cache_points(items, rec.get("cache_points"))));
        Some(Value::Object(frame))
    }

    /// Whether request n rebuilds byte-for-byte to the recorded hash: Python's `json.dumps` of the
    /// rebuilt body, hashed (upstream `Reader.check`).
    pub fn check(&self, n: i64) -> bool {
        let (Some(body), Some(want)) = (self.body(n), self.requests.get(&n).and_then(|r| r.get("sha")).and_then(Value::as_str)) else {
            return false;
        };
        util::sha(crate::export::py_json_dumps(&body).as_bytes()) == want
    }
}

/// Python `json.dumps(value, indent=1, ensure_ascii=False)`.
fn dumps_indent1(value: &Value) -> String {
    fn dump(value: &Value, level: usize, out: &mut String) {
        match value {
            Value::Array(items) => {
                if items.is_empty() {
                    out.push_str("[]");
                    return;
                }
                out.push_str("[\n");
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(",\n");
                    }
                out.push_str(&" ".repeat(level + 1));
                    dump(item, level + 1, out);
                }
                out.push('\n');
                out.push_str(&" ".repeat(level));
                out.push(']');
            }
            Value::Object(map) => {
                if map.is_empty() {
                    out.push_str("{}");
                    return;
                }
                out.push_str("{\n");
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push_str(",\n");
                    }
                    out.push_str(&" ".repeat(level + 1));
                    out.push_str(&py_json_dumps_utf8(&Value::String(k.clone())));
                    out.push_str(": ");
                    dump(v, level + 1, out);
                }
                out.push('\n');
                out.push_str(&" ".repeat(level));
                out.push('}');
            }
            _ => out.push_str(&py_json_dumps_utf8(value)),
        }
    }
    let mut out = String::new();
    dump(value, 0, &mut out);
    out
}

/// `freehand trace [ID] [--request N] [--verify] [-o FILE]`. Upstream `cmd_trace`.
pub fn cmd_trace(id: Option<&str>, request: Option<i64>, verify: bool, output: Option<&str>) -> i32 {
    let dir: Option<PathBuf> = match id {
        Some(id) => find_session(id),
        None => {
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            session::for_cwd(&cwd, false)
                .first()
                .and_then(|r| r.get("path").and_then(Value::as_str).map(PathBuf::from))
        }
    };
    let Some(d) = dir else {
        match id {
            Some(id) => eprintln!("No single session matches {id:?} (see `freehand sessions`)."),
            None => eprintln!("No session here yet (pass a session ID)."),
        }
        return 1;
    };
    let trace_dir = ui::trace_dir_for(&d);
    let reader = TraceReader::load(&trace_dir);
    let name = d.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if reader.requests.is_empty() {
        eprintln!("{name} has no call trace: sessions record one from this version of Freehand on.");
        return 1;
    }
    if let Some(n) = request {
        if !reader.requests.contains_key(&n) {
            let max = reader.requests.keys().max().copied().unwrap_or(0);
            eprintln!("No request {n}; this session has 1 to {max}.");
            return 1;
        }
        let text = format!("{}\n", dumps_indent1(&reader.body(n).unwrap_or(Value::Null)));
        match output {
            Some(path) => {
                if let Err(e) = std::fs::write(path, &text) {
                    eprintln!("Could not write {path}: {e}");
                    return 1;
                }
                println!(
                    "Request {n} written to {path}{}",
                    if reader.check(n) { "" } else { " (it does NOT match the recorded hash)" }
                );
            }
            None => print!("{text}"),
        }
        return 0;
    }
    if verify {
        let bad: Vec<i64> = reader.requests.keys().copied().filter(|n| !reader.check(*n)).collect();
        let good = reader.requests.len() - bad.len();
        if bad.is_empty() {
            println!("{good} of {} requests rebuild exactly as sent", reader.requests.len());
            0
        } else {
            println!(
                "{good} of {} requests rebuild exactly as sent; these do not: {}",
                reader.requests.len(),
                bad.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", ")
            );
            1
        }
    } else {
        let mut edits_by_turn: BTreeMap<i64, Vec<Value>> = BTreeMap::new();
        for ev in &reader.edits {
            if let Some(turn) = ev.get("turn").and_then(Value::as_i64) {
                edits_by_turn.entry(turn).or_default().push(ev.clone());
            }
        }
        let total_edits: usize = edits_by_turn.values().map(|v| v.len()).sum();
        let size: u64 = std::fs::read_dir(&trace_dir)
            .map(|entries| {
                entries.flatten()
                    .filter(|e| e.path().is_file())
                    .filter_map(|e| e.metadata().ok())
                    .map(|m| m.len())
                    .sum()
            })
            .unwrap_or(0);
        let failed = reader.responses.values().flatten().filter(|x| !crate::export::py_truthy(&json!(x.get("ok").cloned().unwrap_or(Value::Null)))).count();
        println!("{name} · {} requests ({failed} failed) · {total_edits} context edits · trace {:.1} MB", reader.requests.len(), size as f64 / 1e6);
        println!("   #  turn  items   new  outcome");
        for (n, rec) in &reader.requests {
            let turn = rec.get("turn").and_then(Value::as_i64).unwrap_or(0);
            // An edit recorded in turn t is first sent with turn t + 1.
            if let Some(evs) = edits_by_turn.remove(&(turn - 1)) {
                for ev in evs {
                    println!(
                        "      edit ({}): {} items removed, {} written, {} in the transcript after it",
                        ev.get("when").and_then(Value::as_str).unwrap_or(""),
                        ev.get("removed").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0),
                        ev.get("added").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0),
                        ev.get("after").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0),
                    );
                }
            }
            let outcome = match reader.responses.get(n).and_then(|v| v.last()) {
                Some(o) if crate::export::py_truthy(&json!(o.get("ok").cloned().unwrap_or(Value::Null))) => {
                    let u = o.get("usage").cloned().unwrap_or_else(|| json!({}));
                    format!(
                        "ok · {} in, {} out",
                        fmt_commas(u.get("input_tokens").and_then(Value::as_i64).unwrap_or(0)),
                        fmt_commas(u.get("output_tokens").and_then(Value::as_i64).unwrap_or(0))
                    )
                }
                Some(o) => format!(
                    "failed: {}",
                    o.get("status")
                        .map(|v| v.to_string())
                        .filter(|s| s != "null")
                        .or_else(|| o.get("error_type").and_then(Value::as_str).map(String::from))
                        .unwrap_or_else(|| "no answer".to_string())
                ),
                None => "no outcome (cut short)".to_string(),
            };
            println!(
                "{n:>4}  {turn:>4}  {:>5}  {:>4}  {outcome}",
                rec.get("items").and_then(Value::as_i64).unwrap_or(0),
                rec.get("add").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0),
            );
        }
        println!("freehand trace ID --request N prints a request exactly as sent; --verify checks them all.");
        0
    }
}

fn fmt_commas(n: i64) -> String {
    let raw = n.to_string();
    let (sign, digits) = match raw.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", raw.as_str()),
    };
    let mut grouped = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    format!("{sign}{grouped}")
}

/// `freehand skills`: the skills a session started here would be told about, and where they are
/// looked for. Upstream `cmd_skills`.
pub fn cmd_skills() -> i32 {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let trusted = session::trust(&cwd) == Some(true);
    let found = session::skills(&cwd, trusted);
    for s in &found {
        let desc: String = s.description.chars().take(100).collect();
        println!("{}  {}\n    {}", s.name, desc, s.path);
    }
    if found.is_empty() {
        println!("No skills. A skill is a directory with a SKILL.md that opens with `name:` and `description:`, in:");
        for d in session::skill_dirs(&cwd, trusted) {
            println!("  {}", d.display());
        }
    }
    if !trusted {
        println!("This folder is not trusted, so its own skills are left out.");
    }
    0
}

fn fmt_g(days: f64) -> String {
    // Python's `%g` for the values --days takes.
    if days == days.trunc() && days.abs() < 1e7 {
        format!("{}", days as i64)
    } else if (1e-4..1e7).contains(&days.abs()) {
        let s = format!("{days:.6}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        format!("{days:e}")
    }
}

/// `freehand stats [--days N] [--by-model]`. Upstream `cmd_stats`.
pub fn cmd_stats(days: f64, by_model: bool) -> i32 {
    let by = crate::stats::collect(days);
    println!(
        "Token use in the last {} days (Freehand sessions; Codex and Claude Code from their local logs)",
        fmt_g(days)
    );
    for line in crate::stats::report(&by, by_model) {
        println!("{line}");
    }
    if by.is_empty() {
        println!("Nothing recorded in this period.");
    }
    0
}

// ---- doctor / gc helpers -------------------------------------------------------------------------- //

fn which(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let p = PathBuf::from(name);
        return if p.is_file() { Some(p) } else { None };
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Total bytes under *path* (a file counts its own size; missing counts 0). Upstream `_dir_bytes`:
/// `os.walk` does not follow symlinked directories, but a file's size follows its link.
pub fn dir_bytes(path: &Path) -> u64 {
    let Ok(meta) = std::fs::metadata(path) else { return 0 };
    if !meta.is_dir() {
        return meta.len();
    }
    let mut total = 0;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let p = entry.path();
            match entry.file_type() {
                Ok(ft) if ft.is_dir() => total += dir_bytes(&p),
                _ => total += std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0),
            }
        }
    }
    total
}

/// Human-readable size, upstream `_fmt_bytes` (including its loop shape).
pub fn fmt_bytes(n: u64) -> String {
    let mut value = n as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if value < 1024.0 || unit == "GB" {
            return if unit == "B" { format!("{} B", value as i64) } else { format!("{value:.1} {unit}") };
        }
        value /= 1024.0;
    }
    format!("{} B", value as i64)
}

fn mtime_secs(path: &Path) -> Option<f64> {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .map(|t| t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0))
}

/// `freehand doctor`: offline environment and security self-check, zero API calls. Upstream
/// `cmd_doctor` (the header names the OS instead of the Python version).
pub fn cmd_doctor() -> i32 {
    let mut ok = true;
    let row = |passed: Option<bool>, label: &str, detail: &str, ok: &mut bool| {
        if passed == Some(false) {
            *ok = false;
        }
        let mark = match passed {
            Some(true) => "✓",
            None => "!",
            Some(false) => "✗",
        };
        println!("  {mark} {label:<16} {detail}");
    };
    println!("Freehand {VERSION} doctor ({})", std::env::consts::OS);
    // Git (needed for /undo snapshots and @file indexing)
    match which("git") {
        Some(git_bin) => {
            let ver = std::process::Command::new(&git_bin)
                .arg("--version")
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default();
            row(Some(true), "git", &ver, &mut ok);
        }
        None => row(None, "git", "not found (/undo snapshots disabled)", &mut ok),
    }
    // Shell
    let shell_bin = which("bash").or_else(|| which("sh"));
    row(
        Some(shell_bin.is_some()),
        "shell",
        &shell_bin.map(|p| p.display().to_string()).unwrap_or_else(|| "neither bash nor sh found on PATH".to_string()),
        &mut ok,
    );
    // Credentials & private file permissions
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let cfg = session::new_config(&cwd, true, None);
    let problem = session::credentials_problem(&cfg);
    row(
        Some(problem.is_none()),
        "credentials",
        if problem.is_none() { "configured" } else { "not configured — run `freehand login` or set an API key" },
        &mut ok,
    );
    let home = config::home();
    for fname in ["auth.json", "web.json"] {
        let fp = home.join(fname);
        if fp.exists() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = std::fs::metadata(&fp) {
                    let mode = meta.permissions().mode() & 0o777;
                    let safe = mode & 0o077 == 0;
                    let detail = format!(
                        "mode {:#o}{}",
                        mode,
                        if safe { String::new() } else { format!(" (too open; run `chmod 600 {}`)", fp.display()) }
                    );
                    row(Some(safe), fname, &detail, &mut ok);
                }
            }
            #[cfg(not(unix))]
            {
                let _ = &fp;
            }
        }
    }
    // Proxy & tools
    let proxies: Vec<String> = ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "NO_PROXY"]
        .iter()
        .filter_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()).map(|v| format!("{k}={v}")))
        .collect();
    let proxy_detail = if proxies.is_empty() { "none".to_string() } else { proxies.join(", ") };
    row(Some(true), "proxy", &proxy_detail, &mut ok);
    let editor = std::env::var("VISUAL").ok().filter(|v| !v.is_empty())
        .or_else(|| std::env::var("EDITOR").ok().filter(|v| !v.is_empty()))
        .unwrap_or_else(|| "unset".to_string());
    let clip = if cfg!(target_os = "macos") {
        "osascript".to_string()
    } else {
        which("wl-paste").or_else(|| which("xclip")).map(|p| p.display().to_string()).unwrap_or_else(|| "none".to_string())
    };
    row(
        Some(true),
        "tools",
        &format!("editor={editor}, clipboard={clip}, node={}", if which("node").is_some() { "yes" } else { "no" }),
        &mut ok,
    );
    // Disk usage under ~/.freehand
    let sizes: Vec<(&str, u64)> = ["sessions", "trace", "snapshots", "trash", "web.log"]
        .iter()
        .map(|name| (*name, dir_bytes(&home.join(name))))
        .collect();
    let total: u64 = sizes.iter().map(|(_, v)| *v).sum();
    let parts: Vec<String> = sizes.iter().filter(|(_, v)| *v > 0).map(|(k, v)| format!("{k} {}", fmt_bytes(*v))).collect();
    let detail = if parts.is_empty() {
        "0 B (empty)".to_string()
    } else {
        format!("{} ({})", fmt_bytes(total), parts.join(", "))
    };
    let detail = if total > 1_000_000_000 { format!("{detail} — run `freehand gc`") } else { detail };
    row(Some(total <= 1_000_000_000), "disk", &detail, &mut ok);
    if ok { 0 } else { 1 }
}

fn sorted_entries(dir: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| rd.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    entries.sort();
    entries
}

fn run_git_gc_quiet(repo: &Path) {
    let Ok(mut child) = std::process::Command::new("git")
        .arg(format!("--git-dir={}", repo.display()))
        .args(["gc", "--auto", "--quiet"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return;
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => break,
        }
    }
}

/// `freehand gc [--days N] [--dry-run]`: reclaim disk space under ~/.freehand. Upstream `cmd_gc`.
pub fn cmd_gc(days: f64, dry_run: bool) -> i32 {
    let home = config::home();
    let cutoff = util::now() - days.max(0.0) * 86400.0;
    let dry = dry_run;
    let mut freed: u64 = 0;
    let mut actions: Vec<String> = Vec::new();

    fn remove(path: &Path, label: &str, dry: bool, freed: &mut u64, actions: &mut Vec<String>) {
        let size = dir_bytes_pub(path);
        *freed += size;
        actions.push(format!("  {} {label} ({})", if dry { "would remove" } else { "removed" }, fmt_bytes_pub(size)));
        if !dry {
            let is_symlink = std::fs::symlink_metadata(path).map(|m| m.file_type().is_symlink()).unwrap_or(false);
            if path.is_dir() && !is_symlink {
                let _ = std::fs::remove_dir_all(path);
            } else {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    // Local re-exports so the nested fn can share the helpers below.
    fn dir_bytes_pub(path: &Path) -> u64 { dir_bytes(path) }
    fn fmt_bytes_pub(n: u64) -> String { fmt_bytes(n) }

    // 1. Trash entries older than --days
    let trash = home.join("trash");
    let mut trashed_ids: BTreeSet<String> = BTreeSet::new();
    if trash.is_dir() {
        for entry in sorted_entries(&trash) {
            let trashed_at = mtime_secs(&entry.join(session::TRASHED_AT)).or_else(|| mtime_secs(&entry));
            let Some(trashed_at) = trashed_at else { continue };
            let name = entry.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if trashed_at < cutoff {
                remove(&entry, &format!("trash/{name}"), dry, &mut freed, &mut actions);
            } else {
                // A session in the trash can still be moved back, so its trace stays with it. A name
                // clash in the trash adds "-<unix time>" to the session's name.
                trashed_ids.insert(name.clone());
                if let Some((head, tail)) = name.rsplit_once('-') {
                    if !head.is_empty() && tail.len() == 10 && tail.chars().all(|c| c.is_ascii_digit()) {
                        trashed_ids.insert(head.to_string());
                    }
                }
            }
        }
    }
    // 2. Orphaned traces (session deleted)
    let sess_dir = session::sessions_dir();
    let mut known_ids: BTreeSet<String> = if sess_dir.is_dir() {
        sorted_entries(&sess_dir)
            .iter()
            .filter(|p| p.is_dir())
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect()
    } else {
        BTreeSet::new()
    };
    known_ids.extend(trashed_ids);
    let trace_root = home.join("trace");
    if trace_root.is_dir() {
        for entry in sorted_entries(&trace_root) {
            let name = entry.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if entry.is_dir() && !known_ids.contains(&name) {
                remove(&entry, &format!("trace/{name} (orphaned)"), dry, &mut freed, &mut actions);
            }
        }
    }
    // 3. Large tool outputs in sessions older than --days
    if sess_dir.is_dir() {
        for entry in sorted_entries(&sess_dir) {
            let out_dir = entry.join("log").join("outputs");
            if !out_dir.is_dir() {
                continue;
            }
            let mtime = mtime_secs(&entry.join(".state").join("meta.json")).or_else(|| mtime_secs(&entry));
            let name = entry.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if let Some(mtime) = mtime {
                if mtime < cutoff && sorted_entries(&out_dir).first().is_some() {
                    remove(&out_dir, &format!("sessions/{name}/log/outputs"), dry, &mut freed, &mut actions);
                }
            }
        }
    }
    // 4. Stale snapshot repos (workdir gone) + git gc --auto on active ones
    let snaps = home.join("snapshots");
    if snaps.is_dir() {
        for repo in sorted_entries(&snaps) {
            if !repo.is_dir() {
                continue;
            }
            let name = repo.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let wf = repo.join("workdir");
            let mut removed = false;
            if wf.is_file() {
                let target_text = std::fs::read_to_string(&wf).unwrap_or_default();
                let target = PathBuf::from(target_text.trim());
                // An unmounted drive looks like a deleted project, so the repo also has to be old.
                if !target.exists() && mtime_secs(&repo).map(|t| t < cutoff).unwrap_or(false) {
                    remove(&repo, &format!("snapshots/{name} (missing workdir)"), dry, &mut freed, &mut actions);
                    removed = true;
                }
            }
            if removed {
                continue;
            }
            if !dry && which("git").is_some() && repo.join("HEAD").exists() {
                run_git_gc_quiet(&repo);
            }
        }
    }
    // 5. Rotated web.log.*
    if home.is_dir() {
        for old_log in sorted_entries(&home) {
            let name = old_log.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if name.starts_with("web.log.") {
                remove(&old_log, &name, dry, &mut freed, &mut actions);
            }
        }
    }

    if !actions.is_empty() {
        for action in &actions {
            println!("{action}");
        }
        println!("{} {}.", if dry { "Would free" } else { "Freed" }, fmt_bytes(freed));
    } else {
        println!("Nothing to clean (threshold: {} days).", fmt_g(days));
    }
    0
}

/// `freehand update`. Upstream upgrades the Python install with whichever tool installed it
/// (uv/pipx/pip); this build is a self-contained binary, so there is no Python prefix to upgrade.
/// `FREEHAND_UPDATE_CMD` (a command line) is run when set, for CalVer-style self-updaters.
pub fn cmd_update() -> i32 {
    if let Ok(cmdline) = std::env::var("FREEHAND_UPDATE_CMD") {
        if !cmdline.trim().is_empty() {
            let parts: Vec<String> = cmdline.split_whitespace().map(String::from).collect();
            if parts.is_empty() {
                return 0;
            }
            match std::process::Command::new(&parts[0]).args(&parts[1..]).status() {
                Ok(status) => return status.code().unwrap_or(1),
                Err(e) => {
                    eprintln!("Could not run the update command ({cmdline}): {e}");
                    return 1;
                }
            }
        }
    }
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("freehand"));
    println!(
        "Freehand {VERSION} is a self-contained binary at {}; update it by replacing it with the new release \
         (in a source checkout: `git pull && cargo build --release`).",
        exe.display()
    );
    0
}

// ---- check ------------------------------------------------------------------------------------------ //

const CHECK_MODEL: &str = "gpt-6.1-sol";
const CHECK_TASK: &str = "This is a connectivity check of the Freehand harness. Call the bash tool with command \
    'echo freehand-check && cat check_token.txt' right now, then reply with its output.";

/// Two direct calls: one that needs some reasoning, then one that sends its encrypted reasoning back.
/// Upstream `reasoning_round_trip` (buffered JSON instead of a streamed read; same request shape).
fn reasoning_round_trip(token: &str, model: &str, api_base: &str) -> (bool, String) {
    let client = match reqwest::blocking::Client::builder().timeout(Duration::from_secs(300)).build() {
        Ok(c) => c,
        Err(e) => return (false, format!("failed: {e}")),
    };
    let call = |items: Vec<Value>| -> Result<Value, String> {
        let body = json!({
            "model": model, "instructions": "You are a careful assistant.", "store": false,
            "stream": false, "reasoning": {"effort": "high"},
            "include": ["reasoning.encrypted_content"], "input": items,
        });
        let resp = client
            .post(format!("{}/responses", api_base.trim_end_matches('/')))
            .header("Content-Type", "application/json")
            .bearer_auth(token)
            .json(&body)
            .send()
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        resp.json::<Value>().map_err(|e| e.to_string())
    };
    let user = |text: &str| json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]});
    let items = vec![user(
        "A train leaves at 09:47 and arrives at 14:12; a second leg takes 2h55m after a 38-minute wait. \
         At what time does the trip end? Answer with the time only.",
    )];
    let first = match call(items.clone()) {
        Ok(v) => v,
        Err(e) => return (false, format!("failed: {e}")),
    };
    let output = first.get("output").and_then(Value::as_array).cloned().unwrap_or_default();
    let kept: Vec<Value> = output
        .iter()
        .filter(|it| {
            it.get("type").and_then(Value::as_str) == Some("reasoning")
                && it.get("encrypted_content").and_then(Value::as_str).map(|s| !s.is_empty()).unwrap_or(false)
        })
        .map(|it| {
            let mut kept = json!({});
            for k in ["type", "id", "summary", "encrypted_content"] {
                if let Some(v) = it.get(k) {
                    kept[k] = v.clone();
                }
            }
            kept
        })
        .collect();
    if kept.is_empty() {
        return (false, "no encrypted reasoning item was returned".to_string());
    }
    let answer: Vec<Value> = output
        .iter()
        .filter(|it| it.get("type").and_then(Value::as_str) == Some("message"))
        .map(|it| json!({"type": "message", "role": "assistant", "content": it.get("content").cloned().unwrap_or(Value::Null)}))
        .collect();
    let mut second_items = items;
    second_items.extend(kept.iter().cloned());
    second_items.extend(answer);
    second_items.push(user("Add 1 hour 5 minutes to that. Time only."));
    match call(second_items) {
        Ok(second) => {
            let passed = second.get("status").and_then(Value::as_str) == Some("completed");
            (passed, format!("{} item(s) returned and accepted on the next request", kept.len()))
        }
        Err(e) => (false, format!("failed: {e}")),
    }
}

fn tool_outputs_contain(items: &[Value], provider_name: &str) -> bool {
    // Whether any bash output in the transcript carries the check token (upstream `_tool_outputs`).
    for item in items {
        let texts: Vec<String> = match provider_name {
            provider::ANTHROPIC => item
                .get("content")
                .and_then(Value::as_array)
                .map(|blocks| {
                    blocks
                        .iter()
                        .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                        .filter_map(|b| b.get("content").and_then(Value::as_str).map(String::from))
                        .collect()
                })
                .unwrap_or_default(),
            _ => {
                let mut out = Vec::new();
                if item.get("type").and_then(Value::as_str) == Some("function_call_output") || item.get("role").and_then(Value::as_str) == Some("tool") {
                    if let Some(s) = item.get("output").and_then(Value::as_str) {
                        out.push(s.to_string());
                    }
                    if let Some(s) = item.get("content").and_then(Value::as_str) {
                        out.push(s.to_string());
                    }
                    if let Some(blocks) = item.get("content").and_then(Value::as_array) {
                        for b in blocks {
                            if let Some(s) = b.get("text").and_then(Value::as_str) {
                                out.push(s.to_string());
                            }
                        }
                    }
                }
                out
            }
        };
        if texts.iter().any(|t| t.contains("freehand-check")) {
            return true;
        }
    }
    false
}

/// `freehand check [service] [--provider P] [--api-base URL] [--api-key-env NAME] [--model M]
/// [--effort E]`: model list, then a tiny agent run that streams, calls bash, carries reasoning and
/// harness status messages across requests, and finishes. Upstream `cmd_check`.
pub fn cmd_check(
    service: Option<&str>,
    provider_arg: Option<&str>,
    api_base: Option<&str>,
    api_key_env: Option<&str>,
    model_arg: Option<&str>,
    effort: &str,
) -> i32 {
    let mut ok = true;
    let mut report = |passed: bool, text: String, ok: &mut bool| {
        *ok = *ok && passed;
        println!("  {} {text}", if passed { "✓" } else { "✗" });
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let service = service.unwrap_or("");
    // The preset for a service, with its {places} filled from the environment (upstream folds
    // `service_settings` in; a leftover {place} means only the person can name it).
    let mut preset: Map<String, Value> = session::services().get(service).cloned().unwrap_or_else(|| json!({})).as_object().cloned().unwrap_or_default();
    for (k, v) in session::service_settings(service).as_object().cloned().unwrap_or_default() {
        preset.insert(k, v);
    }
    if let Some(base) = preset.get("api_base").and_then(Value::as_str).map(String::from) {
        if base.contains('{') && api_base.is_none() {
            eprintln!("This service's address has a {} left to fill in. Pass --api-base with the service's address.", base.split('{').nth(1).unwrap_or("").split('}').next().unwrap_or(""));
            return 2;
        }
    }
    let pick = |arg: Option<&str>, key: &str| -> Option<String> {
        arg.map(String::from)
            .or_else(|| preset.get(key).and_then(Value::as_str).map(String::from))
            .filter(|s| !s.is_empty())
    };
    let mut overrides = Map::new();
    if let Some(v) = pick(provider_arg, "provider") { overrides.insert("provider".to_string(), json!(v)); }
    if let Some(v) = pick(api_base, "api_base") { overrides.insert("api_base".to_string(), json!(v)); }
    if let Some(v) = pick(api_key_env, "api_key_env") { overrides.insert("api_key_env".to_string(), json!(v)); }
    let model_from_preset = preset.get("model").and_then(Value::as_str).map(String::from);
    if let Some(v) = model_arg.map(String::from).or_else(|| model_from_preset.clone()).filter(|s| !s.is_empty()) {
        overrides.insert("model".to_string(), json!(v));
    }
    let cfg = session::new_config(&cwd, false, Some(&Value::Object(overrides.clone())));
    let prov_name = cfg.get("provider").and_then(Value::as_str).unwrap_or(provider::RESPONSES).to_string();
    let official_base = provider::get(provider::RESPONSES).api_base;
    let acct = auth::active_account();
    let use_chatgpt = prov_name == provider::RESPONSES
        && cfg.get("api_base").and_then(Value::as_str).unwrap_or("").trim_end_matches('/') == official_base.trim_end_matches('/')
        && acct.as_ref().map(|a| !a.refresh_token.is_empty()).unwrap_or(false)
        && !overrides.contains_key("api_key_env");
    let run_cfg: Value;
    let model: String;
    if use_chatgpt {
        let acct = acct.unwrap();
        let who = if acct.email.is_empty() { acct.subject.clone() } else { acct.email.clone() };
        println!("Freehand {VERSION} check: Sign in with ChatGPT as {who}");
        println!("  {}", plan_line());
        println!("  This sends a few small requests on your ChatGPT plan.");
        let mut chat_cfg = crate::config::Config::default();
        chat_cfg.auth = "chatgpt".into();
        chat_cfg.api_key_env = None;
        let token = match auth::credentials(&chat_cfg) {
            Ok((Some(t), _)) => t,
            Ok(_) => String::new(),
            Err(e) => {
                report(false, format!("listing models failed: {e}"), &mut ok);
                return 1;
            }
        };
        let mut list_cfg = cfg.clone();
        list_cfg["auth"] = json!("chatgpt");
        let slugs = match ui::fetch_models(&list_cfg) {
            Ok(s) => s,
            Err(e) => {
                report(false, format!("listing models failed: {e}"), &mut ok);
                return 1;
            }
        };
        report(!slugs.is_empty(), format!("{} models available: {}", slugs.len(), slugs.iter().take(12).cloned().collect::<Vec<_>>().join(", ")), &mut ok);
        model = model_arg
            .map(String::from)
            .or_else(|| if slugs.iter().any(|s| s == CHECK_MODEL) { Some(CHECK_MODEL.to_string()) } else { slugs.first().cloned() })
            .unwrap_or_default();
        if model.is_empty() {
            return 1;
        }
        let mut rc = cfg.clone();
        rc["model"] = json!(model);
        rc["reasoning_effort"] = json!(effort);
        rc["auth"] = json!("chatgpt");
        rc["max_turns"] = json!(6);
        run_cfg = rc;
        // The encrypted-reasoning round trip is reported after the run, mirroring upstream ordering.
        println!("  model for the run: {model} (reasoning effort {effort})");
        let rc_code = run_check_agent(&run_cfg, &model, &prov_name, &mut ok, &mut report, Some(&token));
        let _ = rc_code;
        match reasoning_round_trip(&token, &model, official_base) {
            (passed, detail) => report(passed, format!("encrypted reasoning round trip: {detail}"), &mut ok),
        }
        return finish_check(ok, rc_code);
    }
    // API-key / other provider path.
    if let Some(problem) = session::credentials_problem(&cfg) {
        eprintln!("{problem}");
        return 1;
    }
    let base = cfg.get("api_base").and_then(Value::as_str).unwrap_or("").to_string();
    println!("Freehand {VERSION} check: {prov_name} at {base}");
    let slugs: Vec<String> = if prov_name == provider::COPILOT {
        Vec::new()
    } else {
        match ui::fetch_models(&cfg) {
            Ok(list) => {
                report(!list.is_empty(), format!("{} models listed (sample: {})", list.len(), list.iter().take(6).cloned().collect::<Vec<_>>().join(", ")), &mut ok);
                list
            }
            Err(e) => {
                println!("  · model list skipped ({e})");
                Vec::new()
            }
        }
    };
    model = model_arg
        .map(String::from)
        .or_else(|| cfg.get("model").and_then(Value::as_str).map(String::from).filter(|s| !s.is_empty()))
        .or_else(|| slugs.first().cloned())
        .unwrap_or_default();
    if model.is_empty() {
        eprintln!("Pass --model MODEL (none configured and model list returned none).");
        return 1;
    }
    let mut rc = cfg.clone();
    rc["model"] = json!(model);
    rc["reasoning_effort"] = json!(effort);
    rc["max_turns"] = json!(6);
    run_cfg = rc;
    println!("  model for the run: {model} (reasoning effort {effort})");
    let env_name = cfg.get("api_key_env").and_then(Value::as_str).map(String::from);
    let key = session::saved_api_key(env_name.as_deref());
    let rc_code = run_check_agent(&run_cfg, &model, &prov_name, &mut ok, &mut report, None);
    let _ = key;
    finish_check(ok, rc_code)
}

fn finish_check(ok: bool, rc: i32) -> i32 {
    println!("{}", if ok && rc == 0 { "All checks passed." } else { "Some checks failed." });
    if ok && rc == 0 { 0 } else { 1 }
}

/// The tiny agent run behind `check`: a throwaway session in a temp dir whose task is to cat a token
/// file with bash. Returns the agent's exit code; reports onto `ok` along the way.
fn run_check_agent<F>(
    run_cfg: &Value,
    _model: &str,
    prov_name: &str,
    ok: &mut bool,
    report: &mut F,
    chatgpt_token: Option<&str>,
) -> i32
where
    F: FnMut(bool, String, &mut bool),
{
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    let td = match tempfile::Builder::new().prefix("freehand-check-").tempdir() {
        Ok(t) => t,
        Err(e) => {
            report(false, format!("could not create a temp dir: {e}"), ok);
            return 1;
        }
    };
    let sdir = td.path().join("session");
    let work = td.path().join("work");
    let _ = std::fs::create_dir_all(&sdir);
    let _ = std::fs::create_dir_all(&work);
    let _ = std::fs::write(work.join("check_token.txt"), "ok\n");
    let _ = std::fs::write(sdir.join("prompt.md"), crate::PROMPT);
    let task = format!("{}{CHECK_TASK}\n", session::context_block(&work, false, None));
    let _ = std::fs::write(sdir.join("task.md"), task);
    let mut cfg_value = run_cfg.clone();
    cfg_value["workdir"] = json!(work.display().to_string());
    let _ = util::write_json(&sdir.join("config.json"), &cfg_value);

    let counts: Arc<Mutex<HashMap<String, i64>>> = Arc::new(Mutex::new(HashMap::new()));
    let saw_check_output = Arc::new(AtomicBool::new(false));
    let counts_observer = counts.clone();
    let saw_observer = saw_check_output.clone();
    let mut agent = crate::agent::Agent::new(&sdir);
    agent.load_config();
    agent.log_to_stderr = false;
    agent.observer = Some(Arc::new(move |kind: &str, data: Value| {
        *counts_observer.lock().unwrap().entry(kind.to_string()).or_insert(0) += 1;
        if kind == "tool_end" {
            if let Some(result) = data.get("result").and_then(Value::as_str) {
                if result.contains("freehand-check") {
                    saw_observer.store(true, Ordering::SeqCst);
                }
            }
        }
    }));
    if let Some(token) = chatgpt_token {
        agent.api_key_override = Some(token.to_string());
    }
    let stream_counts: Arc<Mutex<HashMap<String, i64>>> = Arc::new(Mutex::new(HashMap::new()));
    let stream_counts_listener = stream_counts.clone();
    agent.stream_listener = Some(Arc::new(move |kind: &str, _data: &Value| {
        *stream_counts_listener.lock().unwrap().entry(kind.to_string()).or_insert(0) += 1;
    }));
    let rc = agent.run().unwrap_or(1);
    let meta = agent.meta.clone();
    let items = agent.items.clone();
    let done = meta.status == "done";
    report(
        done,
        format!(
            "agent run: status {} after {} model calls{}",
            meta.status,
            meta.model_calls,
            if done { String::new() } else { format!(" — {}", meta.finish_summary.as_deref().unwrap_or("").chars().take(600).collect::<String>()) }
        ),
        ok,
    );
    let stream_counts = stream_counts.lock().unwrap();
    let completed = stream_counts.get("response.completed").copied().unwrap_or(0);
    let item_done = stream_counts.get("response.output_item.done").copied().unwrap_or(0);
    let total_events: i64 = stream_counts.values().sum();
    report(
        completed >= 1 && item_done >= 1,
        format!("streaming: {completed} completed responses, {total_events} events"),
        ok,
    );
    drop(stream_counts);
    drop(counts);
    let bash_ok = saw_check_output.load(Ordering::SeqCst) || tool_outputs_contain(&items, prov_name);
    report(bash_ok, "function tool call (bash) accepted and executed".to_string(), ok);
    if chatgpt_token.is_some() {
        let developer = items.iter().filter(|i| i.get("role").and_then(Value::as_str) == Some("developer")).count();
        report(
            developer > 0 && done && meta.model_calls >= 2,
            format!("developer-role status messages accepted ({developer} in the transcript)"),
            ok,
        );
    } else {
        report(
            done && meta.model_calls >= 2,
            format!("multi-turn tool + status round trip accepted ({} model calls)", meta.model_calls),
            ok,
        );
    }
    println!(
        "  tokens: input {} (cached {}), output {}",
        fmt_commas(meta.input_tokens as i64),
        fmt_commas(meta.cached_tokens as i64),
        fmt_commas(meta.output_tokens as i64)
    );
    rc
}

// ---- mcp add / remove --------------------------------------------------------------------------------

fn parse_pairs(items: &[String]) -> Result<Map<String, Value>, String> {
    let mut map = Map::new();
    for item in items {
        match item.split_once('=') {
            Some((k, v)) => {
                map.insert(k.to_string(), json!(v));
            }
            None => return Err(item.clone()),
        }
    }
    Ok(map)
}

fn valid_server_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// `freehand mcp add NAME (--url URL | -- COMMAND...) [--env K=V]... [--header K=V]... [--persistent]`.
/// Upstream `cmd_mcp`'s add.
pub fn mcp_add(
    name: &str,
    url: Option<&str>,
    headers: &[String],
    envs: &[String],
    persistent: bool,
    argv: &[String],
) -> i32 {
    let header_map = match parse_pairs(headers) {
        Ok(m) => m,
        Err(bad) => {
            eprintln!("{bad:?} is not NAME=VALUE.");
            return 2;
        }
    };
    let env_map = match parse_pairs(envs) {
        Ok(m) => m,
        Err(bad) => {
            eprintln!("{bad:?} is not NAME=VALUE.");
            return 2;
        }
    };
    if !valid_server_name(name) {
        eprintln!("A server's name is letters, digits, `_`, `.` and `-`.");
        return 2;
    }
    if url.is_some() == !argv.is_empty() {
        eprintln!("Give either --url URL or, after `--`, the command that starts the server.");
        return 2;
    }
    let spec = match url {
        Some(url) => {
            let mut spec = json!({"url": url});
            if !header_map.is_empty() {
                spec["headers"] = Value::Object(header_map);
            }
            spec
        }
        None => {
            let mut spec = json!({"command": argv[0], "args": argv[1..]});
            if !env_map.is_empty() {
                spec["env"] = Value::Object(env_map);
            }
            if persistent {
                spec["persistent"] = json!(true);
            }
            spec
        }
    };
    let settings = session::read_settings().unwrap_or_else(|_| json!({}));
    let mut raw: Map<String, Value> = settings.get("mcp_servers").and_then(Value::as_object).cloned().unwrap_or_default();
    raw.insert(name.to_string(), spec.clone());
    if let Err(e) = session::save_setting("mcp_servers", Value::Object(raw)) {
        eprintln!("Could not save the MCP servers: {e}");
        return 1;
    }
    println!(
        "Added {name}: {}\nNew sessions are told about it; `freehand mcp tools {name}` checks that it answers.",
        crate::mcp::describe(&spec)
    );
    0
}

/// `freehand mcp remove NAME`. Upstream `cmd_mcp`'s remove.
pub fn mcp_remove(name: &str) -> i32 {
    let settings = session::read_settings().unwrap_or_else(|_| json!({}));
    let mut raw: Map<String, Value> = settings.get("mcp_servers").and_then(Value::as_object).cloned().unwrap_or_default();
    if !raw.contains_key(name) {
        eprintln!("No MCP server is called {name:?}.");
        return 1;
    }
    raw.remove(name);
    if let Err(e) = session::save_setting("mcp_servers", Value::Object(raw)) {
        eprintln!("Could not save the MCP servers: {e}");
        return 1;
    }
    println!("Removed {name}.");
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn trace_fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let blob = |v: Value| -> (String, String) {
            let text = crate::export::py_json_dumps_utf8(&v);
            let h = format!("{:x}", Sha256::digest(text.as_bytes()));
            let line = format!("{{\"h\":\"{h}\",\"v\":{text}}}\n");
            (h, line)
        };
        let frame = json!({"model": "m1", "input": "<items>", "stream": true});
        let item1 = json!({"role": "user", "content": "héllo"});
        let item2 = json!({"role": "assistant", "content": "hi"});
        let (fh, fl) = blob(frame);
        let (h1, l1) = blob(item1.clone());
        let (h2, l2) = blob(item2.clone());
        std::fs::write(dir.path().join("blobs.jsonl"), format!("{fl}{l1}{l2}")).unwrap();
        let body = json!({"model": "m1", "input": [item1, item2], "stream": true});
        let sha = format!("{:x}", Sha256::digest(crate::export::py_json_dumps(&body).as_bytes()));
        let req = format!(
            "{{\"n\":1,\"kind\":\"request\",\"ts\":1.0,\"turn\":1,\"frame\":\"{fh}\",\"key\":\"input\",\"keep\":0,\"add\":[\"{h1}\",\"{h2}\"],\"items\":2,\"sha\":\"{sha}\",\"bytes\":10}}\n"
        );
        let resp = "{\"n\":1,\"kind\":\"response\",\"ts\":2.0,\"ok\":true,\"usage\":{\"input_tokens\":12,\"output_tokens\":3}}\n";
        let edit = "{\"kind\":\"edit\",\"ts\":1.5,\"turn\":1,\"when\":\"mid-turn\",\"removed\":[],\"added\":[\"x\"],\"after\":[]}\n";
        std::fs::write(dir.path().join("requests.jsonl"), format!("{req}{edit}{resp}")).unwrap();
        dir
    }

    #[test]
    fn trace_reader_rebuilds_body_and_checks_hash() {
        let dir = trace_fixture();
        let reader = TraceReader::load(dir.path());
        assert_eq!(reader.requests.len(), 1);
        assert_eq!(reader.edits.len(), 1);
        let body = reader.body(1).unwrap();
        assert_eq!(body["input"].as_array().unwrap().len(), 2);
        assert_eq!(body["model"], "m1");
        assert!(reader.check(1), "python json.dumps hash must verify");
        let dumped = dumps_indent1(&body);
        assert!(dumped.contains("\"héllo\""), "indent dump keeps unicode: {dumped}");
        assert!(dumped.starts_with("{\n \"model\": \"m1\""));
    }

    #[test]
    fn fmt_bytes_matches_upstream() {
        assert_eq!(fmt_bytes(0), "0 B");
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(1024), "1.0 KB");
        assert_eq!(fmt_bytes(1536), "1.5 KB");
        assert_eq!(fmt_bytes(1024 * 1024), "1.0 MB");
        assert_eq!(fmt_bytes(2 * 1024 * 1024 * 1024), "2.0 GB");
    }

    #[test]
    fn server_name_rules() {
        assert!(valid_server_name("my-server_1.x"));
        assert!(!valid_server_name("-lead"));
        assert!(!valid_server_name("has space"));
        assert!(!valid_server_name(""));
    }

    #[test]
    fn fmt_g_values() {
        assert_eq!(fmt_g(7.0), "7");
        assert_eq!(fmt_g(30.0), "30");
        assert_eq!(fmt_g(1.5), "1.5");
    }
}

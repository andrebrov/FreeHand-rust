use crate::config::{self, Config};
use crate::provider::{self, ProviderKind};
use crate::util;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::PathBuf;

pub const USAGE_URL: &str = "https://chatgpt.com/settings/usage";

/// The error code inside a service's error body (upstream `auth.error_code`): the `error` object's
/// `code` or `type`, a string `error` itself, or a top-level `code`. Non-string codes read as absent.
pub fn error_code(body: &str) -> Option<String> {
    let data: Value = serde_json::from_str(body).ok()?;
    let obj = data.as_object()?;
    match obj.get("error") {
        Some(Value::Object(err)) => {
            for key in ["code", "type"] {
                if let Some(s) = err.get(key).and_then(Value::as_str) {
                    if !s.is_empty() {
                        return Some(s.to_string());
                    }
                }
            }
            None
        }
        Some(Value::String(s)) => Some(s.clone()),
        _ => obj.get("code").and_then(Value::as_str).map(str::to_string),
    }
}

pub const GOOGLE_INSTALL: &str = "Vertex AI needs Google's sign-in library: pip install 'freehand-ai[vertex]'";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AuthStore {
    pub active: Option<String>,
    pub accounts: BTreeMap<String, Account>,
    pub api_keys: BTreeMap<String, String>,
}

impl AuthStore {
    pub fn has_login(&self) -> bool {
        self.active.is_some() && !self.accounts.is_empty()
    }

    pub fn api_keys(&self) -> &BTreeMap<String, String> {
        &self.api_keys
    }

    pub fn set_api_key(&mut self, env: &str, key: Option<&str>) -> Result<()> {
        match key {
            Some(k) if !k.is_empty() => {
                self.api_keys.insert(env.to_string(), k.to_string());
            }
            _ => {
                self.api_keys.remove(env);
            }
        }
        write_store(self)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Account {
    pub subject: String,
    pub email: String,
    pub client_id: String,
    pub access_token: String,
    pub refresh_token: String,
    pub id_token: Option<String>,
    pub expires_at: f64,
    pub plan_usage: bool,
    pub scopes: Vec<String>,
}

pub fn auth_path() -> PathBuf {
    config::home().join("auth.json")
}

pub fn read_store() -> AuthStore {
    fs::read(auth_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn write_store(store: &AuthStore) -> Result<()> {
    let text = serde_json::to_string_pretty(store)?;
    util::write_private(&auth_path(), &text)
}

pub fn active_account() -> Option<Account> {
    let store = read_store();
    let id = store.active?;
    store.accounts.get(&id).cloned()
}

pub fn credentials(cfg: &Config) -> Result<(Option<String>, String)> {
    if let Some(key) = provider::api_key(cfg) {
        return Ok((Some(key), "api_key".into()));
    }
    if cfg.auth == "api_key" {
        return Err(anyhow::anyhow!(
            "set {} to use this model",
            cfg.api_key_env.clone().unwrap_or_else(|| "the configured API key variable".into())
        ));
    }
    if let Some(account) = active_account() {
        if account.expires_at > util::now() + 60.0 {
            return Ok((Some(account.access_token), "chatgpt".into()));
        }
        if !account.refresh_token.is_empty() {
            if let Ok(refreshed) = refresh(&account) {
                return Ok((Some(refreshed.access_token), "chatgpt".into()));
            }
        }
    }
    if cfg.auth == "chatgpt" || (cfg.auth == "auto" && config::home().join("auth.json").exists()) {
        return Err(anyhow::anyhow!("your ChatGPT sign-in expired; run `freehand login` to sign in again"));
    }
    Ok((None, "none".into()))
}

fn refresh(account: &Account) -> Result<Account> {
    let client = reqwest::blocking::Client::builder().timeout(std::time::Duration::from_secs(30)).build()?;
    let issuer = std::env::var("FREEHAND_AUTH_ISSUER").unwrap_or_else(|_| "https://auth.openai.com".into());
    let response = client
        .post(format!("{issuer}/oauth/token"))
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", account.refresh_token.as_str()),
            ("client_id", account.client_id.as_str()),
        ])
        .send()?;
    if !response.status().is_success() {
        anyhow::bail!("token refresh failed: HTTP {}", response.status());
    }
    let data: Value = response.json()?;
    let mut updated = account.clone();
    updated.access_token = data.get("access_token").and_then(Value::as_str).unwrap_or("").to_string();
    if let Some(refresh) = data.get("refresh_token").and_then(Value::as_str) {
        updated.refresh_token = refresh.to_string();
    }
    if let Some(id_token) = data.get("id_token").and_then(Value::as_str) {
        updated.id_token = Some(id_token.to_string());
    }
    updated.expires_at = util::now() + data.get("expires_in").and_then(Value::as_f64).unwrap_or(3600.0);
    if let Some(scope) = data.get("scope").and_then(Value::as_str) {
        updated.scopes = scope.split_whitespace().map(String::from).collect();
    }
    let mut store = read_store();
    if let Some(active) = store.active.clone() {
        store.accounts.insert(active, updated.clone());
        write_store(&store)?;
    }
    Ok(updated)
}

pub fn login(api_key: Option<String>, auth: Option<String>, api_base: Option<String>, model: Option<String>) -> Result<Value> {
    let chosen = auth.unwrap_or_else(|| if api_key.is_some() { "api_key".into() } else { "chatgpt".into() });
    if chosen == "api_key" {
        let key = api_key.ok_or_else(|| anyhow::anyhow!("--api-key is required for API-key sign-in"))?;
        let env = std::env::var("FREEHAND_API_KEY_ENV").unwrap_or_else(|_| "OPENAI_API_KEY".into());
        let mut cfg = serde_json::json!({
            "auth": "api_key",
            "api_key_env": env,
            "provider": provider_for_model(model.as_deref().unwrap_or("gpt-6-astra")),
        });
        if let Some(base) = &api_base { cfg["api_base"] = json!(base); }
        if let Some(model) = &model { cfg["model"] = json!(model); }
        let mut settings = crate::session::read_settings().unwrap_or_else(|_| json!({}));
        if let Some(obj) = settings.as_object_mut() {
            for (k, v) in cfg.as_object().unwrap() { obj.insert(k.clone(), v.clone()); }
        }
        crate::session::write_settings(&settings)?;
        let _ = key;
        return Ok(json!({"auth": "api_key", "api_key_env": env}));
    }
    let verifier = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let challenge = {
        use base64::Engine;
        use sha2::{Digest, Sha256};
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
    };
    let state = uuid::Uuid::new_v4().simple().to_string();
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let client_id = std::env::var("FREEHAND_CLIENT_ID").unwrap_or_else(|_| "app_EMoamEEZ73f0CkXaXp7hrann".into());
    let issuer = std::env::var("FREEHAND_AUTH_ISSUER").unwrap_or_else(|_| "https://auth.openai.com".into());
    let redirect = "http://localhost:1455/auth/callback";
    let url = format!(
        "{issuer}/oauth/authorize?response_type=code&client_id={}&redirect_uri={}&scope={}&code_challenge={}&code_challenge_method=S256&state={state}&nonce={nonce}&originator=freehand",
        urlencoding(&client_id), urlencoding(redirect),
        urlencoding("openid profile email offline_access api.connectors.read api.connectors.invoke"),
        urlencoding(&challenge),
    );
    println!("Open this URL to sign in:\n{url}");
    let code = start_callback_server()?;
    let client = reqwest::blocking::Client::new();
    let data: Value = client
        .post(format!("{issuer}/oauth/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("redirect_uri", redirect),
            ("client_id", client_id.as_str()),
            ("code_verifier", verifier.as_str()),
        ])
        .send()?
        .json()?;
    let access = data.get("access_token").and_then(Value::as_str).unwrap_or("").to_string();
    if access.is_empty() {
        anyhow::bail!("sign-in failed: {}", data);
    }
    let refresh = data.get("refresh_token").and_then(Value::as_str).unwrap_or("").to_string();
    let id_token = data.get("id_token").and_then(Value::as_str).map(String::from);
    let claims = id_token.as_deref().and_then(decode_jwt_claims);
    let subject = claims.as_ref().and_then(|c| c.get("sub")).and_then(Value::as_str).unwrap_or("user").to_string();
    let email = claims.as_ref().and_then(|c| c.get("email")).and_then(Value::as_str).unwrap_or("").to_string();
    let expires_at = util::now() + data.get("expires_in").and_then(Value::as_f64).unwrap_or(3600.0);
    let mut store = read_store();
    store.accounts.insert(subject.clone(), Account {
        subject: subject.clone(),
        email: email.clone(),
        client_id,
        access_token: access,
        refresh_token: refresh,
        id_token,
        expires_at,
        plan_usage: true,
        scopes: data.get("scope").and_then(Value::as_str).unwrap_or("").split_whitespace().map(String::from).collect(),
    });
    store.active = Some(subject.clone());
    write_store(&store)?;
    let mut settings = crate::session::read_settings().unwrap_or_else(|_| json!({}));
    settings["auth"] = json!("chatgpt");
    crate::session::write_settings(&settings)?;
    Ok(json!({"auth": "chatgpt", "email": email, "subject": subject}))
}

fn provider_for_model(model: &str) -> &'static str {
    if model.contains("claude") {
        provider::ANTHROPIC
    } else {
        provider::RESPONSES
    }
}

/// Start a tiny localhost callback listener for the OAuth redirect.
///
/// Listens on `127.0.0.1:1455`, waits for one request whose query string
/// contains `code=...`, serves a small "signed in" page, and returns the
/// code. Falls back to paste-back (reading a code/callback URL from stdin)
/// when the port cannot be bound, so `freehand login` never blocks offline.
fn start_callback_server() -> anyhow::Result<String> {
    let listener = match std::net::TcpListener::bind("127.0.0.1:1455") {
        Ok(l) => l,
        Err(_) => {
            eprintln!("Could not open localhost callback server (port 1455 in use?).");
            eprintln!("Paste the full callback URL or authorization code after signing in:");
            let mut input = String::new();
            std::io::stdin().read_line(&mut input)?;
            return parse_callback(input.trim())
                .or_else(|| if input.contains('?') { None } else { Some(input.trim().to_string()) })
                .ok_or_else(|| anyhow::anyhow!("could not find the authorization code in the callback"));
        }
    };
    listener.set_nonblocking(true)?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
    let mut buf = [0u8; 4096];
    let code = loop {
        if std::time::Instant::now() > deadline {
            break None;
        }
        match listener.accept() {
            Ok((mut stream, _addr)) => {
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let code = parse_callback(req.split_whitespace().nth(1).unwrap_or(""));
                let page = match &code {
                    Some(_) => {
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n\
                        <html><body><h2>Freehand sign-in complete</h2>\
                        <p>You may close this page and return to the terminal.</p>\
                        </body></html>"
                    }
                    None => {
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n\
                        <html><body><h2>Freehand sign-in failed</h2>\
                        <p>No authorization code received.</p></body></html>"
                    }
                };
                let _ = stream.write_all(page.as_bytes());
                let _ = stream.flush();
                break code;
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            Err(e) => return Err(e.into()),
        }
    };
    match code {
        Some(c) => Ok(c),
        None => {
            eprintln!("Timed out waiting for the callback on localhost:1455.");
            eprintln!("Paste the full callback URL or authorization code instead:");
            let mut input = String::new();
            std::io::stdin().read_line(&mut input)?;
            parse_callback(input.trim()).or_else(|| if input.contains('?') { None } else { Some(input.trim().to_string()) })
                .ok_or_else(|| anyhow::anyhow!("could not find the authorization code in the callback"))
        }
    }
}

fn decode_jwt_claims(token: &str) -> Option<Value> {
    use base64::Engine;
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn parse_callback(input: &str) -> Option<String> {
    if input.is_empty() {
        return None;
    }
    let query = input.split('?').nth(1).unwrap_or(input);
    for pair in query.split('&') {
        if let Some(value) = pair.strip_prefix("code=") {
            return Some(urlencoding_decode(value));
        }
    }
    if !input.contains('=') && !input.contains(' ') {
        return Some(input.to_string());
    }
    None
}

fn urlencoding(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn urlencoding_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = u8::from_str_radix(&value[i + 1..i + 3], 16) {
                out.push(hex);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn google_problem() -> Option<String> {
    if std::env::var("GOOGLE_APPLICATION_CREDENTIALS").is_ok() {
        return None;
    }
    if std::env::var("GCLOUD_PROJECT").is_ok() {
        return None;
    }
    Some("Google Cloud sign-in not configured".into())
}

pub fn login_hint(cfg: &Config) -> String {
    match ProviderKind::from_config(cfg) {
        ProviderKind::Anthropic => "run `freehand login` to set ANTHROPIC_API_KEY".into(),
        _ => "run `freehand login` to sign in".into(),
    }
}

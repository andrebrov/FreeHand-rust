use crate::compaction;
use anyhow::{bail, Result};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use url::Url;

pub struct WorkbenchError {
    pub message: String,
    pub status: u16,
    pub code: String,
}

impl WorkbenchError {
    pub fn new(message: impl Into<String>, status: u16, code: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status,
            code: code.into(),
        }
    }
}

impl std::fmt::Display for WorkbenchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::fmt::Debug for WorkbenchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkbenchError")
            .field("message", &self.message)
            .field("status", &self.status)
            .field("code", &self.code)
            .finish()
    }
}

impl std::error::Error for WorkbenchError {}

pub fn require(condition: bool, message: impl Into<String>, status: u16) -> Result<()> {
    if !condition {
        bail!(WorkbenchError::new(message, status, "workbench"));
    }
    Ok(())
}

/// Run a command for the workbench: `GIT_*` is stripped from the environment (a caller's variables must not
/// steer `git`), output is capped, and a failure surfaces the tail of stderr as a 409.
pub fn run(cwd: &Path, args: &[String], timeout_s: u64) -> Result<String> {
    // Files, not pipes: a child writing a lot to a pipe nobody drains yet would deadlock (see limits.rs).
    let mut stdout_file = tempfile::NamedTempFile::new()
        .map_err(|e| anyhow::Error::from(e))?;
    let mut stderr_file = tempfile::NamedTempFile::new()
        .map_err(|e| anyhow::Error::from(e))?;
    let stdout_handle = stdout_file
        .as_file()
        .try_clone()
        .map_err(anyhow::Error::from)?;
    let stderr_handle = stderr_file
        .as_file()
        .try_clone()
        .map_err(anyhow::Error::from)?;
    let mut command = Command::new(&args[0]);
    command
        .args(&args[1..])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_handle))
        .stderr(Stdio::from(stderr_handle))
        .env_clear()
        .envs(
            std::env::vars_os()
                .filter(|(k, _)| !k.to_string_lossy().starts_with("GIT_")),
        )
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(_) => {
            bail!(WorkbenchError::new(
                format!("Could not start {}. Is it installed?", args[0]),
                409,
                "workbench",
            ));
        }
    };
    let start = Instant::now();
    let timeout = Duration::from_secs(timeout_s);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    bail!(WorkbenchError::new(
                        "The operation timed out. Check the terminal before trying it again.",
                        409,
                        "workbench",
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(anyhow::Error::from(e)),
        }
    };
    let read_from_start = |file: &mut tempfile::NamedTempFile| -> String {
        let _ = file.flush();
        let _ = file.seek(SeekFrom::Start(0));
        let mut text = String::new();
        let _ = file.read_to_string(&mut text);
        text
    };
    let stdout = read_from_start(&mut stdout_file);
    let stderr = read_from_start(&mut stderr_file);
    if !status.success() {
        let source = if !stderr.is_empty() {
            stderr.as_str()
        } else if !stdout.is_empty() {
            stdout.as_str()
        } else {
            "The operation failed."
        };
        let tail: String = source.chars().skip(source.chars().count().saturating_sub(4000)).collect();
        bail!(WorkbenchError::new(tail, 409, "workbench"));
    }
    Ok(stdout.chars().take(1_000_000).collect())
}

/// `git` as Freehand runs it itself: no fsmonitor command from a repository's own config, no credential prompt.
pub const GIT: &[&str] = &["git", "-c", "core.fsmonitor=false", "-c", "credential.interactive=false"];

pub fn git(cwd: &Path, args: &[&str], timeout_s: u64) -> Result<String> {
    let mut full: Vec<String> = GIT.iter().map(|s| s.to_string()).collect();
    full.extend(args.iter().map(|s| s.to_string()));
    run(cwd, &full, timeout_s)
}

pub fn git_root(cwd: &Path) -> Result<PathBuf> {
    let text = git(cwd, &["rev-parse", "--show-toplevel"], 20)?;
    let path = PathBuf::from(text.trim());
    Ok(path.canonicalize().unwrap_or(path))
}

/// Allow a resolved reply file only in another live, registered worktree of cwd's repository.
pub fn in_related_worktree(cwd: &Path, path: &Path) -> bool {
    fn identity(folder: &Path) -> Option<(PathBuf, PathBuf)> {
        let out = git(folder, &["rev-parse", "--show-toplevel", "--git-common-dir"], 2).ok()?;
        let lines: Vec<&str> = out.lines().collect();
        if lines.len() != 2 || lines.iter().any(|l| l.is_empty()) {
            return None;
        }
        let resolve = |rel: &str| {
            let joined = folder.join(rel);
            joined.canonicalize().unwrap_or(joined)
        };
        Some((resolve(lines[0]), resolve(lines[1])))
    }

    let listing = match git(cwd, &["worktree", "list", "--porcelain", "-z"], 2) {
        Ok(l) => l,
        Err(_) => return false,
    };
    // NUL framing preserves spaces, quotes and Unicode; truncated output must not grant access.
    if !listing.ends_with("\0\0") {
        return false;
    }
    for block in listing.split("\0\0") {
        let mut fields: BTreeMap<String, String> = BTreeMap::new();
        if !block.is_empty() {
            for field in block.split('\0') {
                match field.split_once(' ') {
                    Some((k, v)) => {
                        fields.insert(k.to_string(), v.to_string());
                    }
                    None => {
                        fields.insert(field.to_string(), String::new());
                    }
                }
            }
        }
        let raw = match fields.get("worktree") {
            Some(r) if !r.is_empty() => r.clone(),
            _ => continue,
        };
        if fields.contains_key("bare") || fields.contains_key("prunable") {
            continue;
        }
        let root = PathBuf::from(&raw).canonicalize().unwrap_or_else(|_| PathBuf::from(&raw));
        if !path.ancestors().skip(1).any(|a| a == root) {
            continue;
        }
        let source = match identity(cwd) {
            Some(s) => s,
            None => continue,
        };
        if root == source.0 {
            continue;
        }
        // A stale registration or a replaced/symlinked directory is not an authorization.
        return identity(&root) == Some((root.clone(), source.1.clone()));
    }
    false
}

pub fn endpoint(value: &Value) -> Result<String> {
    if !value.is_string() {
        bail!(WorkbenchError::new("An endpoint must be a URL.", 400, "workbench"));
    }
    let s = value.as_str().unwrap();
    let parsed = match Url::parse(s) {
        Ok(u) => u,
        Err(_) => bail!(WorkbenchError::new("Invalid endpoint URL.", 400, "workbench")),
    };
    require(
        matches!(parsed.scheme(), "http" | "https")
            && parsed.host_str().is_some()
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.query().is_none()
            && parsed.fragment().is_none(),
        "Use an http(s) endpoint without credentials, query parameters or fragments.",
        400,
    )?;
    require(
        parsed.scheme() == "https"
            || matches!(
                parsed.host_str().unwrap_or(""),
                "127.0.0.1" | "localhost" | "::1"
            ),
        "Remote endpoints must use HTTPS. HTTP is allowed only on loopback.",
        400,
    )?;
    Ok(s.trim_end_matches('/').to_string())
}

pub const ADVANCED: &[&str] = &[
    "provider", "model", "api_base", "api_key_env", "auth", "reasoning_effort", "gateway",
    "request_extra", "bash_timeout_s", "retry_budget_s", "shell_environment_policy", "request_max_retries",
    "stream_max_retries", "unbounded_connection_retries", "stream_idle_timeout_ms", "compaction",
    "context_window", "max_output_tokens", "model_options", "service_tier",
];

pub fn validate_advanced(values: &BTreeMap<String, Value>) -> Result<()> {
    for (key, value) in values {
        if value.is_null() {
            continue;
        }
        match key.as_str() {
            "compaction" => {
                compaction::validate(value).map_err(|e| WorkbenchError::new(e, 400, "workbench"))?;
            }
            "api_base" => {
                endpoint(value)?;
            }
            "gateway" => {
                if !value.is_object() {
                    bail!(WorkbenchError::new(
                        "Gateway uses api_base, api_key_env, accounts and optional anthropic_api_base.",
                        400,
                        "workbench",
                    ));
                }
                let obj = value.as_object().unwrap();
                let allowed: &[&str] = &["api_base", "api_key_env", "accounts", "anthropic_api_base"];
                for k in obj.keys() {
                    if !allowed.contains(&k.as_str()) {
                        bail!(WorkbenchError::new(
                            "Gateway uses api_base, api_key_env, accounts and optional anthropic_api_base.",
                            400,
                            "workbench",
                        ));
                    }
                }
                if let Some(api_base) = obj.get("api_base") {
                    endpoint(api_base)?;
                }
                if let Some(anthropic_api_base) = obj.get("anthropic_api_base") {
                    endpoint(anthropic_api_base)?;
                }
                if let Some(accounts) = obj.get("accounts") {
                    if !accounts.is_object() {
                        bail!(WorkbenchError::new(
                            "Gateway accounts must map model prefixes to account names.",
                            400,
                            "workbench",
                        ));
                    }
                    let accounts_obj = accounts.as_object().unwrap();
                    require(
                        accounts_obj.len() <= 100
                            && accounts_obj
                                .iter()
                                .all(|(k, v)| !k.is_empty() && v.is_string()),
                        "Gateway accounts must map model prefixes to account names.",
                        400,
                    )?;
                }
                let key_env = obj
                    .get("api_key_env")
                    .and_then(Value::as_str)
                    .unwrap_or("OPENAI_API_KEY");
                require(
                    crate::util::is_valid_env_name(key_env),
                    "Choose the environment variable containing the gateway key.",
                    400,
                )?;
            }
            "provider" => {
                let prov = value.as_str().unwrap_or("");
                crate::provider::get(prov);
            }
            "auth" => {
                let auth = value.as_str().unwrap_or("");
                require(
                    matches!(auth, "auto" | "chatgpt" | "api_key" | "google" | "none"),
                    "Unknown authentication method.",
                    400,
                )?;
            }
            "api_key_env" => {
                let env = value.as_str().unwrap_or("");
                require(
                    crate::util::is_valid_env_name(env),
                    "Choose the environment variable containing the API key.",
                    400,
                )?;
            }
            "service_tier" => {
                let tier = value.as_str().unwrap_or("");
                require(
                    !tier.is_empty() && tier.len() <= 100 && !tier.chars().any(|c| c.is_whitespace()),
                    "Service tier must be a nonempty name, or null to leave it unspecified.",
                    400,
                )?;
            }
            "context_window" | "max_output_tokens" => {
                require(
                    value.is_number()
                        && value.as_u64().unwrap_or(0) >= 1
                        && value.as_u64().unwrap_or(0) <= 100_000_000,
                    format!("Invalid {key} token limit."),
                    400,
                )?;
            }
            "model_options" => {
                if !value.is_object() {
                    bail!(WorkbenchError::new("Model options must be an object of model IDs.", 400, "workbench"));
                }
                let obj = value.as_object().unwrap();
                require(
                    obj.len() <= 200,
                    "Model options must be an object of model IDs.",
                    400,
                )?;
                let allowed: &[&str] = &[
                    "context_window", "max_output_tokens", "reasoning_effort", "request_extra", "service_tier",
                ];
                for (model, options) in obj {
                    require(
                        !model.is_empty() && model.len() <= 1000 && options.is_object()
                            && options.as_object().unwrap().iter().all(|(k, v)| {
                                allowed.contains(&k.as_str()) && !v.is_null()
                            }),
                        "Invalid model options.",
                        400,
                    )?;
                }
            }
            "request_extra" | "shell_environment_policy" => {
                require(
                    value.is_object(),
                    format!("{key} must be a JSON object."),
                    400,
                )?;
            }
            "bash_timeout_s" | "retry_budget_s" => {
                require(
                    value.is_number()
                        && value.as_f64().unwrap_or(0.0) >= 1.0
                        && value.as_f64().unwrap_or(0.0) <= 86400.0,
                    format!("{key} must be 1–86400 seconds."),
                    400,
                )?;
            }
            "request_max_retries" | "stream_max_retries" => {
                require(
                    value.is_number()
                        && value.as_u64().unwrap_or(0) <= 100,
                    format!("{key} must be 0–100 retries."),
                    400,
                )?;
            }
            "stream_idle_timeout_ms" => {
                require(
                    value.is_number()
                        && value.as_u64().unwrap_or(0) >= 1
                        && value.as_u64().unwrap_or(0) <= 86400000,
                    format!("{key} must be 1–86400000 milliseconds."),
                    400,
                )?;
            }
            "unbounded_connection_retries" => {
                require(
                    value.is_boolean(),
                    format!("{key} must be true or false."),
                    400,
                )?;
            }
            _ => {
                require(
                    value.is_string() && value.as_str().unwrap_or("").len() <= 1000,
                    format!("Invalid {key}."),
                    400,
                )?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn test_env(name: &str) -> Option<OsString> {
        std::env::var_os(name)
    }

    #[test]
    fn run_captures_stdout() {
        let dir = tempfile::tempdir().unwrap();
        let out = run(dir.path(), &["sh".to_string(), "-c".to_string(), "printf hi".to_string()], 20)
            .unwrap();
        assert_eq!(out, "hi");
        assert!(test_env("PATH").is_some());
    }

    #[test]
    fn run_failure_is_the_stderr_tail_with_409() {
        let dir = tempfile::tempdir().unwrap();
        let err = run(
            dir.path(),
            &["sh".to_string(), "-c".to_string(), "printf oops >&2; exit 3".to_string()],
            20,
        )
        .unwrap_err();
        let text = format!("{err}");
        assert!(text.contains("oops"), "unexpected error: {text}");
        let wb = err.downcast_ref::<WorkbenchError>().unwrap();
        assert_eq!(wb.status, 409);
    }

    #[test]
    fn run_missing_program_and_timeout_are_409() {
        let dir = tempfile::tempdir().unwrap();
        let err = run(dir.path(), &["freehand-no-such-program-xyz".to_string()], 20).unwrap_err();
        assert!(format!("{err}").contains("Could not start freehand-no-such-program-xyz"));
        let err = run(dir.path(), &["sleep".to_string(), "5".to_string()], 1).unwrap_err();
        assert!(format!("{err}").contains("timed out"), "unexpected: {err}");
    }
}

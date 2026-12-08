//! Human-side lifecycle hooks, configured only in ~/.freehand/config.json (never from a repository).
//!
//! Hooks let the person wire notifications, audit logs or policy checks without changing the model's tools or prompt:
//!
//! ```json
//! {"hooks": {
//!     "pre_bash":  [{"command": "~/.freehand/hooks/check.sh", "timeout_s": 10}],
//!     "post_bash": ["~/.freehand/hooks/log.sh"],
//!     "post_turn": ["~/.freehand/hooks/notify.sh"]
//! }}
//! ```
//!
//! Each hook receives a JSON event object on stdin. A non-zero exit from `pre_bash` blocks the command and returns its
//! stderr (or stdout) to the model as the refusal reason; other hooks are observational and never fail a turn.
//! Freehand waits for the hook command itself; processes it starts in the background keep running after it exits.

use crate::agent::Agent;
use crate::session;
use serde_json::{json, Value};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const EVENTS: [&str; 4] = ["on_session_start", "pre_bash", "post_bash", "post_turn"];
pub const DEFAULT_TIMEOUT_S: f64 = 15.0;
pub const MAX_TIMEOUT_S: f64 = 120.0;

#[derive(Debug, Clone, PartialEq)]
pub struct HookSpec {
    pub command: String,
    pub timeout_s: f64,
}

/// Hook specs for *event* from user config.json: [{"command": str, "timeout_s": float}, ...].
pub fn configured(event: &str) -> Vec<HookSpec> {
    let settings = session::load_settings();
    configured_from_settings(event, &settings)
}

/// Hook specs for *event* from *settings* (pure function for testing).
pub fn configured_from_settings(event: &str, settings: &Value) -> Vec<HookSpec> {
    let raw = match settings.get("hooks") {
        Some(v) if v.is_object() => v,
        _ => return vec![],
    };

    let entries = match raw.get(event) {
        Some(v) => v,
        None => return vec![],
    };

    // If entries is a string or dict, wrap it in a list
    let items: Vec<Value> = match entries {
        Value::String(_) | Value::Object(_) => vec![entries.clone()],
        Value::Array(arr) => arr.clone(),
        _ => return vec![],
    };

    let mut out = Vec::new();
    for item in items {
        match &item {
            Value::String(s) if !s.trim().is_empty() => {
                out.push(HookSpec {
                    command: s.trim().to_string(),
                    timeout_s: DEFAULT_TIMEOUT_S,
                });
            }
            Value::Object(obj) => {
                if let Some(cmd) = obj.get("command").and_then(Value::as_str) {
                    if !cmd.trim().is_empty() {
                        let raw_t = obj.get("timeout_s").cloned().unwrap_or(json!(DEFAULT_TIMEOUT_S));
                        let t = match raw_t.as_f64() {
                            Some(f) => f.max(1.0).min(MAX_TIMEOUT_S),
                            None => DEFAULT_TIMEOUT_S,
                        };
                        out.push(HookSpec {
                            command: cmd.trim().to_string(),
                            timeout_s: t,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// The refusal reason from a non-zero hook: stderr if it has anything, else stdout (at most 64 KiB each).
fn hook_reason(stderr: &str, stdout: &str) -> String {
    for text in [stderr, stdout] {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return trimmed.chars().take(1000).collect();
        }
    }
    String::new()
}

/// Run all configured hooks for *event*. When *blocking* is True, the first non-zero exit returns its reason.
pub fn run_event(event: &str, payload: Value, cwd: Option<&Path>, blocking: bool) -> Option<String> {
    let specs = configured(event);
    run_event_with_specs(event, payload, cwd, blocking, &specs)
}

/// Run hooks with explicit specs (for testing without env manipulation).
pub fn run_event_with_specs(
    event: &str,
    payload: Value,
    cwd: Option<&Path>,
    blocking: bool,
    specs: &[HookSpec],
) -> Option<String> {
    if specs.is_empty() {
        return None;
    }

    let mut body_obj = serde_json::Map::new();
    body_obj.insert("event".to_string(), json!(event));
    if let Some(obj) = payload.as_object() {
        for (k, v) in obj {
            body_obj.insert(k.clone(), v.clone());
        }
    }
    let body = format!("{}\n", serde_json::to_string(&Value::Object(body_obj)).unwrap_or_else(|_| "{}".to_string()));
    let body_bytes = body.as_bytes();

    for spec in specs {
        // Files, not pipes: run() waits for EOF on captured pipes, which a background process the hook started
        // keeps open long after the hook itself exited, so the hook would be waited on until its timeout.
        let result = run_hook_command(
            &spec.command,
            body_bytes,
            cwd,
            Duration::from_secs_f64(spec.timeout_s),
        );

        match result {
            Ok((exit_code, stdout_content, stderr_content)) => {
                if blocking && exit_code != 0 {
                    let reason = hook_reason(&stderr_content, &stdout_content);
                    return Some(if reason.is_empty() {
                        format!("hook exited with status {exit_code}")
                    } else {
                        reason
                    });
                }
            }
            Err(HookRunError::Timeout) => {
                if blocking {
                    return Some(format!("hook timed out after {}s", format_timeout(spec.timeout_s)));
                }
                continue;
            }
            Err(HookRunError::Io(e)) => {
                if blocking {
                    return Some(format!("hook could not run ({e})"));
                }
                continue;
            }
        }
    }
    None
}

fn format_timeout(t: f64) -> String {
    if t == t.trunc() {
        format!("{}", t as i64)
    } else {
        format!("{t}")
    }
}

enum HookRunError {
    Timeout,
    Io(std::io::Error),
}

fn run_hook_command(
    command: &str,
    stdin_bytes: &[u8],
    cwd: Option<&Path>,
    timeout: Duration,
) -> Result<(i32, String, String), HookRunError> {
    // Create temp files for stdin, stdout, stderr
    let stdin_file = tempfile::NamedTempFile::new().map_err(HookRunError::Io)?;
    let mut stdout_file = tempfile::NamedTempFile::new().map_err(HookRunError::Io)?;
    let mut stderr_file = tempfile::NamedTempFile::new().map_err(HookRunError::Io)?;

    stdin_file.as_file().write_all(stdin_bytes).map_err(HookRunError::Io)?;
    stdin_file.as_file().seek(SeekFrom::Start(0)).map_err(HookRunError::Io)?;

    // Clone the file handles for the child process
    let stdin_handle = stdin_file.as_file().try_clone().map_err(HookRunError::Io)?;
    let stdout_handle = stdout_file.as_file().try_clone().map_err(HookRunError::Io)?;
    let stderr_handle = stderr_file.as_file().try_clone().map_err(HookRunError::Io)?;

    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(command);
    cmd.stdin(Stdio::from(stdin_handle));
    cmd.stdout(Stdio::from(stdout_handle));
    cmd.stderr(Stdio::from(stderr_handle));

    if let Some(dir) = cwd {
        if dir.is_dir() {
            cmd.current_dir(dir);
        }
    }

    let mut child = cmd.spawn().map_err(HookRunError::Io)?;
    let start = Instant::now();

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let exit_code = status.code().unwrap_or(-1);
                // Flush and read contents (limit to 64 KiB each as in Python)
                let _ = stdout_file.flush();
                let _ = stderr_file.flush();
                let stdout_content = read_file_limited_from_file(&mut stdout_file, 64 * 1024);
                let stderr_content = read_file_limited_from_file(&mut stderr_file, 64 * 1024);
                return Ok((exit_code, stdout_content, stderr_content));
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(HookRunError::Timeout);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(HookRunError::Io(e)),
        }
    }
}

fn read_file_limited_from_file(file: &mut tempfile::NamedTempFile, limit: usize) -> String {
    let _ = file.seek(SeekFrom::Start(0));
    let mut buf = vec![0u8; limit];
    match file.read(&mut buf) {
        Ok(n) => String::from_utf8_lossy(&buf[..n]).into_owned(),
        Err(_) => String::new(),
    }
}

/// Wire user hooks onto *agent* without making runtime/ depend on hooks.py.
pub fn attach(agent: &mut Agent, session_dir: &Path, cwd: &Path) {
    let sid = session_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let cwd_owned = cwd.to_path_buf();
    let sid_clone = sid.clone();

    agent.pre_bash_hook = Some(std::sync::Arc::new(move |command: &str| {
        let payload = json!({
            "session": sid_clone,
            "cwd": cwd_owned.display().to_string(),
            "command": command,
        });
        run_event("pre_bash", payload, Some(&cwd_owned), true)
    }));

    let cwd_owned2 = cwd.to_path_buf();
    let sid_clone2 = sid.clone();
    agent.post_bash_hook = Some(std::sync::Arc::new(move |command: &str, exit_code: i32, duration_s: f64| {
        let payload = json!({
            "session": sid_clone2,
            "cwd": cwd_owned2.display().to_string(),
            "command": command,
            "exit_code": exit_code,
            "duration_s": (duration_s * 1000.0).round() / 1000.0,
        });
        let _ = run_event("post_bash", payload, Some(&cwd_owned2), false);
    }));

    // on_session_start
    let payload = json!({
        "session": sid,
        "cwd": cwd.display().to_string(),
    });
    let _ = run_event("on_session_start", payload, Some(cwd), false);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn configured_string_form() {
        let settings = json!({
            "hooks": {
                "pre_bash": "~/.freehand/hooks/check.sh"
            }
        });

        let specs = configured_from_settings("pre_bash", &settings);
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].command, "~/.freehand/hooks/check.sh");
        assert_eq!(specs[0].timeout_s, DEFAULT_TIMEOUT_S);
    }

    #[test]
    fn configured_object_form() {
        let settings = json!({
            "hooks": {
                "pre_bash": {"command": "~/.freehand/hooks/check.sh", "timeout_s": 10}
            }
        });

        let specs = configured_from_settings("pre_bash", &settings);
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].command, "~/.freehand/hooks/check.sh");
        assert_eq!(specs[0].timeout_s, 10.0);
    }

    #[test]
    fn configured_array_form() {
        let settings = json!({
            "hooks": {
                "pre_bash": [
                    {"command": "~/.freehand/hooks/a.sh", "timeout_s": 5},
                    "~/.freehand/hooks/b.sh"
                ]
            }
        });

        let specs = configured_from_settings("pre_bash", &settings);
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].command, "~/.freehand/hooks/a.sh");
        assert_eq!(specs[0].timeout_s, 5.0);
        assert_eq!(specs[1].command, "~/.freehand/hooks/b.sh");
        assert_eq!(specs[1].timeout_s, DEFAULT_TIMEOUT_S);
    }

    #[test]
    fn configured_timeout_clamp() {
        let settings = json!({
            "hooks": {
                "pre_bash": [
                    {"command": "a.sh", "timeout_s": 0},
                    {"command": "b.sh", "timeout_s": 200},
                    {"command": "c.sh", "timeout_s": 60}
                ]
            }
        });

        let specs = configured_from_settings("pre_bash", &settings);
        assert_eq!(specs.len(), 3);
        assert_eq!(specs[0].timeout_s, 1.0); // clamped to min
        assert_eq!(specs[1].timeout_s, MAX_TIMEOUT_S); // clamped to max
        assert_eq!(specs[2].timeout_s, 60.0);
    }

    #[test]
    fn configured_invalid_entries_skipped() {
        let settings = json!({
            "hooks": {
                "pre_bash": [
                    "",
                    "  ",
                    {"command": ""},
                    {"command": "  "},
                    {"timeout_s": 10},
                    "valid.sh"
                ]
            }
        });

        let specs = configured_from_settings("pre_bash", &settings);
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].command, "valid.sh");
    }

    #[test]
    fn configured_no_hooks_returns_empty() {
        let settings = json!({});

        let specs = configured_from_settings("pre_bash", &settings);
        assert!(specs.is_empty());
    }

    #[test]
    fn run_event_no_hooks_returns_none() {
        let result = run_event_with_specs("pre_bash", json!({"command": "ls"}), None, true, &[]);
        assert!(result.is_none());
    }

    #[test]
    fn run_event_nonblocking_success() {
        let temp = tempfile::tempdir().unwrap();
        let script_path = temp.path().join("hook.sh");
        fs::write(&script_path, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let specs = vec![HookSpec {
            command: script_path.display().to_string(),
            timeout_s: DEFAULT_TIMEOUT_S,
        }];

        let result = run_event_with_specs("post_bash", json!({"command": "ls"}), None, false, &specs);
        assert!(result.is_none());
    }

    #[test]
    fn run_event_blocking_failure_returns_stderr() {
        let temp = tempfile::tempdir().unwrap();
        let script_path = temp.path().join("hook.sh");
        fs::write(&script_path, "#!/bin/sh\necho 'blocked by policy' >&2\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let specs = vec![HookSpec {
            command: script_path.display().to_string(),
            timeout_s: DEFAULT_TIMEOUT_S,
        }];

        let result = run_event_with_specs("pre_bash", json!({"command": "rm -rf /"}), None, true, &specs);
        assert_eq!(result, Some("blocked by policy".to_string()));
    }

    #[test]
    fn run_event_blocking_failure_falls_back_to_stdout() {
        let temp = tempfile::tempdir().unwrap();
        let script_path = temp.path().join("hook.sh");
        fs::write(&script_path, "#!/bin/sh\necho 'stdout reason'\nexit 2\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let specs = vec![HookSpec {
            command: script_path.display().to_string(),
            timeout_s: DEFAULT_TIMEOUT_S,
        }];

        let result = run_event_with_specs("pre_bash", json!({"command": "ls"}), None, true, &specs);
        assert_eq!(result, Some("stdout reason".to_string()));
    }

    #[test]
    fn run_event_blocking_failure_no_output() {
        let temp = tempfile::tempdir().unwrap();
        let script_path = temp.path().join("hook.sh");
        fs::write(&script_path, "#!/bin/sh\nexit 42\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let specs = vec![HookSpec {
            command: script_path.display().to_string(),
            timeout_s: DEFAULT_TIMEOUT_S,
        }];

        let result = run_event_with_specs("pre_bash", json!({"command": "ls"}), None, true, &specs);
        assert_eq!(result, Some("hook exited with status 42".to_string()));
    }
}

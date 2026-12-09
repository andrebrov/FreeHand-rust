use anyhow::Result;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const CORE_ENV: &[&str] = &[
    "HOME", "LANG", "LC_ALL", "LC_CTYPE", "LOGNAME", "PATH", "SHELL", "TERM", "TMPDIR", "USER", "TZ",
    "FREEHAND_HOME", "FREEHAND_SESSION",
];
pub const DEFAULT_ENV_EXCLUDES: &[&str] = &["*KEY*", "*SECRET*", "*TOKEN*"];

pub fn wildcard(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut match_at) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            pi += 1;
            match_at = ti;
        } else if let Some(s) = star {
            pi = s + 1;
            match_at += 1;
            ti = match_at;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn matches_any(patterns: &[String], value: &str) -> bool {
    let upper = value.to_uppercase();
    patterns.iter().any(|p| wildcard(&p.to_uppercase(), &upper))
}

pub fn filter_env(env: &BTreeMap<String, String>, policy: Option<&Value>) -> BTreeMap<String, String> {
    let Some(policy) = policy.filter(|v| v.is_object() && !v.as_object().unwrap().is_empty()) else {
        return env.clone();
    };
    let inherit = policy.get("inherit").and_then(Value::as_str).unwrap_or("all").to_lowercase();
    let mut out: BTreeMap<String, String> = match inherit.as_str() {
        "none" => BTreeMap::new(),
        "core" => env.iter().filter(|(k, _)| CORE_ENV.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect(),
        _ => env.clone(),
    };
    let ignore_defaults = policy.get("ignore_default_excludes").and_then(Value::as_bool).unwrap_or(true);
    let mut excludes: Vec<String> = if ignore_defaults { vec![] } else { DEFAULT_ENV_EXCLUDES.iter().map(|s| s.to_string()).collect() };
    if let Some(extra) = policy.get("exclude").and_then(Value::as_array) {
        excludes.extend(extra.iter().filter_map(Value::as_str).map(String::from));
    }
    if !excludes.is_empty() {
        out.retain(|k, _| !matches_any(&excludes, k));
    }
    let only: Vec<String> = policy
        .get("include_only")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
        .unwrap_or_default();
    if !only.is_empty() {
        out.retain(|k, _| matches_any(&only, k));
    }
    if let Some(set) = policy.get("set").and_then(Value::as_object) {
        for (k, v) in set {
            if !v.is_null() {
                out.insert(k.clone(), match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                });
            }
        }
    }
    out
}

pub fn validate_args(name: &str, args: &Value) -> Result<(), String> {
    let obj = args.as_object().ok_or_else(|| format!("{name}: arguments must be a JSON object; nothing was run"))?;
    if name == "bash" && !obj.get("command").map(Value::is_string).unwrap_or(false) {
        return Err("bash: missing or invalid argument(s) command; nothing was run".to_string());
    }
    if name == "bash" {
        if let Some(t) = obj.get("timeout_s").filter(|v| !v.is_null()) {
            let valid = t.is_number() || t.as_str().map(|s| s.trim().parse::<f64>().is_ok()).unwrap_or(false);
            if !valid {
                return Err("bash: timeout_s must be a number of seconds; nothing was run".to_string());
            }
        }
    }
    Ok(())
}

pub struct BashResult {
    pub text: String,
    pub exit_code: i32,
    pub killed: bool,
    pub duration_s: f64,
    pub chars: usize,
    pub output_file: String,
}

#[allow(clippy::too_many_arguments)]
pub fn bash(
    command: &str,
    timeout_s: u64,
    cwd: &Path,
    env: BTreeMap<String, String>,
    outfile: &Path,
    max_chars: usize,
    cancel: Option<&std::sync::Arc<crate::agent::CancelState>>,
) -> Result<BashResult> {
    fs::create_dir_all(cwd)?;
    if let Some(parent) = outfile.parent() {
        fs::create_dir_all(parent)?;
    }
    let shell = if Path::new("/bin/bash").exists() { "/bin/bash" } else { "/bin/sh" };
    let mut file = fs::OpenOptions::new().create(true).write(true).truncate(true).open(outfile)?;
    writeln!(file, "$ {command}")?;
    file.flush()?;
    let mut cmd = Command::new(shell);
    cmd.arg("-lc").arg(command).current_dir(cwd).envs(env).stdin(Stdio::null());
    cmd.stdout(Stdio::from(file.try_clone()?)).stderr(Stdio::from(file));
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    let pid = child.id() as i32;
    if let Some(c) = cancel {
        c.set_pid(Some(pid));
    }
    let started = Instant::now();
    let mut killed = false;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let cancelled = cancel.map(|c| c.is_set()).unwrap_or(false);
        if cancelled || started.elapsed() >= Duration::from_secs(timeout_s) {
            killed = true;
            #[cfg(unix)]
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
            #[cfg(not(unix))]
            let _ = child.kill();
            break child.wait()?;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    if let Some(c) = cancel {
        c.clear_pid(pid);
    }
    let duration_s = started.elapsed().as_secs_f64();
    let size = fs::metadata(outfile)?.len() as usize;
    let raw = if size <= 4_000_000 {
        fs::read(outfile)?
    } else {
        let mut bytes = Vec::new();
        let mut f = fs::File::open(outfile)?;
        use std::io::{Read, Seek, SeekFrom};
        let mut head = vec![0; 2_000_000];
        f.read_exact(&mut head)?;
        bytes.extend(head);
        bytes.extend_from_slice(format!("\n…[{} bytes omitted here; full output: {}]…\n", size - 4_000_000, outfile.display()).as_bytes());
        f.seek(SeekFrom::Start((size - 2_000_000) as u64))?;
        f.read_to_end(&mut bytes)?;
        bytes
    };
    let text = String::from_utf8_lossy(&raw).to_string();
    let prefix = format!("$ {command}\n");
    let text = text.strip_prefix(&prefix).unwrap_or(&text).to_string();
    let shown = crate::util::truncate_middle(&text, max_chars, Some(&outfile.display().to_string()));
    let tail = if killed { format!("[killed after {timeout_s}s timeout]") } else { format!("[exit {}, {:.1}s]", status.code().unwrap_or(-1), duration_s) };
    let text = format!("{}{}", if shown.trim().is_empty() { String::new() } else { format!("{}\n", shown.trim_end_matches('\n')) }, tail);
    Ok(BashResult {
        chars: text.chars().count(),
        text,
        exit_code: status.code().unwrap_or(-1),
        killed,
        duration_s,
        output_file: outfile.display().to_string(),
    })
}

pub fn tool_spec(user: &str) -> Value {
    serde_json::json!({
        "type": "function",
        "name": "bash",
        "description": format!("Run a bash command (bash -lc) as {user} in the workdir from config.json. Returns combined stdout+stderr and the exit code; the process group is killed after timeout_s seconds (default from config.json). For a job that should keep running, start it detached and log to a file: nohup CMD > LOG 2>&1 &  then read LOG later."),
        "parameters": {
            "type": "object",
            "properties": {
                "command": {"type": "string"},
                "timeout_s": {"type": "integer", "description": "seconds before the command is killed"},
                "description": {
                    "type": "string",
                    "description": "Required: a clear, concise description of what this command does, in active voice and in the person's language. Never use words like 'complex' or 'risk'; just describe what it does. Use plain words, not internal reasoning. Do not echo the command's text, flags or file paths: the person often reads this description without seeing the command. For simple commands (git, npm, standard CLI tools), keep it brief (about 5–10 English words, or similarly concise in the person's language): ls → 'List files in current directory'; git status → 'Show working tree status'; npm install → 'Install package dependencies'. For commands harder to parse at a glance (pipes, obscure flags, etc.), add enough context to clarify what they do: find . -name '*.tmp' -delete → 'Find and delete temporary files recursively'; git reset --hard origin/main → 'Discard all local changes and match remote main'; curl -s url | jq '.data[]' → 'Fetch JSON from URL and extract data array elements'."
                }
            },
            "required": ["command", "description"],
            "additionalProperties": false
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_env_globs() {
        assert!(wildcard("*KEY*", "OPENAI_API_KEY"));
        assert!(!wildcard("*KEY*", "PATH"));
        assert!(wildcard("foo?", "foo1"));
        assert!(!wildcard("foo?", "foo12"));
    }

    #[test]
    fn filters_default_secret_patterns() {
        let env = BTreeMap::from([
            ("PATH".into(), "/bin".into()),
            ("MY_SECRET".into(), "x".into()),
            ("HOME".into(), "/tmp".into()),
        ]);
        let policy = serde_json::json!({"ignore_default_excludes": false});
        let out = filter_env(&env, Some(&policy));
        assert!(!out.contains_key("MY_SECRET"));
        assert!(out.contains_key("PATH"));
    }
}

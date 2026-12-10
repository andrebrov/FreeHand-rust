//! Integration tests for the `cli.py` subcommands ported in `cli_cmds`: status/login/logout,
//! mcp add/list/remove, sessions/stats/gc/skills against an empty home, and doctor's offline rows.

use std::process::{Command, Output};

fn run(home: &std::path::Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_freehand"));
    cmd.args(args)
        .env("FREEHAND_HOME", home)
        .env("HOME", home)
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("COPILOT_GITHUB_TOKEN")
        .env_remove("GH_TOKEN")
        .env_remove("FREEHAND_SESSION")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    cmd.output().expect("run freehand")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn status_login_key_logout_round_trip() {
    let home = tempfile::tempdir().unwrap();
    let out = run(home.path(), &["status"]);
    assert_eq!(out.status.code(), Some(1), "no credentials yet: {}", stdout(&out));
    assert!(stdout(&out).contains("Not signed in with ChatGPT"));

    let out = run(home.path(), &["login", "openai", "--api-key", "sk-test-123"]);
    assert_eq!(out.status.code(), Some(0), "login: {}{}", stdout(&out), stderr(&out));
    assert!(stdout(&out).contains("Saved in"), "{}", stdout(&out));

    let out = run(home.path(), &["status"]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    assert!(stdout(&out).contains("API key OPENAI_API_KEY: saved"), "{}", stdout(&out));
    assert!(stdout(&out).contains("Provider of new sessions: openai-responses"), "{}", stdout(&out));

    let out = run(home.path(), &["logout", "openai"]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    assert!(stdout(&out).contains("Removed the saved OpenAI API key."), "{}", stdout(&out));

    let out = run(home.path(), &["status"]);
    assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));

    let out = run(home.path(), &["logout"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("Not signed in."), "{}", stdout(&out));
}

#[test]
fn mcp_add_list_remove_and_validation() {
    let home = tempfile::tempdir().unwrap();
    let out = run(home.path(), &["mcp", "list"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("No MCP servers."), "{}", stdout(&out));

    let out = run(home.path(), &["mcp", "add", "demo", "--", "python3", "-m", "some.module"]);
    assert_eq!(out.status.code(), Some(0), "{}{}", stdout(&out), stderr(&out));
    assert!(stdout(&out).contains("Added demo: python3 -m some.module"), "{}", stdout(&out));

    let out = run(home.path(), &["mcp", "servers"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("demo  python3 -m some.module"), "{}", stdout(&out));

    let out = run(home.path(), &["mcp", "add", "bad name", "--", "echo"]);
    assert_eq!(out.status.code(), Some(2), "{}", stdout(&out));

    let out = run(home.path(), &["mcp", "add", "both", "--url", "http://127.0.0.1:9/mcp", "--", "echo"]);
    assert_eq!(out.status.code(), Some(2), "{}", stdout(&out));

    let out = run(home.path(), &["mcp", "tools", "nosuch"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("No MCP server is called \"nosuch\""), "{}", stderr(&out));

    let out = run(home.path(), &["mcp", "remove", "demo"]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    assert!(stdout(&out).contains("Removed demo."), "{}", stdout(&out));

    let out = run(home.path(), &["mcp", "remove", "demo"]);
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn empty_home_sessions_stats_gc_skills_doctor() {
    let home = tempfile::tempdir().unwrap();

    let out = run(home.path(), &["sessions"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("No sessions here yet."), "{}", stdout(&out));

    let out = run(home.path(), &["sessions", "export", "nope"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("No single session matches"), "{}", stderr(&out));

    let out = run(home.path(), &["stats", "--days", "7"]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    assert!(
        stdout(&out).starts_with("Token use in the last 7 days (Freehand sessions; Codex and Claude Code from their local logs)"),
        "{}",
        stdout(&out)
    );

    let out = run(home.path(), &["gc", "--dry-run"]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    assert!(stdout(&out).contains("Nothing to clean (threshold: 30 days)."), "{}", stdout(&out));

    let out = run(home.path(), &["skills"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("No skills."), "{}", stdout(&out));
    assert!(stdout(&out).contains("not trusted"), "{}", stdout(&out));

    // Doctor is offline: with the key env vars removed and an empty home it reports the missing
    // credentials and exits 1, still printing every row.
    let out = run(home.path(), &["doctor"]);
    assert_eq!(out.status.code(), Some(1), "{}{}", stdout(&out), stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("doctor"), "{text}");
    assert!(text.contains("credentials"), "{text}");
    assert!(text.contains("disk"), "{text}");
}

#[test]
fn trace_and_sessions_round_trip_on_a_fabricated_session() {
    let home = tempfile::tempdir().unwrap();
    let sid = "1700000000-abc123";
    let sess = home.path().join("sessions").join(sid);
    std::fs::create_dir_all(sess.join(".state")).unwrap();
    let cwd = std::env::current_dir().unwrap();
    std::fs::write(
        sess.join("session.json"),
        format!(r#"{{"id":"{sid}","cwd":{},"title":"Test chat"}}"#, serde_json::Value::String(cwd.display().to_string())),
    )
    .unwrap();
    std::fs::write(
        sess.join(".state").join("meta.json"),
        r#"{"turn":1,"model_calls":2,"input_tokens":1500,"output_tokens":40,"status":"done"}"#,
    )
    .unwrap();
    std::fs::write(sess.join("transcript.json"), r#"{"items":[]}"#).unwrap();

    let out = run(home.path(), &["sessions", "--all"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(stdout(&out).contains(sid), "{}", stdout(&out));
    assert!(stdout(&out).contains("Test chat"), "{}", stdout(&out));

    let out = run(home.path(), &["sessions", "export", "1700"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(stdout(&out).contains("Test chat"), "{}", stdout(&out));

    let out = run(home.path(), &["trace", "1700"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("has no call trace"), "{}", stderr(&out));

    let out = run(home.path(), &["sessions", "rm", "1700", "--yes"]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    assert!(!sess.exists(), "session dir removed");
}

// --- top-level dispatch: -p/--print, --json, -c/--continue, --resume, first message ---

fn run_in(
    home: &std::path::Path,
    cwd: &std::path::Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
    stdin_data: Option<&str>,
) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_freehand"));
    cmd.args(args)
        .current_dir(cwd)
        .env("FREEHAND_HOME", home)
        .env("HOME", home)
        .env("FH_TEST_KEY", "sk-test")
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn freehand");
    if let Some(data) = stdin_data {
        use std::io::Write;
        child.stdin.take().unwrap().write_all(data.as_bytes()).unwrap();
    }
    child.wait_with_output().expect("run freehand")
}

fn say_response(text: &str) -> serde_json::Value {
    serde_json::json!({
        "id": "resp1", "status": "completed", "model": "fake",
        "output": [{
            "type": "message", "id": "m1", "role": "assistant", "status": "completed",
            "content": [{"type": "output_text", "text": text, "annotations": []}],
        }],
        "usage": {"input_tokens": 10, "output_tokens": 5},
    })
}

fn serve_texts(texts: &[&str]) -> (String, std::thread::JoinHandle<()>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let texts: Vec<String> = texts.iter().map(|t| t.to_string()).collect();
    let handle = std::thread::spawn(move || {
        for text in &texts {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut header_end = None;
            while header_end.is_none() {
                let mut chunk = [0u8; 4096];
                let n = stream.read(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                }
            }
            let header_end = header_end.unwrap_or(buf.len());
            let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
            let len = headers
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            while buf.len() < header_end + len {
                let mut chunk = [0u8; 4096];
                let n = stream.read(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            let payload = serde_json::to_vec(&say_response(text)).unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            )
            .unwrap();
            stream.write_all(&payload).unwrap();
            stream.flush().unwrap();
        }
    });
    (url, handle)
}

/// Like `serve_texts` but answers with a streamed (SSE) Responses reply: two text deltas, the
/// completed item, then `response.completed` carrying the full response.
fn serve_sse_texts(texts: &[&str]) -> (String, std::thread::JoinHandle<()>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let texts: Vec<String> = texts.iter().map(|t| t.to_string()).collect();
    let handle = std::thread::spawn(move || {
        for text in &texts {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut header_end = None;
            while header_end.is_none() {
                let mut chunk = [0u8; 4096];
                let n = stream.read(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                }
            }
            let header_end = header_end.unwrap_or(buf.len());
            let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
            let len = headers
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            while buf.len() < header_end + len {
                let mut chunk = [0u8; 4096];
                let n = stream.read(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            let full = say_response(text);
            let (a, b) = text.split_at(text.len() / 2);
            let events = format!(
                "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: {}\n\n",
                serde_json::json!({"type": "response.output_text.delta", "delta": a}),
                serde_json::json!({"type": "response.output_text.delta", "delta": b}),
                serde_json::json!({"type": "response.output_item.done", "output_index": 0, "item": full["output"][0]}),
                serde_json::json!({"type": "response.completed", "response": full}),
            );
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
            stream.write_all(events.as_bytes()).unwrap();
            stream.flush().unwrap();
        }
    });
    (url, handle)
}

/// One request answered with the given SSE body, verbatim.
fn serve_one_sse(body: String) -> (String, std::thread::JoinHandle<()>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = Vec::new();
        let mut header_end = None;
        while header_end.is_none() {
            let mut chunk = [0u8; 4096];
            let n = stream.read(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = Some(pos + 4);
            }
        }
        let header_end = header_end.unwrap_or(buf.len());
        let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let len = headers
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .and_then(|v| v.trim().parse::<usize>().ok())
            })
            .unwrap_or(0);
        while buf.len() < header_end + len {
            let mut chunk = [0u8; 4096];
            let n = stream.read(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
        stream.write_all(body.as_bytes()).unwrap();
        stream.flush().unwrap();
    });
    (url, handle)
}

fn serve_status(status: u16, body: String) -> (String, std::thread::JoinHandle<()>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = Vec::new();
        let mut header_end = None;
        while header_end.is_none() {
            let mut chunk = [0u8; 4096];
            let n = stream.read(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = Some(pos + 4);
            }
        }
        let header_end = header_end.unwrap_or(buf.len());
        let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let len = headers
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .and_then(|v| v.trim().parse::<usize>().ok())
            })
            .unwrap_or(0);
        while buf.len() < header_end + len {
            let mut chunk = [0u8; 4096];
            let n = stream.read(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let reason = match status {
            400 => "Bad Request",
            401 => "Unauthorized",
            _ => "Error",
        };
        write!(stream, "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
        stream.write_all(body.as_bytes()).unwrap();
        stream.flush().unwrap();
    });
    (url, handle)
}

fn session_dirs(home: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut dirs: Vec<_> = std::fs::read_dir(home.join("sessions"))
        .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect())
        .unwrap_or_default();
    dirs.sort();
    dirs
}

#[test]
fn print_headless_json_then_continue_and_resume() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let (base, handle) = serve_texts(&["first reply", "second reply", "third reply"]);
    let api_base = format!("{base}/v1");
    let tail = ["--json", "--api-base", api_base.as_str(), "--model", "fake", "--api-key-env", "FH_TEST_KEY"];

    let mut args = vec!["-p", "do the first thing"];
    args.extend(tail.iter());
    let out = run_in(home.path(), work.path(), &args, &[], None);
    assert_eq!(out.status.code(), Some(0), "{}{}", stdout(&out), stderr(&out));
    let lines: Vec<serde_json::Value> = stdout(&out)
        .lines()
        .filter(|l| l.starts_with('{'))
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.first().unwrap()["type"], "session");
    assert_eq!(lines[0]["schema"], 1);
    assert_eq!(lines[0]["resumed"], false);
    let result = lines.last().unwrap();
    assert_eq!(result["type"], "result");
    assert_eq!(result["status"], "done");
    assert_eq!(result["summary"], "first reply");
    assert_eq!(result["model"], "fake");
    assert_eq!(result["usage"]["model_calls"], 1);

    let dirs = session_dirs(home.path());
    assert_eq!(dirs.len(), 1);
    let sid = dirs[0].file_name().unwrap().to_string_lossy().into_owned();
    assert!(std::fs::read_to_string(dirs[0].join("task.md")).unwrap().contains("do the first thing"));

    let mut args = vec!["-c", "-p", "next message"];
    args.extend(tail.iter());
    let out = run_in(home.path(), work.path(), &args, &[], None);
    assert_eq!(out.status.code(), Some(0), "{}{}", stdout(&out), stderr(&out));
    assert!(stderr(&out).contains("Ignored for a resumed session"), "{}", stderr(&out));
    let lines: Vec<serde_json::Value> = stdout(&out)
        .lines()
        .filter(|l| l.starts_with('{'))
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines[0]["resumed"], true);
    assert_eq!(lines.last().unwrap()["summary"], "second reply");
    assert_eq!(session_dirs(home.path()).len(), 1, "continue stays in the same session");

    let prefix = &sid[..8];
    let mut args = vec!["--resume", prefix, "-p", "third message"];
    args.extend(tail.iter());
    let out = run_in(home.path(), work.path(), &args, &[], None);
    assert_eq!(out.status.code(), Some(0), "{}{}", stdout(&out), stderr(&out));
    assert!(stdout(&out).contains("third reply"), "{}", stdout(&out));

    let transcript = std::fs::read_to_string(dirs[0].join("transcript.json")).unwrap();
    assert!(transcript.contains("next message"), "{transcript}");
    assert!(transcript.contains("third message"), "{transcript}");
    handle.join().unwrap();
}

#[test]
fn print_reads_stdin_and_expands_slash_commands() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let (base, handle) = serve_texts(&["done"]);
    let api_base = format!("{base}/v1");
    let out = run_in(
        home.path(),
        work.path(),
        &["-p", "-", "--api-base", api_base.as_str(), "--model", "fake", "--api-key-env", "FH_TEST_KEY"],
        &[],
        Some("/init"),
    );
    assert_eq!(out.status.code(), Some(0), "{}{}", stdout(&out), stderr(&out));
    assert_eq!(stdout(&out).trim(), "done");
    let dirs = session_dirs(home.path());
    assert_eq!(dirs.len(), 1);
    let task = std::fs::read_to_string(dirs[0].join("task.md")).unwrap();
    assert!(task.contains("write an AGENTS.md"), "{task}");
    handle.join().unwrap();
}

#[test]
fn print_streams_sse_reply() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let (base, handle) = serve_sse_texts(&["done"]);
    let api_base = format!("{base}/v1");
    let out = run_in(
        home.path(),
        work.path(),
        &["-p", "x", "--api-base", api_base.as_str(), "--model", "fake", "--api-key-env", "FH_TEST_KEY"],
        &[],
        None,
    );
    assert_eq!(out.status.code(), Some(0), "{}{}", stdout(&out), stderr(&out));
    assert_eq!(stdout(&out).trim(), "done");
    handle.join().unwrap();
}

#[test]
fn print_refusal_stops_turn_and_keeps_nothing() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let item = serde_json::json!({
        "type": "message", "id": "m1", "role": "assistant", "status": "completed",
        "content": [{"type": "refusal", "refusal": "REFUSAL-TEXT-MARKER"}],
    });
    let full = serde_json::json!({
        "id": "resp1", "status": "completed", "model": "fake",
        "output": [item],
        "usage": {"input_tokens": 10, "output_tokens": 5},
    });
    let events = format!(
        "data: {}\n\ndata: {}\n\n",
        serde_json::json!({"type": "response.output_item.done", "output_index": 0, "item": full["output"][0]}),
        serde_json::json!({"type": "response.completed", "response": full}),
    );
    let (base, handle) = serve_one_sse(events);
    let api_base = format!("{base}/v1");
    let out = run_in(
        home.path(),
        work.path(),
        &["-p", "do the thing", "--json", "--api-base", api_base.as_str(), "--model", "fake", "--api-key-env", "FH_TEST_KEY"],
        &[],
        None,
    );
    assert_eq!(out.status.code(), Some(0), "{}{}", stdout(&out), stderr(&out));
    let lines: Vec<serde_json::Value> = stdout(&out)
        .lines()
        .filter(|l| l.starts_with('{'))
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let result = lines.last().unwrap();
    assert_eq!(result["type"], "result");
    assert_eq!(result["status"], "stopped_refusal");
    assert_eq!(
        result["summary"],
        "the model's safety classifier declined this turn; nothing from that response was kept or run"
    );
    let dirs = session_dirs(home.path());
    assert_eq!(dirs.len(), 1);
    let transcript = std::fs::read_to_string(dirs[0].join("transcript.json")).unwrap();
    assert!(transcript.contains("do the thing"), "{transcript}");
    assert!(!transcript.contains("REFUSAL-TEXT-MARKER"), "refused output kept: {transcript}");
    let journal = std::fs::read_to_string(dirs[0].join("log").join("journal.jsonl")).unwrap();
    assert!(journal.contains("\"kind\":\"refusal\""), "{journal}");
    assert!(journal.contains("\"discarded_blocks\":1"), "{journal}");
    handle.join().unwrap();
}

#[test]
fn print_http_401_reports_failure_text() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let body = r#"{"error":{"message":"Incorrect API key provided","type":"invalid_request_error","code":"invalid_api_key"}}"#.to_string();
    let (base, handle) = serve_status(401, body);
    let api_base = format!("{base}/v1");
    let out = run_in(
        home.path(),
        work.path(),
        &["-p", "do the thing", "--json", "--api-base", api_base.as_str(), "--model", "fake", "--api-key-env", "FH_TEST_KEY"],
        &[],
        None,
    );
    assert_eq!(out.status.code(), Some(1), "{}{}", stdout(&out), stderr(&out));
    let lines: Vec<serde_json::Value> = stdout(&out)
        .lines()
        .filter(|l| l.starts_with('{'))
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let result = lines.last().unwrap();
    assert_eq!(result["type"], "result");
    assert_eq!(result["status"], "error");
    assert_eq!(
        result["summary"],
        "127.0.0.1 did not accept the API key (HTTP 401): Incorrect API key provided. \
         Check the key in $FH_TEST_KEY, or save a new one with `freehand login`."
    );
    handle.join().unwrap();
}

#[test]
fn print_usage_limit_stops_with_plan_wording() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let body = r#"{"error":{"message":"usage limit","code":"subscription_sharing_usage_limit_exceeded"}}"#.to_string();
    let (base, handle) = serve_status(400, body);
    let api_base = format!("{base}/v1");
    let out = run_in(
        home.path(),
        work.path(),
        &["-p", "do the thing", "--json", "--api-base", api_base.as_str(), "--model", "fake", "--api-key-env", "FH_TEST_KEY"],
        &[],
        None,
    );
    assert_eq!(out.status.code(), Some(1), "{}{}", stdout(&out), stderr(&out));
    let lines: Vec<serde_json::Value> = stdout(&out)
        .lines()
        .filter(|l| l.starts_with('{'))
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let result = lines.last().unwrap();
    assert_eq!(result["type"], "result");
    assert_eq!(result["status"], "stopped_usage_limit");
    assert_eq!(
        result["summary"],
        "Usage limit reached on your ChatGPT plan (or on Freehand's share of it). Manage usage: https://chatgpt.com/settings/usage"
    );
    handle.join().unwrap();
}

#[test]
fn print_validation_errors() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();

    let out = run_in(home.path(), work.path(), &["-p", ""], &[], None);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("No task"), "{}", stderr(&out));

    let out = run_in(home.path(), work.path(), &["-p", "-"], &[], Some("  \n"));
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("No task"), "{}", stderr(&out));

    let out = run_in(home.path(), work.path(), &["hello", "-p", "x"], &[], None);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("give the task once"), "{}", stderr(&out));

    let out = run_in(home.path(), work.path(), &["-p", "x", "--provider", "openai-chat"], &[], None);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("needs --api-base and --model"), "{}", stderr(&out));

    let out = run_in(home.path(), work.path(), &["--resume", "deadbeef", "-p", "hi"], &[], None);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("No single session matches"), "{}", stderr(&out));

    let out = run_in(
        home.path(),
        work.path(),
        &["--effort", "none", "--model", "no-such-model", "-p", "hi"],
        &[],
        None,
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("takes the reasoning effort"), "{}", stderr(&out));

    let out = run_in(home.path(), work.path(), &[], &[], None);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("needs a terminal"), "{}", stderr(&out));
}

#[test]
fn fork_copies_conversation_with_branch_title() {
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("FREEHAND_HOME", home.path());
    std::env::set_var("HOME", home.path());
    let work = tempfile::tempdir().unwrap();
    let src = freehand::session::create(Some(work.path()), true, None, true, None).unwrap();
    freehand::util::write_json(
        &src.join("transcript.json"),
        &serde_json::json!({"items": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hello"}]}]}),
    )
    .unwrap();
    let forked = freehand::session::fork(&src).unwrap();
    assert_ne!(forked, src);
    let title = freehand::session::title(&forked);
    assert!(title.ends_with("(branch)"), "{title}");
    assert!(title.starts_with(&freehand::session::title(&src)), "{title}");
    let items = freehand::util::read_json(&forked.join("transcript.json")).unwrap().unwrap();
    assert_eq!(items["items"][0]["role"], "user");
    let meta = freehand::util::read_json(&forked.join(".state").join("meta.json")).unwrap().unwrap();
    assert_eq!(meta["status"], "idle");
    assert!(src.join("transcript.json").exists(), "source session left as it was");
}


use freehand::config::Config;
use freehand::control::Controller;
use freehand::util;
use serde_json::{json, Value};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::tempdir;

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// One-response fake Responses API server; `delay` sleeps before answering request `index`.
fn serve_one(response: Value, delay: Duration) -> (String, Arc<Mutex<Vec<Value>>>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(vec![]));
    let reqs = requests.clone();
    let handle = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = Vec::new();
            let mut header_end = None;
            while header_end.is_none() {
                let mut chunk = [0u8; 4096];
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                        }
                    }
                    Err(_) => break,
                }
            }
            if let Some(header_end) = header_end {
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
                    let n = stream.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                if !delay.is_zero() {
                    thread::sleep(delay);
                }
                let body: Value = serde_json::from_slice(&buf[header_end..header_end + len]).unwrap_or(Value::Null);
                reqs.lock().unwrap().push(body);
                let payload = serde_json::to_vec(&response).unwrap();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(&payload);
                let _ = stream.flush();
            }
        }
    });
    (url, requests, handle)
}

fn say(text: &str) -> Value {
    json!({"id": "resp0", "status": "completed", "model": "fake",
           "output": [{"type": "message", "id": "msg1", "role": "assistant", "status": "completed",
                       "content": [{"type": "output_text", "text": text, "annotations": []}]}],
           "usage": {"input_tokens": 10, "input_tokens_details": {"cached_tokens": 0},
                     "output_tokens": 5, "output_tokens_details": {"reasoning_tokens": 0}}})
}

fn session(tmp: &Path, base: Option<&str>) -> (std::path::PathBuf, std::path::PathBuf) {
    let h = tmp.join("session");
    let work = tmp.join("work");
    fs::create_dir_all(h.join("log/outputs")).unwrap();
    fs::create_dir_all(h.join(".state")).unwrap();
    fs::create_dir_all(&work).unwrap();
    fs::write(h.join("prompt.md"), freehand::PROMPT).unwrap();
    fs::write(h.join("task.md"), "Say something.\n").unwrap();
    // A title already set: the post-turn auto-title must not spend a model call in tests.
    fs::write(h.join("session.json"), json!({"title": "Control test"}).to_string()).unwrap();
    let mut cfg = serde_json::to_value(Config::default()).unwrap();
    if let Some(base) = base {
        cfg["api_base"] = json!(format!("{base}/v1"));
    }
    cfg["model"] = json!("fake");
    cfg["workdir"] = json!(work);
    cfg["bash_timeout_s"] = json!(20);
    cfg["pricing_per_token"] = json!({"input": 1e-5, "cached_input": 1e-6, "output": 5e-5});
    util::write_json(&h.join("config.json"), &cfg).unwrap();
    (h, work)
}

fn collect(ctl: &Controller) -> Arc<Mutex<Vec<Value>>> {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    ctl.add_listener(1, Arc::new(move |ev: &Value| {
        sink.lock().unwrap().push(ev.clone());
    }));
    events
}

fn wait_for(events: &Arc<Mutex<Vec<Value>>>, what: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        let found = events
            .lock()
            .unwrap()
            .iter()
            .find(|e| e.get("type").and_then(Value::as_str) == Some(what))
            .cloned();
        if let Some(ev) = found {
            return ev;
        }
        assert!(Instant::now() < deadline, "timed out waiting for a {what} event");
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn send_starts_a_turn_and_reports_events_then_idle() {
    let tmp = tempdir().unwrap();
    std::env::set_var("FREEHAND_HOME", tmp.path().join("home"));
    let (base, requests, server) = serve_one(say("all done"), Duration::ZERO);
    let (h, work) = session(tmp.path(), Some(&base));
    let ctl = Controller::new(&h, &work).unwrap();
    let events = collect(&ctl);

    assert_eq!(ctl.send("hello there", &[], "steer").unwrap(), "started");
    let turn_end = wait_for(&events, "turn_end");
    assert_eq!(turn_end["status"], "replied");
    let idle = wait_for(&events, "idle");
    assert_eq!(idle["state"]["busy"], false);
    ctl.join_worker();
    let _ = server.join();

    let reqs = requests.lock().unwrap();
    assert_eq!(reqs.len(), 1, "exactly one model call");
    let seen: Vec<String> = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| e.get("type").and_then(Value::as_str).map(str::to_string))
        .collect();
    assert!(seen.iter().any(|t| t == "user"), "events: {seen:?}");
    assert!(seen.iter().any(|t| t == "model_call"), "events: {seen:?}");
    assert_eq!(ctl.state()["busy"], false);
    assert_eq!(ctl.state()["title"], "Control test");
    // The turn is in the journal the interface replays.
    let hist = freehand::control::history(&h);
    assert!(hist.iter().any(|e| e["type"] == "user" && e["text"] == "hello there"));
    assert!(hist.iter().any(|e| e["type"] == "assistant" && e["text"] == "all done"));
}

#[test]
fn send_refuses_without_credentials() {
    let tmp = tempdir().unwrap();
    std::env::set_var("FREEHAND_HOME", tmp.path().join("home"));
    std::env::remove_var("OPENAI_API_KEY");
    let (h, work) = session(tmp.path(), None); // default api_base, no login anywhere
    let ctl = Controller::new(&h, &work).unwrap();
    let err = ctl.send("hello", &[], "steer").unwrap_err();
    assert!(
        err.message.contains("Not signed in"),
        "unexpected message: {}",
        err.message
    );
    assert_eq!(ctl.state()["busy"], false);
}

#[test]
fn steer_while_busy_queues_and_unqueue_takes_it_back() {
    let tmp = tempdir().unwrap();
    std::env::set_var("FREEHAND_HOME", tmp.path().join("home"));
    let (base, requests, server) = serve_one(say("first reply"), Duration::from_millis(1500));
    let (h, work) = session(tmp.path(), Some(&base));
    let ctl = Controller::new(&h, &work).unwrap();
    let events = collect(&ctl);

    assert_eq!(ctl.send("first", &[], "steer").unwrap(), "started");
    // The turn is running (the fake API sleeps 1.5s): a steer queues instead of starting.
    assert_eq!(ctl.send("follow up", &[], "steer").unwrap(), "queued");
    let st = ctl.state();
    assert_eq!(st["busy"], true);
    assert_eq!(st["queued"], json!(["follow up"]));
    assert_eq!(st["queued_messages"].as_array().unwrap().len(), 1);

    ctl.unqueue("follow up", "").unwrap();
    assert_eq!(ctl.state()["queued"], json!([]));

    wait_for(&events, "idle");
    ctl.join_worker();
    let _ = server.join();
    assert_eq!(requests.lock().unwrap().len(), 1, "the taken-back message never reached the model");
    let seen: Vec<String> = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| e.get("type").and_then(Value::as_str).map(str::to_string))
        .collect();
    assert!(seen.iter().any(|t| t == "queue_changed"), "events: {seen:?}");
    assert!(seen.iter().any(|t| t == "unqueued"), "events: {seen:?}");
}

#[test]
fn configure_compaction_validates_before_storing() {
    let tmp = tempdir().unwrap();
    std::env::set_var("FREEHAND_HOME", tmp.path().join("home"));
    let (h, work) = session(tmp.path(), None);
    let ctl = Controller::new(&h, &work).unwrap();
    let err = ctl.configure("compaction", json!({"enabled": "yes"})).unwrap_err();
    assert!(
        err.message.contains("compaction.enabled must be true or false"),
        "unexpected message: {}",
        err.message
    );
    ctl.configure("compaction", json!({"enabled": true, "threshold_tokens": 10})).unwrap();
    let cfg: Value = serde_json::from_str(&fs::read_to_string(h.join("config.json")).unwrap()).unwrap();
    assert_eq!(cfg["compaction"], json!({"enabled": true, "threshold_tokens": 10}));
}

#[test]
fn shell_runs_and_reports() {
    let tmp = tempdir().unwrap();
    std::env::set_var("FREEHAND_HOME", tmp.path().join("home"));
    let (h, work) = session(tmp.path(), None);
    let ctl = Controller::new(&h, &work).unwrap();
    let ev = ctl.shell("echo hi from shell", false).unwrap();
    assert_eq!(ev["rc"], 0);
    assert!(ev["output"].as_str().unwrap().contains("hi from shell"));
    assert_eq!(ev["shared"], false);
}

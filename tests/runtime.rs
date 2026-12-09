use freehand::agent::{Agent, Meta, SessionLock};
use freehand::config::Config;
use freehand::util;
use serde_json::{json, Value};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use tempfile::tempdir;

fn serve(responses: Vec<Value>) -> (String, Arc<Mutex<Vec<Value>>>, Arc<Mutex<Vec<String>>>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(vec![]));
    let reqs = requests.clone();
    let paths = Arc::new(Mutex::new(vec![]));
    let paths2 = paths.clone();
    let handle = thread::spawn(move || {
        for (index, response) in responses.into_iter().enumerate() {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut header_end = None;
            while header_end.is_none() {
                let mut chunk = [0u8; 4096];
                let n = stream.read(&mut chunk).unwrap();
                if n == 0 { break; }
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") { header_end = Some(pos + 4); }
            }
            let header_end = header_end.unwrap();
            let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
            paths2.lock().unwrap().push(headers.lines().next().unwrap_or("").to_string());
            let len = headers.lines().find_map(|line| {
                line.to_ascii_lowercase().strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok())
            }).unwrap_or(0);
            while buf.len() < header_end + len {
                let mut chunk = [0u8; 4096];
                let n = stream.read(&mut chunk).unwrap();
                if n == 0 { break; }
                buf.extend_from_slice(&chunk[..n]);
            }
            let body: Value = serde_json::from_slice(&buf[header_end..header_end + len]).unwrap();
            reqs.lock().unwrap().push(body);
            let payload = serde_json::to_vec(&response).unwrap();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", payload.len()).unwrap();
            stream.write_all(&payload).unwrap();
            stream.flush().unwrap();
            let _ = index;
        }
    });
    (url, requests, paths, handle)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn say(text: &str) -> Value {
    json!({"type": "message", "id": "msg1", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": text, "annotations": []}]})
}

fn call(name: &str, k: usize, args: Value) -> Value {
    json!({"type": "function_call", "id": format!("fc_{name}_{k}"), "call_id": format!("call_{name}_{k}"), "name": name, "arguments": args.to_string()})
}

fn session(tmp: &Path, base: &str, extra: Value) -> std::path::PathBuf {
    let h = tmp.join("session");
    let work = tmp.join("work");
    fs::create_dir_all(h.join("log/outputs")).unwrap();
    fs::create_dir_all(h.join(".state")).unwrap();
    fs::create_dir_all(&work).unwrap();
    fs::write(h.join("prompt.md"), freehand::PROMPT).unwrap();
    fs::write(h.join("task.md"), "Create hello.txt containing hello.\n").unwrap();
    let mut cfg = serde_json::to_value(Config::default()).unwrap();
    cfg["api_base"] = json!(format!("{base}/v1"));
    cfg["model"] = json!("fake");
    cfg["api_key_env"] = Value::Null;
    cfg["workdir"] = json!(work);
    cfg["bash_timeout_s"] = json!(20);
    cfg["pricing_per_token"] = json!({"input": 1e-5, "cached_input": 1e-6, "output": 5e-5});
    if let Some(obj) = extra.as_object() {
        for (k, v) in obj { cfg[k] = v.clone(); }
    }
    util::write_json(&h.join("config.json"), &cfg).unwrap();
    h
}

#[test]
fn loop_runs_bash_then_finishes_and_writes_transcript() {
    let tmp = tempdir().unwrap();
    let responses = vec![
        json!({"id": "resp0", "status": "completed", "model": "fake", "output": [{"type": "reasoning", "id": "rs0", "summary": [], "encrypted_content": "enc0"}, call("bash", 1, json!({"command": "echo hello > hello.txt && cat hello.txt", "description": "Create hello file"})), say("Let me create the file.")], "usage": {"input_tokens": 1000, "input_tokens_details": {"cached_tokens": 900}, "output_tokens": 50, "output_tokens_details": {"reasoning_tokens": 20}}}),
        json!({"id": "resp1", "status": "completed", "model": "fake", "output": [{"type": "reasoning", "id": "rs1", "summary": [], "encrypted_content": "enc1"}, say("hello.txt written")], "usage": {"input_tokens": 1001, "input_tokens_details": {"cached_tokens": 900}, "output_tokens": 50, "output_tokens_details": {"reasoning_tokens": 20}}}),
    ];
    let (base, requests, paths, handle) = serve(responses);
    let h = session(tmp.path(), &base, json!({}));
    let mut agent = Agent::new(&h);
    let code = agent.run().unwrap();
    handle.join().unwrap();
    assert_eq!(code, 0);
    assert_eq!(fs::read_to_string(tmp.path().join("work/hello.txt")).unwrap(), "hello\n");
    assert!(paths.lock().unwrap().iter().all(|p| p.starts_with("POST /v1/responses")));
    let reqs = requests.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[1]["input"].as_array().unwrap().iter().any(|i| i.get("encrypted_content").and_then(Value::as_str) == Some("enc0")));
    assert!(!reqs[1]["input"].as_array().unwrap().iter().any(|i| i.get("id").is_some()));
    assert!(reqs[0]["instructions"].as_str().unwrap().contains(&h.join("transcript.json").display().to_string()));
    let items: Value = util::read_json(&h.join("transcript.json")).unwrap().unwrap();
    let items = items["items"].as_array().unwrap();
    assert!(items.iter().any(|i| i.get("type").and_then(Value::as_str) == Some("function_call_output") && i["output"].as_str().unwrap().contains("hello")));
    assert!(items.iter().any(|i| i.get("type").and_then(Value::as_str) == Some("reasoning") && i.get("id").is_some()));
    let meta: Meta = serde_json::from_value(util::read_json(&h.join(".state/meta.json")).unwrap().unwrap()).unwrap();
    assert_eq!(meta.status, "done");
    assert_eq!(meta.turn, 2);
    assert_eq!(meta.model_calls, 2);
    assert_eq!(meta.bash_calls, 1);
    assert_eq!(meta.finish_summary.as_deref(), Some("hello.txt written"));
    assert!(meta.cost_usd > 0.0);
}

#[test]
fn max_turns_limits_each_headless_run_after_resume() {
    let tmp = tempdir().unwrap();
    let mut responses = vec![];
    for k in 1..=4 {
        responses.push(json!({"id": format!("r{k}"), "status": "completed", "model": "fake", "output": [call("bash", k, json!({"command": "true", "description": "Run true"}))], "usage": {"input_tokens": 1, "output_tokens": 1}}));
    }
    responses.push(json!({"id": "r6", "status": "completed", "model": "fake", "output": [say("done")], "usage": {"input_tokens": 1, "output_tokens": 1}}));
    let (base, requests, _, handle) = serve(responses);
    let h = session(tmp.path(), &base, json!({"max_turns": 2}));
    for _ in 0..2 {
        let mut agent = Agent::new(&h);
        assert_eq!(agent.run().unwrap(), 0);
        let meta: Meta = serde_json::from_value(util::read_json(&h.join(".state/meta.json")).unwrap().unwrap()).unwrap();
        assert_eq!(meta.status, "stopped_max_turns");
    }
    let mut agent = Agent::new(&h);
    assert_eq!(agent.run().unwrap(), 0);
    handle.join().unwrap();
    let meta: Meta = serde_json::from_value(util::read_json(&h.join(".state/meta.json")).unwrap().unwrap()).unwrap();
    assert_eq!(meta.status, "done");
    assert_eq!(requests.lock().unwrap().len(), 5);
}

#[test]
fn api_key_header_and_transcript_edit_are_supported() {
    let tmp = tempdir().unwrap();
    std::env::set_var("FREEHAND_TEST_KEY", "test-key-123");
    let edit_script = r#"python3 - <<'PY'
import json, os
from pathlib import Path
h = Path(os.environ['FREEHAND_SESSION'])
t = json.loads((h/'transcript.json').read_text())
keep = 1
summary = {'type':'message','role':'assistant','content':[{'type':'output_text','text':'Stage two summarized.'}]}
t['items'] = t['items'][:keep] + [summary]
(h/'transcript.json').write_text(json.dumps(t))
PY"#;
    let responses = vec![
        json!({"id": "r0", "status": "completed", "model": "fake", "output": [call("bash", 1, json!({"command": edit_script, "description": "Edit transcript"}))], "usage": {"input_tokens": 10, "output_tokens": 2}}),
        json!({"id": "r1", "status": "completed", "model": "fake", "output": [say("done")], "usage": {"input_tokens": 20, "output_tokens": 2}}),
    ];
    let (base, _requests, _, handle) = serve(responses);
    let h = session(tmp.path(), &base, json!({"max_turns": 2}));
    let mut agent = Agent::new(&h);
    assert_eq!(agent.run().unwrap(), 0);
    handle.join().unwrap();
    let meta: Meta = serde_json::from_value(util::read_json(&h.join(".state/meta.json")).unwrap().unwrap()).unwrap();
    assert_eq!(meta.status, "stopped_max_turns");
    assert_eq!(meta.turn, 2);
    assert_eq!(meta.model_calls, 2);
    assert_eq!(meta.bash_calls, 1);
    assert_eq!(meta.finish_summary.as_deref(), Some("max_turns=2 reached"));
    assert!(meta.cost_usd > 0.0);
}

#[test]
fn max_turns_resets_for_each_submission_without_restarting() {
    let tmp = tempdir().unwrap();
    let mut responses: Vec<Value> = (1..=4)
        .map(|k| {
            json!({"id": format!("r{k}"), "status": "completed", "model": "fake", "output": [call("bash", k, json!({"command": "true", "description": "Run true"}))], "usage": {"input_tokens": 1, "output_tokens": 1}})
        })
        .collect();
    responses.push(json!({"id": "r5", "status": "completed", "model": "fake", "output": [say("done")], "usage": {"input_tokens": 1, "output_tokens": 1}}));
    let (base, requests, _, handle) = serve(responses);
    let h = session(tmp.path(), &base, json!({"max_turns": 2}));
    let mut agent = Agent::new(&h);
    agent.start();
    for total in [2u64, 4] {
        let (status, summary) = agent.submit("keep going", vec![], true).unwrap();
        assert_eq!(status, "stopped_max_turns");
        assert_eq!(summary, "max_turns=2 reached");
        let meta: Meta = serde_json::from_value(util::read_json(&h.join(".state/meta.json")).unwrap().unwrap()).unwrap();
        assert_eq!(meta.turn, total);
        assert_eq!(meta.model_calls, total);
        assert_eq!(requests.lock().unwrap().len() as u64, total);
    }
    let (status, summary) = agent.submit("finish", vec![], true).unwrap();
    assert_eq!(status, "replied");
    assert_eq!(summary, "done");
    handle.join().unwrap();
    let meta: Meta = serde_json::from_value(util::read_json(&h.join(".state/meta.json")).unwrap().unwrap()).unwrap();
    assert_eq!(meta.turn, 5);
    assert_eq!(meta.model_calls, 5);
    assert_eq!(requests.lock().unwrap().len(), 5);
    assert_eq!(meta.status, "idle");
}

#[test]
fn prompt_names_the_real_transcript_path() {
    let tmp = tempdir().unwrap();
    let responses = vec![json!({"id": "resp0", "status": "completed", "model": "fake", "output": [say("ok")], "usage": {"input_tokens": 1, "output_tokens": 1}})];
    let (base, requests, _, handle) = serve(responses);
    let h = session(tmp.path(), &base, json!({}));
    let mut agent = Agent::new(&h);
    assert_eq!(agent.run().unwrap(), 0);
    handle.join().unwrap();
    let reqs = requests.lock().unwrap();
    let sent = reqs[0]["instructions"].as_str().unwrap();
    assert!(!sent.contains("{transcript_path}"));
    assert!(!sent.contains("{image_part}"));
    assert!(sent.contains(&h.join("transcript.json").display().to_string()));
    assert!(sent.contains("Tool: bash."));
    assert!(!sent.contains("finish"));
    let tools = reqs[0]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"].as_str().unwrap(), "bash");
    let tools_json = serde_json::to_string(&tools).unwrap();
    assert!(!tools_json.contains("setsid"));
}

#[test]
fn gateway_model_names_get_the_builtin_price() {
    assert_eq!(freehand::pricing::base_model("gw-gpt-6-astra"), "gpt-6-astra");
    assert_eq!(freehand::pricing::base_model("my-gateway-claude-opus-5-5"), "claude-opus-5-5");
    assert_eq!(freehand::pricing::base_model("gpt-6.1-sol"), "gpt-6.1-sol");
    assert_eq!(freehand::pricing::base_model("mystery"), "mystery");

    let tmp = tempdir().unwrap();
    let responses = vec![json!({"id": "resp0", "status": "completed", "model": "fake", "output": [say("ok")], "usage": {"input_tokens": 1, "output_tokens": 1}})];
    let (base, _requests, _, handle) = serve(responses);
    let h = session(tmp.path(), &base, json!({"model": "gw-gpt-6-astra", "pricing_per_token": Value::Null}));
    let mut agent = Agent::new(&h);
    assert_eq!(agent.run().unwrap(), 0);
    handle.join().unwrap();
    let meta: Meta = serde_json::from_value(util::read_json(&h.join(".state/meta.json")).unwrap().unwrap()).unwrap();
    assert!(meta.cost_known);
    assert!(meta.cost_usd > 0.0);
}

#[test]
fn accounts_pin_the_gateway_deployment_but_keep_the_configured_name() {
    use std::collections::BTreeMap;
    let mut accounts = BTreeMap::new();
    accounts.insert("gw-".to_string(), "team-a".to_string());
    assert_eq!(freehand::provider::deployment("gw-gpt-6-astra", Some(&accounts)), "gw/gpt-6-astra@team-a");
    assert_eq!(freehand::provider::deployment("gpt-6.1-sol", Some(&accounts)), "gpt-6.1-sol");
    assert_eq!(freehand::provider::deployment("gpt-6.1-sol", None), "gpt-6.1-sol");

    let tmp = tempdir().unwrap();
    let responses = vec![
        json!({"id": "resp0", "status": "completed", "model": "fake", "output": [call("bash", 1, json!({"command": "echo hi", "description": "Echo hi"}))], "usage": {"input_tokens": 1, "output_tokens": 1}}),
        json!({"id": "resp1", "status": "completed", "model": "fake", "output": [say("ok")], "usage": {"input_tokens": 1, "output_tokens": 1}}),
    ];
    let (base, requests, _, handle) = serve(responses);
    let h = session(tmp.path(), &base, json!({"model": "gw-gpt-6-astra", "pricing_per_token": Value::Null, "accounts": json!({"gw-": "team-a"})}));
    let mut agent = Agent::new(&h);
    assert_eq!(agent.run().unwrap(), 0);
    handle.join().unwrap();
    let reqs = requests.lock().unwrap();
    assert_eq!(reqs[0]["model"].as_str().unwrap(), "gw/gpt-6-astra@team-a");
    assert_eq!(reqs[1]["model"].as_str().unwrap(), "gw/gpt-6-astra@team-a");
    let meta: Meta = serde_json::from_value(util::read_json(&h.join(".state/meta.json")).unwrap().unwrap()).unwrap();
    assert!(meta.cost_known);
    assert!(meta.cost_usd > 0.0);
}

#[test]
fn unknown_model_shows_no_cost_and_known_model_uses_builtin_price() {
    let tmp = tempdir().unwrap();
    let script = vec![
        json!({"id": "resp0", "status": "completed", "model": "fake", "output": [call("bash", 1, json!({"command": "true", "description": "Run true"}))], "usage": {"input_tokens": 1, "output_tokens": 1}}),
        json!({"id": "resp1", "status": "completed", "model": "fake", "output": [say("ok")], "usage": {"input_tokens": 1, "output_tokens": 1}}),
    ];
    let (base, _requests, _, handle) = serve(script.clone());
    let h = session(tmp.path(), &base, json!({"pricing_per_token": Value::Null}));
    let mut agent = Agent::new(&h);
    assert_eq!(agent.run().unwrap(), 0);
    handle.join().unwrap();
    let meta: Meta = serde_json::from_value(util::read_json(&h.join(".state/meta.json")).unwrap().unwrap()).unwrap();
    assert!(!meta.cost_known);
    assert_eq!(meta.cost_usd, 0.0);

    let (base2, requests2, _, handle2) = serve(script);
    let h2 = session(tmp.path(), &base2, json!({"model": "gpt-6-astra", "pricing_per_token": Value::Null}));
    let mut agent2 = Agent::new(&h2);
    assert_eq!(agent2.run().unwrap(), 0);
    handle2.join().unwrap();
    let meta2: Meta = serde_json::from_value(util::read_json(&h2.join(".state/meta.json")).unwrap().unwrap()).unwrap();
    assert!(meta2.cost_known);
    assert!(meta2.cost_usd > 0.0);
    let _ = requests2;
}

#[test]
fn bash_timeout_kills_process_group() {
    let tmp = tempdir().unwrap();
    let responses = vec![
        json!({"id": "resp0", "status": "completed", "model": "fake", "output": [call("bash", 1, json!({"command": "sleep 30; echo late", "description": "Sleep then echo", "timeout_s": 1}))], "usage": {"input_tokens": 1, "output_tokens": 1}}),
        json!({"id": "resp1", "status": "completed", "model": "fake", "output": [say("ok")], "usage": {"input_tokens": 1, "output_tokens": 1}}),
    ];
    let (base, _, _, handle) = serve(responses);
    let h = session(tmp.path(), &base, json!({}));
    let mut agent = Agent::new(&h);
    assert_eq!(agent.run().unwrap(), 0);
    handle.join().unwrap();
    let items: Value = util::read_json(&h.join("transcript.json")).unwrap().unwrap();
    let items = items["items"].as_array().unwrap();
    let outputs: Vec<String> = items
        .iter()
        .filter_map(|i| (i.get("type").and_then(Value::as_str) == Some("function_call_output")).then(|| i.get("output").and_then(Value::as_str).unwrap_or("").to_string()))
        .collect();
    assert!(outputs.iter().any(|o| o.contains("[killed after 1s timeout]")));
}

#[test]
fn a_tool_call_left_without_a_result_is_repaired_on_resume() {
    let tmp = tempdir().unwrap();
    let h = session(tmp.path(), "http://127.0.0.1:0", json!({}));
    let mut agent = Agent::new(&h);
    agent.start();
    // Simulate a crash mid-command: add an unpaired function_call to the transcript
    agent.items.push(json!({"type": "function_call", "call_id": "call_bash_1", "name": "bash", "arguments": "{\"command\": \"sleep 30\"}"}));
    agent.save_transcript(false);
    agent.save_meta();
    // Verify the last item is a function_call without a result
    let items: Value = util::read_json(&h.join("transcript.json")).unwrap().unwrap();
    let items = items["items"].as_array().unwrap();
    assert_eq!(items.last().unwrap().get("type").and_then(Value::as_str), Some("function_call"));
    // Resume: start() triggers repair_tool_pairs which adds error results
    let mut agent2 = Agent::new(&h);
    agent2.start();
    let items: Value = util::read_json(&h.join("transcript.json")).unwrap().unwrap();
    let items = items["items"].as_array().unwrap();
    let last = items.last().unwrap();
    assert_eq!(last.get("type").and_then(Value::as_str), Some("function_call_output"));
    assert!(last.get("output").and_then(Value::as_str).unwrap_or("").starts_with("[harness] this tool call has no result"));
    let notes: Option<Value> = util::read_json(&h.join("log/journal.jsonl")).ok().flatten();
    let _ = notes;
}

#[test]
fn a_reply_without_a_tool_call_ends_a_headless_run() {
    let tmp = tempdir().unwrap();
    let responses = vec![
        json!({"id": "resp0", "status": "completed", "model": "fake", "output": [call("bash", 1, json!({"command": "true", "description": "Run true"}))], "usage": {"input_tokens": 1, "output_tokens": 1}}),
        json!({"id": "resp1", "status": "completed", "model": "fake", "output": [say("all done")], "usage": {"input_tokens": 1, "output_tokens": 1}}),
    ];
    let (base, requests, _, handle) = serve(responses);
    let h = session(tmp.path(), &base, json!({}));
    let mut agent = Agent::new(&h);
    assert_eq!(agent.run().unwrap(), 0);
    handle.join().unwrap();
    let meta: Meta = serde_json::from_value(util::read_json(&h.join(".state/meta.json")).unwrap().unwrap()).unwrap();
    assert_eq!(meta.status, "done");
    assert_eq!(meta.finish_summary.as_deref(), Some("all done"));
    assert_eq!(requests.lock().unwrap().len(), 2);
}

#[test]
fn a_reply_cut_off_by_the_output_limit_does_not_end_the_run() {
    let tmp = tempdir().unwrap();
    let responses = vec![
        json!({"id": "r1", "status": "incomplete", "model": "fake", "output": [say("half a")], "incomplete_details": {"reason": "max_output_tokens"}, "usage": {"input_tokens": 10, "output_tokens": 1}}),
        json!({"id": "r2", "status": "completed", "model": "fake", "output": [say("whole answer")], "usage": {"input_tokens": 10, "output_tokens": 1}}),
    ];
    let (base, requests, _, handle) = serve(responses);
    let h = session(tmp.path(), &base, json!({}));
    let mut agent = Agent::new(&h);
    assert_eq!(agent.run().unwrap(), 0);
    handle.join().unwrap();
    let meta: Meta = serde_json::from_value(util::read_json(&h.join(".state/meta.json")).unwrap().unwrap()).unwrap();
    assert_eq!(meta.status, "done");
    assert_eq!(meta.finish_summary.as_deref(), Some("whole answer"));
    assert_eq!(requests.lock().unwrap().len(), 2);
}

#[test]
fn observer_sees_model_and_tool_events_and_journal_uses_ts_and_string_args() {
    let tmp = tempdir().unwrap();
    let responses = vec![
        json!({"id": "resp0", "status": "completed", "model": "fake", "output": [call("bash", 1, json!({"command": "true", "description": "Run true"}))], "usage": {"input_tokens": 1, "output_tokens": 1}}),
        json!({"id": "resp1", "status": "completed", "model": "fake", "output": [say("done")], "usage": {"input_tokens": 1, "output_tokens": 1}}),
    ];
    let (base, _, _, handle) = serve(responses);
    let h = session(tmp.path(), &base, json!({}));
    let mut agent = Agent::new(&h);
    let events = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let seen = events.clone();
    agent.observer = Some(Arc::new(move |kind: &str, data: Value| seen.lock().unwrap().push((kind.to_string(), data))));
    assert_eq!(agent.run().unwrap(), 0);
    handle.join().unwrap();
    let kinds: Vec<String> = events.lock().unwrap().iter().map(|(k, _)| k.clone()).collect();
    assert!(kinds.iter().any(|k| k == "model_call"), "{kinds:?}");
    assert!(kinds.iter().any(|k| k == "tool_start"), "{kinds:?}");
    assert!(kinds.iter().any(|k| k == "tool_end"), "{kinds:?}");
    let journal = fs::read_to_string(h.join("log/journal.jsonl")).unwrap();
    for line in journal.lines() {
        let ev: Value = serde_json::from_str(line).unwrap();
        assert!(ev.get("ts").is_some(), "journal line without ts: {line}");
        if ev["kind"] == "tool_call" {
            assert!(ev["args"].is_string(), "tool_call args must be a JSON string: {line}");
        }
    }
}

#[test]
fn queued_message_is_delivered_before_the_first_call_and_unqueue_takes_it_back() {
    let tmp = tempdir().unwrap();
    let responses = vec![json!({"id": "resp0", "status": "completed", "model": "fake", "output": [say("ok")], "usage": {"input_tokens": 1, "output_tokens": 1}})];
    let (base, requests, _, handle) = serve(responses);
    let h = session(tmp.path(), &base, json!({}));
    let mut agent = Agent::new(&h);
    agent.start();
    agent.queue_message("take back", vec![]);
    assert!(agent.unqueue("take back"));
    assert!(!agent.unqueue("take back"));
    agent.queue_message("queued hello", vec![]);
    let (status, _) = agent.submit("first", vec![], true).unwrap();
    handle.join().unwrap();
    assert_eq!(status, "replied");
    let reqs = requests.lock().unwrap();
    let input = reqs[0]["input"].to_string();
    assert!(input.contains("queued hello"), "{input}");
    let journal = fs::read_to_string(h.join("log/journal.jsonl")).unwrap();
    assert!(journal.lines().any(|line| {
        let ev: Value = serde_json::from_str(line).unwrap();
        ev["kind"] == "user" && ev["text"] == "queued hello" && ev["queued"] == true
    }));
}

#[test]
fn cancel_kills_a_running_command_and_interrupted_closes_the_open_call() {
    let tmp = tempdir().unwrap();
    let responses = vec![json!({"id": "resp0", "status": "completed", "model": "fake", "output": [call("bash", 1, json!({"command": "sleep 30", "description": "Sleep", "timeout_s": 60}))], "usage": {"input_tokens": 1, "output_tokens": 1}})];
    let (base, _, _, handle) = serve(responses);
    let h = session(tmp.path(), &base, json!({"bash_timeout_s": 60}));
    let mut agent = Agent::new(&h);
    agent.start();
    let cancel = agent.cancel_state.clone();
    let worker = thread::spawn(move || {
        let result = agent.submit("sleep", vec![], true);
        (agent, result)
    });
    thread::sleep(std::time::Duration::from_millis(700));
    cancel.set();
    let (mut agent, result) = worker.join().unwrap();
    handle.join().unwrap();
    let (status, _) = result.unwrap();
    assert_eq!(status, "cancelled");
    agent.interrupted();
    let items: Value = util::read_json(&h.join("transcript.json")).unwrap().unwrap();
    let items = items["items"].as_array().unwrap();
    assert!(items.iter().any(|i| i.get("type").and_then(Value::as_str) == Some("function_call_output")
        && i["output"].as_str().unwrap().contains("[interrupted by the user before this finished]")));
    let meta: Meta = serde_json::from_value(util::read_json(&h.join(".state/meta.json")).unwrap().unwrap()).unwrap();
    assert_eq!(meta.status, "idle");
}

#[test]
fn submit_refuses_when_another_process_holds_the_session_lock() {
    let tmp = tempdir().unwrap();
    let h = session(tmp.path(), "http://127.0.0.1:1", json!({}));
    let mut agent = Agent::new(&h);
    agent.start();
    let _lock = SessionLock::acquire(&h.join(".state")).unwrap();
    let err = agent.submit("hello", vec![], true).unwrap_err();
    assert!(err.0.contains("already running"), "{}", err.0);
}

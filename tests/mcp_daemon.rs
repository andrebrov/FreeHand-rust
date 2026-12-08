//! Persistent MCP daemon: serve_daemon + PersistentClient over a real stdio server fixture.
#![cfg(unix)]

use freehand::mcp::{serve_daemon, socket_path, sock_call, PersistentClient};
use serde_json::{json, Value};

const SERVER_PY: &str = r#"
import sys, json
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    if "id" not in msg:
        continue
    m = msg.get("method")
    if m == "initialize":
        r = {"protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": {"name": "t", "version": "0"}}
        out = {"jsonrpc": "2.0", "id": msg["id"], "result": r}
    elif m == "tools/list":
        r = {"tools": [{"name": "echo", "description": "echoes", "inputSchema": {"type": "object"}}]}
        out = {"jsonrpc": "2.0", "id": msg["id"], "result": r}
    elif m == "tools/call":
        text = (msg.get("params") or {}).get("arguments", {}).get("text", "")
        r = {"content": [{"type": "text", "text": f"echo: {text}"}]}
        out = {"jsonrpc": "2.0", "id": msg["id"], "result": r}
    else:
        out = {"jsonrpc": "2.0", "id": msg["id"], "error": {"code": -32601, "message": "nope"}}
    sys.stdout.write(json.dumps(out) + "\n")
    sys.stdout.flush()
"#;

#[test]
fn persistent_daemon_serves_tools_calls_and_stops() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("srv.py");
    std::fs::write(&script, SERVER_PY).unwrap();
    let home = dir.path().join("fh");
    std::env::set_var("FREEHAND_HOME", &home);

    let spec = json!({"command": "python3", "args": [script.to_string_lossy()]});
    let sock = socket_path("testd", &spec);
    assert!(sock.to_string_lossy().ends_with(".sock"));
    assert!(sock.starts_with(&home), "socket under FREEHAND_HOME: {sock:?}");
    assert_eq!(socket_path("testd", &spec), sock, "stable for the same spec");
    let other: Value = json!({"command": "python3", "args": ["different.py"]});
    assert_ne!(socket_path("testd", &other), sock, "changes with the command");

    let spec_t = spec.clone();
    let daemon = std::thread::spawn(move || serve_daemon("testd", &spec_t, 30.0));

    // The daemon thread is already serving, so ensure() finds it by ping instead of spawning.
    let mut pc = PersistentClient::new("testd", &spec, Some(10.0));
    pc.ensure().expect("daemon reachable");

    let tools = pc.tools().expect("tools");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "echo");

    let result = pc.call("echo", &json!({"text": "hi"})).expect("call");
    assert_eq!(result["content"][0]["text"], "echo: hi");

    let err = sock_call(&sock, &json!({"op": "bogus"}), 5.0).unwrap_err();
    assert!(err.to_string().contains("unknown op 'bogus'"), "got: {err}");

    let reply = sock_call(&sock, &json!({"op": "stop"}), 5.0).expect("stop answered");
    assert_eq!(reply["ok"], true);
    assert_eq!(daemon.join().expect("daemon thread"), 0);
    assert!(!sock.exists(), "socket unlinked after stop");
}

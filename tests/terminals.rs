//! Integrated PTY terminals (`terminals.py` port) against the real `terminal_child` helper.

use freehand::terminals::{Terminal, INPUT_MAX};
use std::time::{Duration, Instant};

fn set_helper() {
    std::env::set_var("FREEHAND_TERMINAL_CHILD", env!("CARGO_BIN_EXE_terminal_child"));
    std::env::set_var("SHELL", "/bin/sh");
}

fn wait_for_output(term: &Terminal, needle: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let out = term.read(0)["output"].as_str().unwrap_or("").to_string();
        if out.contains(needle) || Instant::now() >= deadline {
            return out;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn echo_round_trip_cursor_and_exit() {
    set_helper();
    let tmp = tempfile::tempdir().unwrap();
    assert!(std::path::Path::new(env!("CARGO_BIN_EXE_terminal_child")).exists());
    let term = Terminal::new(tmp.path(), "owner-1").unwrap();
    assert!(term.is_running());
    assert_eq!(term.read(0)["owner"], "owner-1");
    term.write("echo hello-$((6*7))\r").unwrap();
    let out = wait_for_output(&term, "hello-42", Duration::from_secs(10));
    assert!(out.contains("hello-42"), "{out:?}");
    let cursor = term.read(0)["cursor"].as_u64().unwrap();
    assert!(cursor > 0);
    let again = term.read(cursor as i64);
    assert_eq!(again["output"], "");
    assert_eq!(again["reset"], false);
    term.resize(10, 40);
    assert_eq!(
        term.write(&"x".repeat(INPUT_MAX + 1)).unwrap_err(),
        "Terminal input is limited to 64 KB."
    );
    term.write("exit\r").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while term.is_running() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!term.is_running());
    assert_eq!(term.read(0)["exit"], 0);
    assert_eq!(
        term.write("more\r").unwrap_err(),
        "This terminal has exited. Start a new terminal."
    );
    term.close();
}

#[test]
fn close_kills_a_running_shell() {
    set_helper();
    let tmp = tempfile::tempdir().unwrap();
    let term = Terminal::new(tmp.path(), "owner-2").unwrap();
    term.write("sleep 60\r").unwrap();
    let _ = wait_for_output(&term, "sleep 60", Duration::from_secs(5));
    let started = Instant::now();
    term.close();
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    assert!(!term.is_running());
}

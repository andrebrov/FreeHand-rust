//! User-operated PTYs behind the web workbench's integrated terminals.
//!
//! Port of upstream `terminals.py`: an openpty pair, the `terminal_child` shim (which takes the slave as
//! controlling terminal and execs the shell with `-i`) in its own session, a reader thread accumulating
//! output (1M-char ring with an absolute offset), and writes with a 2s deadline. They do not send commands
//! or output to the agent.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const OUTPUT_MAX: usize = 1_000_000;
pub const INPUT_MAX: usize = 65_536;

struct Inner {
    output: String,
    offset: usize,
    exit: Option<i32>,
    name: String,
}

pub struct Terminal {
    id: String,
    owner: String,
    cwd: String,
    started: f64,
    inner: Arc<Mutex<Inner>>,
    #[cfg(unix)]
    child: Arc<Mutex<Option<std::process::Child>>>,
    #[cfg(unix)]
    pid: u32,
    #[cfg(unix)]
    fd: Arc<Mutex<i32>>,
}

#[cfg(unix)]
fn exit_code(status: &std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status.code().unwrap_or_else(|| -status.signal().unwrap_or(0))
}

#[cfg(unix)]
fn kill_group(pid: u32, signal: i32) {
    unsafe {
        libc::killpg(pid as libc::pid_t, signal);
    }
}

#[cfg(unix)]
fn poll_fd(fd: i32, events: i16, timeout_ms: i32) -> i16 {
    let mut pfd = libc::pollfd { fd, events, revents: 0 };
    loop {
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc >= 0 {
            return pfd.revents;
        }
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return 0;
        }
    }
}

/// The `terminal_child` helper binary: `$FREEHAND_TERMINAL_CHILD`, else next to this executable (or one
/// directory up, for a test binary under `target/debug/deps/`).
#[cfg(unix)]
fn helper_path() -> PathBuf {
    if let Ok(p) = std::env::var("FREEHAND_TERMINAL_CHILD") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("terminal_child");
            if sibling.exists() {
                return sibling;
            }
            if let Some(grandparent) = dir.parent() {
                let up = grandparent.join("terminal_child");
                if up.exists() {
                    return up;
                }
            }
        }
    }
    PathBuf::from("terminal_child")
}

#[cfg(unix)]
fn decode_push(pending: &mut Vec<u8>, chunk: &[u8]) -> String {
    pending.extend_from_slice(chunk);
    match std::str::from_utf8(pending) {
        Ok(_) => {
            let out = String::from_utf8_lossy(pending).into_owned();
            pending.clear();
            out
        }
        Err(e) => {
            if e.error_len().is_none() {
                let valid = e.valid_up_to();
                let out = String::from_utf8_lossy(&pending[..valid]).into_owned();
                pending.drain(..valid);
                out
            } else {
                let out = String::from_utf8_lossy(pending).into_owned();
                pending.clear();
                out
            }
        }
    }
}

impl Terminal {
    pub fn new(cwd: &Path, owner: &str) -> Result<Terminal, String> {
        #[cfg(not(unix))]
        {
            let _ = (cwd, owner);
            Err("Integrated terminals currently require macOS or Linux.".to_string())
        }
        #[cfg(unix)]
        Self::new_unix(cwd, owner)
    }

    #[cfg(unix)]
    fn new_unix(cwd: &Path, owner: &str) -> Result<Terminal, String> {
        use std::os::unix::io::FromRawFd;
        use std::os::unix::process::CommandExt;

        let mut master: libc::c_int = -1;
        let mut slave: libc::c_int = -1;
        let winsize = libc::winsize {
            ws_row: 30,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &winsize as *const libc::winsize as *mut libc::winsize,
            )
        };
        if rc != 0 {
            return Err(format!(
                "could not open a pty: {}",
                std::io::Error::last_os_error()
            ));
        }
        let cleanup = |master: i32, slave: i32| {
            unsafe {
                libc::close(master);
                libc::close(slave);
            }
        };
        // Nonblocking master, like upstream's set_blocking(False).
        let flags = unsafe { libc::fcntl(master, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            let err = format!("could not configure the pty: {}", std::io::Error::last_os_error());
            cleanup(master, slave);
            return Err(err);
        }
        let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/bash".into());
        let helper = helper_path();
        // From here the File owns the slave fd; error paths drop it and close only the master.
        let slave_file = unsafe { std::fs::File::from_raw_fd(slave) };
        let mut cmd = std::process::Command::new(&helper);
        cmd.arg(&shell)
            .current_dir(cwd)
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor");
        let mut stdio = Vec::new();
        for _ in 0..3 {
            match slave_file.try_clone() {
                Ok(f) => stdio.push(std::process::Stdio::from(f)),
                Err(e) => {
                    drop(slave_file);
                    unsafe { libc::close(master) };
                    return Err(format!("could not open the pty slave: {e}"));
                }
            }
        }
        let mut stdio = stdio.into_iter();
        cmd.stdin(stdio.next().unwrap())
            .stdout(stdio.next().unwrap())
            .stderr(stdio.next().unwrap());
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                drop(slave_file);
                unsafe { libc::close(master) };
                return Err(format!("could not start the terminal shell: {e}"));
            }
        };
        drop(slave_file);
        let pid = child.id();
        let inner = Arc::new(Mutex::new(Inner {
            output: String::new(),
            offset: 0,
            exit: None,
            name: String::new(),
        }));
        let child = Arc::new(Mutex::new(Some(child)));
        let fd = Arc::new(Mutex::new(master));
        let terminal = Terminal {
            id: uuid::Uuid::new_v4().simple().to_string(),
            owner: owner.to_string(),
            cwd: cwd.display().to_string(),
            started: crate::util::now(),
            inner: inner.clone(),
            child: child.clone(),
            pid,
            fd: fd.clone(),
        };
        let reader_inner = inner.clone();
        let reader_child = child.clone();
        let reader_fd = fd.clone();
        std::thread::Builder::new()
            .name("freehand-terminal".into())
            .spawn(move || {
                let mut pending: Vec<u8> = Vec::new();
                let mut buf = vec![0u8; 16384];
                'read_loop: loop {
                    let mut pfd = libc::pollfd { fd: master, events: libc::POLLIN, revents: 0 };
                    let rc = unsafe { libc::poll(&mut pfd, 1, -1) };
                    if rc < 0 {
                        if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                            continue;
                        }
                        break;
                    }
                    if rc == 0 {
                        continue;
                    }
                    let n = unsafe {
                        libc::read(
                            master,
                            buf.as_mut_ptr() as *mut libc::c_void,
                            buf.len(),
                        )
                    };
                    if n > 0 {
                        let text = decode_push(&mut pending, &buf[..n as usize]);
                        if !text.is_empty() {
                            let mut guard = reader_inner.lock().unwrap();
                            guard.output.push_str(&text);
                            if guard.output.len() > OUTPUT_MAX {
                                let len_chars = guard.output.chars().count();
                                if len_chars > OUTPUT_MAX {
                                    let cut = len_chars - OUTPUT_MAX;
                                    let byte_idx = guard
                                        .output
                                        .char_indices()
                                        .nth(cut)
                                        .map(|(i, _)| i)
                                        .unwrap_or_else(|| guard.output.len());
                                    guard.output.drain(..byte_idx);
                                    guard.offset += cut;
                                }
                            }
                        }
                    } else if n == 0 {
                        break;
                    } else {
                        match std::io::Error::last_os_error().raw_os_error() {
                            Some(libc::EINTR) | Some(libc::EAGAIN) => continue,
                            _ => break 'read_loop,
                        }
                    }
                }
                // Reap the shell (whoever takes the Child waits it).
                loop {
                    let mut guard = reader_child.lock().unwrap();
                    match guard.as_mut() {
                        None => break,
                        Some(child) => match child.try_wait() {
                            Ok(Some(status)) => {
                                let code = exit_code(&status);
                                *guard = None;
                                drop(guard);
                                reader_inner.lock().unwrap().exit = Some(code);
                                break;
                            }
                            Ok(None) => {
                                drop(guard);
                                std::thread::sleep(Duration::from_millis(20));
                            }
                            Err(_) => {
                                *guard = None;
                                break;
                            }
                        },
                    }
                }
                unsafe { libc::close(master) };
                *reader_fd.lock().unwrap() = -1;
            })
            .map_err(|e| format!("could not start the terminal reader: {e}"))?;
        Ok(terminal)
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    pub fn set_name(&self, name: String) {
        self.inner.lock().unwrap().name = name;
    }

    /// The shell's exit code (negative for a signal), if it has exited and been reaped.
    pub fn poll_exit(&self) -> Option<i32> {
        {
            let exit = self.inner.lock().unwrap().exit;
            if exit.is_some() {
                return exit;
            }
        }
        #[cfg(unix)]
        {
            let status = {
                let mut guard = self.child.lock().unwrap();
                match guard.as_mut() {
                    Some(child) => match child.try_wait() {
                        Ok(Some(status)) => {
                            *guard = None;
                            Some(exit_code(&status))
                        }
                        _ => None,
                    },
                    None => None,
                }
            };
            if let Some(code) = status {
                self.inner.lock().unwrap().exit = Some(code);
            }
        }
        self.inner.lock().unwrap().exit
    }

    pub fn is_running(&self) -> bool {
        self.poll_exit().is_none()
    }

    pub fn read(&self, after: i64) -> Value {
        let exit = self.poll_exit();
        let guard = self.inner.lock().unwrap();
        let offset = guard.offset as i64;
        let start = (after - offset).max(0) as usize;
        let output: String = guard.output.chars().skip(start).collect();
        let cursor = guard.offset + guard.output.chars().count();
        json!({
            "id": self.id,
            "cwd": self.cwd,
            "owner": self.owner,
            "started": self.started,
            "name": guard.name,
            "output": output,
            "reset": after < offset,
            "cursor": cursor,
            "exit": exit,
        })
    }

    pub fn write(&self, text: &str) -> Result<(), String> {
        if self.poll_exit().is_some() {
            return Err("This terminal has exited. Start a new terminal.".to_string());
        }
        let bytes = text.as_bytes();
        if bytes.len() > INPUT_MAX {
            return Err("Terminal input is limited to 64 KB.".to_string());
        }
        #[cfg(unix)]
        {
            let fd = *self.fd.lock().unwrap();
            if fd < 0 {
                return Err("This terminal has closed.".to_string());
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut written = 0usize;
            while written < bytes.len() {
                if Instant::now() >= deadline {
                    return Err(
                        "Terminal input is blocked; only part of the paste may have been accepted."
                            .to_string(),
                    );
                }
                let n = unsafe {
                    libc::write(
                        fd,
                        bytes[written..].as_ptr() as *const libc::c_void,
                        bytes.len() - written,
                    )
                };
                if n > 0 {
                    written += n as usize;
                } else if n < 0 {
                    match std::io::Error::last_os_error().raw_os_error() {
                        Some(libc::EINTR) => continue,
                        Some(libc::EAGAIN) => {
                            poll_fd(fd, libc::POLLOUT, 100);
                        }
                        _ => return Err("This terminal has closed.".to_string()),
                    }
                }
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let _ = bytes;
            Err("This terminal has closed.".to_string())
        }
    }

    pub fn resize(&self, rows: i64, cols: i64) {
        #[cfg(unix)]
        {
            if self.poll_exit().is_some() {
                return;
            }
            let fd = *self.fd.lock().unwrap();
            if fd < 0 {
                return;
            }
            let winsize = libc::winsize {
                ws_row: rows.clamp(2, 200) as u16,
                ws_col: cols.clamp(10, 500) as u16,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            unsafe {
                libc::ioctl(fd, libc::TIOCSWINSZ, &winsize);
            }
            kill_group(self.pid, libc::SIGWINCH);
        }
        #[cfg(not(unix))]
        {
            let _ = (rows, cols);
        }
    }

    pub fn close(&self) {
        #[cfg(unix)]
        {
            if self.poll_exit().is_some() {
                return;
            }
            kill_group(self.pid, libc::SIGHUP);
            if self.wait_exit(Duration::from_secs(2)) {
                return;
            }
            kill_group(self.pid, libc::SIGKILL);
            if self.wait_exit(Duration::from_secs(2)) {
                return;
            }
            // SIGKILL cannot be ignored; take the Child and reap it (the reader thread then sees none).
            let taken = self.child.lock().unwrap().take();
            if let Some(mut child) = taken {
                if let Ok(status) = child.wait() {
                    self.inner.lock().unwrap().exit = Some(exit_code(&status));
                }
            }
        }
    }

    #[cfg(unix)]
    fn wait_exit(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.poll_exit().is_some() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.close();
    }
}


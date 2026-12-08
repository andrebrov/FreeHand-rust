//! Acquire the PTY in a fresh interpreter, not a preexec_fn inside the threaded web server.
//!
//! Upstream `terminal_child.py`: take the controlling terminal on stdin (`TIOCSCTTY`), then replace this
//! process with `argv[last] -i`.

#[cfg(unix)]
fn main() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    unsafe {
        libc::ioctl(0, libc::TIOCSCTTY as libc::c_ulong, 0);
    }
    let shell = std::env::args_os().last().unwrap_or_else(|| "sh".into());
    let shell_c = CString::new(shell.as_os_str().as_bytes()).unwrap_or_else(|_| CString::new("/bin/sh").unwrap());
    let argv0 = shell_c.as_ptr();
    let flag = CString::new("-i").unwrap();
    let null: *const libc::c_char = std::ptr::null();
    unsafe {
        libc::execv(argv0, [argv0, flag.as_ptr(), null].as_ptr());
    }
    std::process::exit(127);
}

#[cfg(not(unix))]
fn main() {
    eprintln!("terminal_child is unix-only");
    std::process::exit(1);
}

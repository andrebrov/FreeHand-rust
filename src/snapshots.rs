//! Per-turn snapshots of the working directory, for /undo.
//!
//! Every folder worked in has one private git repository under ~/.freehand/snapshots/, shared by all its
//! sessions: its work tree is the folder, and before every turn the current files are committed there; /undo
//! compares that checkpoint with the files now and restores what the turn changed. A session only keeps the
//! list of its own checkpoints (snapshots.json), so a second session in a folder adds what changed, not another
//! copy of everything. In a git repository the private one borrows the project's object store
//! (objects/info/alternates): files the project has committed are already there and are not stored again.
//! Nothing is ever written to the project's own repository, index or branches. Files the project's .gitignore
//! excludes are not snapshotted (and so not restored). Sessions from before this keep their own
//! <session>/snapshots.git.

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::home as freehand_home;
use crate::util::{now, sha};

pub const TIMEOUT_S: u64 = 30;

// Left out of snapshots: a file larger than this (data, media, archives: rarely what a turn edits, and copying
// them into every session cost seconds before the first model call and hundreds of megabytes per session), and
// what can be made again. A file once left out stays out for the session, so undo never mistakes it for a new
// file.
pub const MAX_FILE_BYTES: u64 = 1024 * 1024;
pub const ALWAYS_LEFT_OUT: [&str; 10] = [
    "node_modules/",
    ".venv/",
    "venv/",
    "__pycache__/",
    "*.pyc",
    ".mypy_cache/",
    ".pytest_cache/",
    ".ruff_cache/",
    ".tox/",
    ".DS_Store",
];

// The project's own .git/config is read by rev-parse here, and core.fsmonitor there would run a command it
// names. Paths are quoted as they are: 说明.md, not "\350…".
pub const GIT: [&str; 5] = [
    "git",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.quotePath=false",
];
pub const IDENTITY: [&str; 6] = [
    "-c",
    "user.name=freehand",
    "-c",
    "user.email=freehand@localhost",
    "-c",
    "commit.gpgsign=false",
];

pub const MAX_CHARS: usize = 400_000;

#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error("git is not installed")]
    GitNotInstalled,
    #[error("snapshot took longer than {TIMEOUT_S}s (too many files?)")]
    Timeout,
    #[error("{0}")]
    Git(String),
    #[error("{message}")]
    Conflict { paths: Vec<String>, message: String },
    #[error("{0}")]
    Handled(#[from] anyhow::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl SnapshotError {
    pub fn new(message: impl Into<String>) -> Self {
        SnapshotError::Git(message.into())
    }

    pub fn conflict(paths: Vec<String>) -> Self {
        let pronoun = if paths.len() > 1 { "them" } else { "it" };
        let taken: Vec<String> = paths.iter().take(10).cloned().collect();
        let mut shown = taken.join(", ");
        if paths.len() > 10 {
            shown.push_str(&format!(" and {} more", paths.len() - 10));
        }
        SnapshotError::Conflict {
            paths,
            message: format!(
                "{shown} changed after the agent edited {pronoun}, in the same places. Nothing was restored, \
                 so those changes are kept."
            ),
        }
    }
}

// The checkpoint without the trailing merge / checks: the file version as committed in a tree, a merged byte
// buffer, or absent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Version {
    Blob { mode: String, oid: String },
    Bytes(Vec<u8>),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    pub commit: String,
    pub label: String,
    pub time: f64,
    pub owner: String,
    #[serde(default)]
    pub end: Option<String>,
    #[serde(default)]
    pub end_time: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileDiff {
    pub path: String,
    pub status: String,
    pub binary: bool,
    pub added: usize,
    pub deleted: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DiffResult {
    pub commit: String,
    pub to: String,
    pub files: Vec<FileDiff>,
    pub patch: String,
    pub cut: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RestoreRow {
    pub path: String,
    pub status: String,
    pub kept: bool,
    pub conflict: bool,
    pub binary: bool,
    pub added: usize,
    pub deleted: usize,
}

pub fn _status(now: Option<&Version>, result: Option<&Version>) -> &'static str {
    // As changes_since() says it: A (the file is there now, and goes), D (it is not, and comes back), M.
    if now.is_none() {
        "D"
    } else if result.is_none() {
        "A"
    } else {
        "M"
    }
}

pub fn _counts(old: &[u8], new: &[u8]) -> (usize, usize) {
    // LCS-based line counts approximating difflib.SequenceMatcher opcodes.
    let a = byte_lines(old);
    let b = byte_lines(new);
    let common = lcs_len(&a, &b);
    (b.len() - common, a.len() - common)
}

pub fn _literal(path: &str) -> String {
    // A path as a gitignore pattern that matches only itself.
    let mut out = String::new();
    for ch in path.chars() {
        if "*?[]\\!#".contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    if out.ends_with(' ') {
        out.pop();
        out.push_str("\\ ");
    }
    out
}

fn byte_lines(data: &[u8]) -> Vec<&[u8]> {
    // Python bytes.splitlines()-like: split on the usual line breaks, drop a trailing empty piece.
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < data.len() {
        let b = data[i];
        if b == b'\n'
            || b == b'\r'
            || b == b'\x0b'
            || b == b'\x0c'
            || b == 0x1c
            || b == 0x1d
            || b == 0x1e
        {
            let mut end = i + 1;
            if b == b'\r' && end < data.len() && data[end] == b'\n' {
                end += 1;
            }
            out.push(&data[start..i]);
            start = end;
            i = end;
        } else {
            i += 1;
        }
    }
    if start < data.len() {
        out.push(&data[start..]);
    }
    out
}

fn lcs_len(a: &[&[u8]], b: &[&[u8]]) -> usize {
    let (a, b) = if a.len() < b.len() { (b, a) } else { (a, b) };
    let mut prev = vec![0usize; b.len() + 1];
    let mut curr = vec![0usize; b.len() + 1];
    for x in a.iter() {
        for (j, y) in b.iter().enumerate() {
            curr[j + 1] = if x == y {
                prev[j] + 1
            } else {
                curr[j + 1].max(prev[j + 1])
            };
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

pub fn store_for(workdir: &Path) -> PathBuf {
    // The folder's snapshot repository, shared by every session that works in it.
    let root = freehand_home();
    let resolved = resolved_str(workdir);
    let key = sha(resolved.as_bytes())[..16].to_string();
    let name = Path::new(&resolved)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "root".to_string());
    root.join("snapshots").join(format!("{name}-{key}"))
}

fn resolved_str(path: &Path) -> String {
    match path.canonicalize() {
        Ok(p) => p.to_string_lossy().into_owned(),
        Err(_) => path.to_string_lossy().into_owned(),
    }
}

thread_local! {
    static DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// Guard for the snapshot repository: a cross-process file lock, re-entered by the same thread without
/// re-locking (the "held" count in the Python original).
pub struct Locked {
    file: Option<File>,
    nested: bool,
}

impl Locked {
    fn outer(file: File) -> Self {
        Locked {
            file: Some(file),
            nested: false,
        }
    }
    fn nested() -> Self {
        Locked {
            file: None,
            nested: true,
        }
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        if self.nested {
            let depth = DEPTH.with(|c| c.get());
            if depth > 0 {
                DEPTH.with(|c| c.set(depth - 1));
            }
        } else {
            DEPTH.with(|c| c.set(0));
            if let Some(f) = self.file.take() {
                #[cfg(unix)]
                unsafe {
                    use std::os::unix::io::AsRawFd;
                    libc::flock(f.as_raw_fd(), libc::LOCK_UN);
                }
                drop(f);
            }
        }
    }
}

pub fn filtered_env() -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    std::env::vars_os()
        .filter(|(k, _)| !k.to_string_lossy().starts_with("GIT_"))
        .collect()
}

fn run(cmd: &mut Command, timeout_s: u64) -> Result<Output, SnapshotError> {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                SnapshotError::GitNotInstalled
            } else {
                SnapshotError::Git(e.to_string())
            }
        })?;
    let mut stdout = child.stdout.take().expect("stdout pipe");
    let mut stderr = child.stderr.take().expect("stderr pipe");
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        buf
    });
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return Ok(Output {
                    status,
                    stdout: out_thread.join().unwrap_or_default(),
                    stderr: err_thread.join().unwrap_or_default(),
                });
            }
            Ok(None) => {
                if start.elapsed() > Duration::from_secs(timeout_s) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(SnapshotError::Timeout);
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(SnapshotError::Git(e.to_string())),
        }
    }
}

#[derive(Clone)]
pub struct Snapshots {
    pub git_dir: PathBuf,
    pub index: PathBuf,
    pub workdir: PathBuf,
    pub disabled: Option<String>,
    pub overwritten: Option<(String, Vec<String>)>,
    pub left_out: usize,
}

impl Snapshots {
    pub fn new(session_dir: &Path, workdir: &Path) -> Snapshots {
        let own = session_dir.join("snapshots.git");
        let git_dir = if own.join("HEAD").exists() {
            own.clone()
        } else {
            store_for(workdir)
        };
        let index = session_dir.join("snapshots.json");
        let home = std::env::home_dir().map(|h| resolved_str(&h));
        let wd = resolved_str(workdir);
        let mut s = Snapshots {
            git_dir,
            index,
            workdir: workdir.to_path_buf(),
            disabled: None,
            overwritten: None,
            left_out: 0,
        };
        if let Some(h) = home {
            if wd == h || wd == "/" {
                s.disabled = Some(format!(
                    "undo is off when working directly in {}",
                    workdir.display()
                ));
            }
        }
        s
    }

    pub fn is_disabled(&self) -> bool {
        self.disabled.is_some()
    }

    /// One git at a time in the repository: across threads and processes (a file lock, as the terminal and
    /// the browser may work in the same folder at once). Re-entrant for the same thread.
    fn locked(&self) -> Locked {
        let depth = DEPTH.with(|c| c.get());
        if depth > 0 {
            DEPTH.with(|c| c.set(depth + 1));
            return Locked::nested();
        }
        let _ = fs::create_dir_all(&self.git_dir);
        let lock_path = self.git_dir.join("freehand.lock");
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&lock_path)
            .expect("open snapshot lock file");
        #[cfg(unix)]
        unsafe {
            use std::os::unix::io::AsRawFd;
            libc::flock(file.as_raw_fd(), libc::LOCK_EX);
        }
        DEPTH.with(|c| c.set(1));
        Locked::outer(file)
    }

    fn _git(&self, args: &[&str]) -> Result<String, SnapshotError> {
        let _guard = self.locked();
        let out = self.run_git(args)?;
        if !out.status.success() {
            let text = if !out.stderr.is_empty() {
                &out.stderr
            } else {
                &out.stdout
            };
            let lossy = String::from_utf8_lossy(text);
            let trimmed = lossy.trim();
            let end = 500.min(trimmed.len());
            return Err(SnapshotError::Git(trimmed[..end].to_string()));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn run_git(&self, args: &[&str]) -> Result<Output, SnapshotError> {
        let mut cmd = Command::new("git");
        cmd.args(GIT[1..].iter()).current_dir(&self.workdir);
        cmd.arg(format!("--git-dir={}", self.git_dir.display()));
        cmd.arg(format!("--work-tree={}", self.workdir.display()));
        cmd.args(IDENTITY.iter()).args(args);
        cmd.envs(filtered_env());
        run(&mut cmd, TIMEOUT_S)
    }

    pub fn entries(&self) -> Vec<Entry> {
        match std::fs::read(&self.index) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }

    fn _save(&self, entries: &[Entry]) -> Result<(), SnapshotError> {
        if let Some(parent) = self.index.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut raw = serde_json::to_vec_pretty(entries).map_err(anyhow::Error::from)?;
        raw.push(b'\n');
        fs::write(&self.index, &raw)?;
        Ok(())
    }

    /// Write the checkpoint index as given (upstream's `snaps._save(entries)`; /undo drops the
    /// last checkpoint this way when nothing changed since it).
    pub fn save_entries(&self, entries: &[Entry]) -> Result<(), SnapshotError> {
        self._save(entries)
    }

    fn _commit(&mut self, message: &str) -> Result<String, SnapshotError> {
        let _guard = self.locked();
        if !self.git_dir.join("HEAD").exists() {
            self._git(&["init", "-q"])?;
            if let Some(parent) = self.git_dir.join("info").parent() {
                let _ = fs::create_dir_all(parent);
            }
            let exclude_path = self.git_dir.join("info").join("exclude");
            {
                use std::io::Write;
                let mut f = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&exclude_path)?;
                f.write_all((ALWAYS_LEFT_OUT.join("\n") + "\n").as_bytes())?;
            }
            fs::write(
                self.git_dir.join("workdir"),
                format!("{}\n", resolved_str(&self.workdir)),
            )?;
            self._borrow_objects();
        }
        // A nested repository with no commit yet cannot be a gitlink, and `add -A` fails on it (which turned
        // undo off). It is skipped only until it has a commit, so the restore check still sees it then.
        let unborn: Vec<String> = self
            ._leave_out_large()?
            .into_iter()
            .filter(|p| !self._has_commit(p))
            .collect();
        let mut spec: Vec<String> = Vec::new();
        for p in &unborn {
            spec.push(format!(":(exclude,literal){}", p.trim_end_matches('/')));
        }
        let mut args: Vec<&str> = vec!["add", "-A", "--", "."];
        for s in &spec {
            args.push(s);
        }
        self._git(&args)?;
        self._git(&[
            "commit",
            "-q",
            "--allow-empty",
            "--no-verify",
            "-m",
            message,
        ])?;
        let head = self._git(&["rev-parse", "HEAD"])?;
        Ok(head.trim().to_string())
    }

    fn _borrow_objects(&self) {
        // In a git repository: read the project's objects instead of storing a copy (never written to).
        let env = filtered_env();
        let mut cmd = Command::new("git");
        cmd.args(GIT[1..].iter())
            .arg("rev-parse")
            .arg("--git-common-dir")
            .current_dir(&self.workdir)
            .envs(env);
        let out = match run(&mut cmd, TIMEOUT_S) {
            Ok(out) if out.status.success() => out,
            _ => return,
        };
        let common = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if common.is_empty() {
            return;
        }
        let common_path = self.workdir.join(&common);
        let objects = match common_path.canonicalize() {
            Ok(p) => p.join("objects"),
            Err(_) => return,
        };
        let own_objects = self.git_dir.join("objects");
        let own_objects = match own_objects.canonicalize() {
            Ok(p) => p,
            Err(_) => own_objects.clone(),
        };
        if objects.is_dir() && objects != own_objects {
            let info = self.git_dir.join("objects").join("info");
            let _ = fs::create_dir_all(&info);
            let _ = fs::write(info.join("alternates"), format!("{}\n", objects.display()));
        }
    }

    fn _has_commit(&self, path: &str) -> bool {
        let env = filtered_env();
        let mut cmd = Command::new("git");
        cmd.args(GIT[1..].iter())
            .arg("rev-parse")
            .arg("--verify")
            .arg("-q")
            .arg("HEAD")
            .current_dir(self.workdir.join(path))
            .envs(env);
        match run(&mut cmd, TIMEOUT_S) {
            Ok(out) => out.status.success(),
            Err(_) => false,
        }
    }

    fn _leave_out_large(&mut self) -> Result<Vec<String>, SnapshotError> {
        // Files not in the snapshots yet that are larger than MAX_FILE_BYTES: excluded for good (see above).
        // Returns the nested git repositories not in the snapshots yet (listed as "name/").
        let out = self._git(&["ls-files", "--others", "--exclude-standard", "-z"])?;
        let mut big: Vec<String> = Vec::new();
        let mut nested: Vec<String> = Vec::new();
        for path in out.split('\0') {
            if path.ends_with('/') {
                nested.push(path.to_string());
                continue;
            }
            if path.is_empty() {
                continue;
            }
            match self.workdir.join(path).metadata() {
                Ok(meta) if meta.len() > MAX_FILE_BYTES => big.push(path.to_string()),
                _ => continue,
            }
        }
        if !big.is_empty() {
            use std::io::Write;
            let exclude_path = self.git_dir.join("info").join("exclude");
            {
                let mut f = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&exclude_path)?;
                for p in &big {
                    let line = format!("/{}\n", _literal(p));
                    f.write_all(line.as_bytes())?;
                }
            }
            self.left_out += big.len();
        }
        Ok(nested)
    }

    pub fn checkpoint(&mut self, label: &str) -> Option<String> {
        // Record the files as they are before a turn. Returns the commit, or None when undo is unavailable.
        if self.disabled.is_some() {
            return None;
        }
        let label = &label[..label.len().min(200)];
        let commit = match self._commit(&format!("before: {label}")) {
            Ok(c) => c,
            Err(e) => {
                self.disabled = Some(format!("undo is off for this session: {e}"));
                return None;
            }
        };
        let mut entries = self.entries();
        entries.push(Entry {
            commit: commit.clone(),
            label: label.to_string(),
            time: now(),
            owner: self
                .index
                .parent()
                .and_then(|p| p.file_name())
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default(),
            end: None,
            end_time: None,
        });
        if self._save(&entries).is_err() {
            return None;
        }
        Some(commit)
    }

    pub fn checkpoint_async<F>(
        &self,
        label: &str,
        then: F,
    ) -> std::sync::Arc<std::sync::atomic::AtomicBool>
    where
        F: FnOnce(Option<String>) + Send + 'static,
    {
        // checkpoint() in a thread of its own, so a turn's first model call does not wait for it; *then* gets the
        // commit. The event is set once both are done: the agent runs no command before (Agent.tools_gate).
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done2 = done.clone();
        let snap = self.clone();
        let label = label.to_string();
        std::thread::spawn(move || {
            let mut snap = snap;
            let commit = snap.checkpoint(&label);
            then(commit);
            done2.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        done
    }

    pub fn finish(&self, commit: &str, end: &str) {
        // Record the end of a turn, so undo cannot claim later edits as that turn's work.
        let _guard = self.locked();
        let mut entries = self.entries();
        for entry in entries.iter_mut() {
            if entry.commit == commit {
                entry.end = Some(end.to_string());
                entry.end_time = Some(now());
            }
        }
        let _ = self._save(&entries);
    }

    pub fn plan(
        &mut self,
        entries: Vec<Entry>,
    ) -> Result<Option<(String, Vec<(String, String, Option<Version>, String)>)>, SnapshotError>
    {
        // What going back before *entries* (oldest first) does to each file they changed, as (path, how,
        // result, source). The turns' own edits are taken back newest first, as `git revert` would, so what
        // changed between and after them stays. *how*: "restore" (no one else touched it), "kept" (taken back
        // around someone else's change), "conflict" (someone changed the same lines; *result* is then the
        // file before the first turn). *result*: (mode, object) from commit *source*, merged bytes, or None
        // (no file). Also returns the commit of the files now. None for older checkpoints without an end
        // boundary.
        if entries.is_empty() || !entries.iter().all(|e| e.end.is_some()) {
            return Ok(None);
        }
        let first = entries[0].clone();
        let last = entries.last().unwrap().clone();
        // Checkpoints can overlap across processes. A whole-folder snapshot cannot establish authorship then.
        let root = self
            .index
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.to_path_buf())
            .unwrap_or_default();
        if let Ok(read_dir) = fs::read_dir(&root) {
            for dir_entry in read_dir.flatten() {
                let dir = dir_entry.path();
                let other_index = dir.join("snapshots.json");
                if !other_index.is_file() {
                    continue;
                }
                if other_index == self.index {
                    continue;
                }
                let others_text = match fs::read_to_string(&other_index) {
                    Ok(t) => t,
                    Err(_) => continue,
                };
                let cfg_text = match fs::read_to_string(dir.join("config.json")) {
                    Ok(t) => t,
                    Err(_) => continue,
                };
                let others: Vec<Entry> = match serde_json::from_str(&others_text) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                let cfg: serde_json::Value = match serde_json::from_str(&cfg_text) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                let other_workdir = cfg
                    .get("workdir")
                    .and_then(|v| v.as_str())
                    .map(|s| resolved_str(Path::new(s)))
                    .unwrap_or_else(|| "/".to_string());
                if other_workdir != resolved_str(&self.workdir) {
                    continue;
                }
                let owner_name = dir
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                for other in others {
                    if other.owner != owner_name {
                        continue;
                    }
                    if entries.iter().any(|e| e.commit == other.commit) {
                        continue;
                    }
                    let other_end_time = other.end_time.unwrap_or(f64::INFINITY);
                    let last_end_time = last.end_time.unwrap_or(f64::INFINITY);
                    if other.time < last_end_time && other_end_time > first.time {
                        return Err(SnapshotError::Git(
                            "Another session overlapped this turn in the same folder. Authorship is ambiguous; \
                             review the diff and restore individual changes in Git, or use separate worktrees for \
                             parallel work."
                                .to_string(),
                        ));
                    }
                }
            }
        }
        let now = self._commit("before safe restore")?;
        let mut owned_set: BTreeSet<String> = BTreeSet::new();
        for entry in entries.iter() {
            let end = entry.end.as_deref().unwrap();
            let out = self._git(&[
                "diff",
                "--name-status",
                "--no-renames",
                "-z",
                &entry.commit,
                end,
            ])?;
            for (_, path) in _pairs(out) {
                owned_set.insert(path);
            }
        }
        let owned: Vec<String> = owned_set.into_iter().collect();
        let mut commits: BTreeSet<String> = BTreeSet::new();
        commits.insert(now.clone());
        for entry in entries.iter() {
            commits.insert(entry.commit.clone());
            commits.insert(entry.end.as_deref().unwrap().to_string());
        }
        let mut trees: HashMap<String, HashMap<String, Version>> = HashMap::new();
        for c in commits.iter() {
            trees.insert(c.clone(), self._tree(c, &owned)?);
        }
        let mut planned: Vec<(String, String, Option<Version>, String)> = Vec::new();
        for path in &owned {
            let result = trees.get(&now).and_then(|t| t.get(path)).cloned();
            let mut result_v: Option<Version> = result;
            let mut how = "restore".to_string();
            let mut source = now.clone();
            for entry in entries.iter().rev() {
                let before = trees.get(&entry.commit).and_then(|t| t.get(path)).cloned();
                let after = trees
                    .get(entry.end.as_deref().unwrap())
                    .and_then(|t| t.get(path))
                    .cloned();
                if before == after {
                    continue;
                }
                if result_v == after {
                    source = entry.commit.clone();
                    result_v = before;
                    continue;
                }
                let merged = match (&result_v, &after, &before) {
                    (Some(r), Some(a), Some(b)) => self._merge(r, a, b)?,
                    _ => None,
                };
                match merged {
                    None => {
                        how = "conflict".to_string();
                        source = first.commit.clone();
                        result_v = trees.get(&first.commit).and_then(|t| t.get(path)).cloned();
                        break;
                    }
                    Some(m) => {
                        how = "kept".to_string();
                        result_v = Some(Version::Bytes(m));
                    }
                }
            }
            let now_v = trees.get(&now).and_then(|t| t.get(path)).cloned();
            let unchanged = match (&result_v, &now_v) {
                (None, None) => true,
                (None, Some(_)) | (Some(_), None) => false,
                (Some(a), Some(b)) => match (self._text(a)?, self._text(b)?) {
                    (Some(x), Some(y)) => x == y,
                    _ => false,
                },
            };
            if !unchanged {
                planned.push((path.clone(), how, result_v, source));
            }
        }
        Ok(Some((now, planned)))
    }

    fn _tree(
        &self,
        commit: &str,
        paths: &[String],
    ) -> Result<HashMap<String, Version>, SnapshotError> {
        // path -> (mode, object id) in *commit*, for those of *paths* it has.
        let wanted: HashSet<String> = paths.iter().cloned().collect();
        let mut found: HashMap<String, Version> = HashMap::new();
        for chunk in paths.chunks(200) {
            let mut args: Vec<&str> = vec!["ls-tree", "-r", "-z", "--full-tree", commit, "--"];
            for p in chunk {
                args.push(p);
            }
            let out = self._git(&args)?;
            for row in out.split('\0') {
                if row.is_empty() {
                    continue;
                }
                let mut parts = row.splitn(2, '\t');
                let meta = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");
                if !wanted.contains(path) {
                    continue;
                }
                let mut meta_parts = meta.split(' ');
                let mode = meta_parts.next().unwrap_or("");
                let _typ = meta_parts.next();
                let oid = meta_parts.next().unwrap_or("");
                found.insert(
                    path.to_string(),
                    Version::Blob {
                        mode: mode.to_string(),
                        oid: oid.to_string(),
                    },
                );
            }
        }
        Ok(found)
    }

    fn _blob(&self, oid: &str) -> Result<Vec<u8>, SnapshotError> {
        let env = filtered_env();
        let mut cmd = Command::new("git");
        cmd.args(GIT[1..].iter())
            .arg(format!("--git-dir={}", self.git_dir.display()))
            .arg("cat-file")
            .arg("blob")
            .arg(oid)
            .envs(env);
        let out = run(&mut cmd, TIMEOUT_S)?;
        if !out.status.success() {
            return Err(SnapshotError::Git(
                String::from_utf8_lossy(&out.stderr).trim()[..500.min(out.stderr.len())]
                    .to_string(),
            ));
        }
        Ok(out.stdout)
    }

    pub fn _text_version(&self, version: &Version) -> Result<Option<Vec<u8>>, SnapshotError> {
        // A version's bytes when lines can be merged: not absent, binary, a link or a nested repository.
        match version {
            Version::Blob { mode, oid } => {
                if mode == "100644" || mode == "100755" {
                    let bytes = self._blob(oid)?;
                    if bytes.contains(&0) {
                        Ok(None)
                    } else {
                        Ok(Some(bytes))
                    }
                } else {
                    Ok(None)
                }
            }
            Version::Bytes(b) => {
                if b.contains(&0) {
                    Ok(None)
                } else {
                    Ok(Some(b.clone()))
                }
            }
        }
    }

    fn _text(&self, version: &Version) -> Result<Option<Vec<u8>>, SnapshotError> {
        self._text_version(version)
    }

    fn _merge(
        &self,
        ours: &Version,
        base: &Version,
        theirs: &Version,
    ) -> Result<Option<Vec<u8>>, SnapshotError> {
        // *ours* with the change from *base* to *theirs* applied, or None when they overlap.
        let texts = [self._text(ours)?, self._text(base)?, self._text(theirs)?];
        if texts.iter().any(|t| t.is_none()) {
            return Ok(None);
        }
        let tmp = tempfile::Builder::new()
            .prefix("freehand-merge-")
            .tempdir()
            .map_err(anyhow::Error::from)?;
        let names = ["current", "turn-end", "turn-start"];
        for (name, data) in names.iter().zip(texts.iter()) {
            fs::write(tmp.path().join(name), data.as_deref().unwrap())?;
        }
        let mut cmd = Command::new("git");
        cmd.args(GIT[1..].iter()).arg("merge-file").arg("-p");
        for name in &names {
            cmd.arg(tmp.path().join(name));
        }
        let out = run(&mut cmd, TIMEOUT_S)?;
        if out.status.success() {
            Ok(Some(out.stdout))
        } else {
            Ok(None)
        }
    }

    pub fn changes_since(&mut self, commit: &str) -> Result<Vec<(String, String)>, SnapshotError> {
        // (status, path) for every file that differs between *commit* and the files now: A added, M modified,
        // D deleted since the checkpoint.
        let now = self._commit("now")?;
        let out = self._git(&["diff", "--name-status", "--no-renames", "-z", commit, &now])?;
        Ok(_pairs(out))
    }

    pub fn diff(
        &mut self,
        commit: &str,
        to: Option<&str>,
        max_chars: usize,
        path: &str,
        paths: Option<&[String]>,
    ) -> Result<DiffResult, SnapshotError> {
        // What changed between *commit* and *to* (the files now when None): each file with its status and line
        // counts, and the unified diff (cut at *max_chars*). *path* narrows it to a file or a folder.
        let _guard = self.locked();
        let mut specs: Vec<String> = Vec::new();
        if !path.is_empty() {
            specs.push("--".to_string());
            specs.push(path.to_string());
        } else if let Some(ps) = paths {
            if !ps.is_empty() {
                specs.push("--".to_string());
                for p in ps {
                    specs.push(format!(":(literal){p}"));
                }
            }
        }
        let to = match to {
            Some(t) => t.to_string(),
            None => self._commit("now")?,
        };
        let spec: Vec<&str> = specs.iter().map(String::as_str).collect();
        let mut status_args: Vec<&str> =
            vec!["diff", "--name-status", "--no-renames", "-z", commit, &to];
        status_args.extend(spec.iter());
        let status_out = self._git(&status_args)?;
        let mut status: HashMap<String, String> = HashMap::new();
        for (st, p) in _pairs(status_out) {
            status.insert(p, st);
        }
        let rows: Vec<String> = {
            let mut num_args: Vec<&str> =
                vec!["diff", "--numstat", "--no-renames", "-z", commit, &to];
            num_args.extend(spec.iter());
            self._git(&num_args)?
                .split('\0')
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect()
        };
        let mut files: Vec<FileDiff> = Vec::new();
        for row in &rows {
            let mut parts = row.splitn(3, '\t');
            let added = parts.next().unwrap_or("");
            let deleted = parts.next().unwrap_or("");
            let path2 = parts.next().unwrap_or("");
            if path2.is_empty() {
                continue;
            }
            files.push(FileDiff {
                path: path2.to_string(),
                status: status
                    .get(path2)
                    .cloned()
                    .unwrap_or_else(|| "M".to_string()),
                binary: added == "-",
                added: added.parse().unwrap_or(0),
                deleted: deleted.parse().unwrap_or(0),
            });
        }
        let patch = if max_chars != 0 {
            let mut patch_args: Vec<&str> = vec![
                "diff",
                "--no-renames",
                "--no-color",
                "--no-ext-diff",
                "--unified=3",
                commit,
                &to,
            ];
            patch_args.extend(spec.iter());
            self._git(&patch_args)?
        } else {
            String::new()
        };
        let cut = patch.len() > max_chars;
        let patch = if cut {
            patch[..max_chars].to_string()
        } else {
            patch
        };
        Ok(DiffResult {
            commit: commit.to_string(),
            to,
            files,
            patch,
            cut,
        })
    }

    pub fn undo(
        &mut self,
        require_end: bool,
        force: bool,
    ) -> Result<Option<(Entry, Vec<(String, String)>)>, SnapshotError> {
        // Take back the last turn's edits and drop its checkpoint. Returns (checkpoint, changes), or None.
        let entries = self.entries();
        if entries.is_empty() {
            return Ok(None);
        }
        let last = entries.last().unwrap().clone();
        let _guard = self.locked();
        let planned = self.plan(vec![last.clone()])?;
        if require_end && planned.is_none() {
            return Err(SnapshotError::Git(
                "This checkpoint has no recorded turn end. Its authorship cannot be established; inspect the \
                 diff and restore individual files in Git instead."
                    .to_string(),
            ));
        }
        let mut entries = entries;
        let changes = match planned {
            Some((now, steps)) => self._apply(&now, &steps, force)?,
            None => self._restore(&last.commit, None)?,
        };
        entries.pop();
        self._save(&entries)?;
        Ok(Some((last, changes)))
    }

    pub fn preview_restore_to(&mut self, commit: &str) -> Result<Vec<RestoreRow>, SnapshotError> {
        // What rewinding to *commit* would do to each file, without doing it: its status and line counts, and
        // whether someone else's change in it is "kept" or in "conflict" with the turns' own edits.
        let _guard = self.locked();
        let entries = self.entries();
        let at = entries
            .iter()
            .position(|e| e.commit == commit)
            .unwrap_or(entries.len());
        let planned = self.plan(entries[at..].to_vec())?;
        let (now, steps) = planned.ok_or_else(|| {
            SnapshotError::Git(
                "These checkpoints have no recorded turn end. Use Git to restore reviewed files."
                    .to_string(),
            )
        })?;
        let step_paths: Vec<String> = steps.iter().map(|(p, _, _, _)| p.clone()).collect();
        let current = self._tree(&now, &step_paths)?;
        let check: Vec<(String, String)> = steps
            .iter()
            .map(|(p, _, result, _)| {
                (
                    _status(current.get(p), result.as_ref()).to_string(),
                    p.clone(),
                )
            })
            .collect();
        self._check_restore(&check)?;
        let mut stats: HashMap<String, FileDiff> = HashMap::new();
        let mut sources: BTreeSet<String> = BTreeSet::new();
        for (_, _, result, source) in steps.iter() {
            if !matches!(result, Some(Version::Bytes(_))) {
                sources.insert(source.clone());
            }
        }
        for source in sources.iter() {
            let paths: Vec<String> = steps
                .iter()
                .filter(|(_, _, result, s)| {
                    s == source && !matches!(result, Some(Version::Bytes(_)))
                })
                .map(|(p, _, _, _)| p.clone())
                .collect();
            if paths.is_empty() {
                continue;
            }
            let d = self.diff(&now, Some(source.as_str()), 0, "", Some(&paths))?;
            for f in d.files {
                stats.insert(f.path.clone(), f);
            }
        }
        let mut files: Vec<RestoreRow> = Vec::new();
        for (path, how, result, _) in &steps {
            let current_v = current.get(path);
            let mut row = RestoreRow {
                path: path.clone(),
                status: _status(current_v, result.as_ref()).to_string(),
                kept: how == "kept",
                conflict: how == "conflict",
                binary: false,
                added: 0,
                deleted: 0,
            };
            match result {
                Some(Version::Bytes(new_bytes)) => {
                    let old: Vec<u8> = match current_v {
                        Some(v) => self._text(v)?.unwrap_or_default(),
                        None => Vec::new(),
                    };
                    let (added, deleted) = _counts(&old, new_bytes);
                    row.added = added;
                    row.deleted = deleted;
                }
                Some(Version::Blob { .. }) => {
                    if let Some(st) = stats.get(path) {
                        row.binary = st.binary;
                        row.added = st.added;
                        row.deleted = st.deleted;
                    }
                }
                None => {}
            }
            files.push(row);
        }
        Ok(files)
    }

    pub fn restore_to(
        &mut self,
        commit: &str,
        require_end: bool,
        force: bool,
    ) -> Result<Vec<(String, String)>, SnapshotError> {
        // Rewind: take back the edits of the turns from *commit* on, which and the later checkpoints are dropped.
        // A change someone else made to the same lines stops it (SnapshotConflict) unless *force*; the files as
        // they were are then in `overwritten` for restore_paths().
        let _guard = self.locked();
        let entries = self.entries();
        let at = entries
            .iter()
            .position(|e| e.commit == commit)
            .unwrap_or(entries.len());
        let planned = self.plan(entries[at..].to_vec())?;
        if require_end && planned.is_none() {
            return Err(SnapshotError::Git(
                "These checkpoints have no recorded turn end. Use Git to restore reviewed files."
                    .to_string(),
            ));
        }
        let chosen = match planned {
            Some((now, steps)) => self._apply(&now, &steps, force)?,
            None => self._restore(commit, None)?,
        };
        self._save(&entries[..at])?;
        Ok(chosen)
    }

    fn _apply(
        &mut self,
        now: &str,
        steps: &[(String, String, Option<Version>, String)],
        force: bool,
    ) -> Result<Vec<(String, String)>, SnapshotError> {
        let conflicts: Vec<String> = steps
            .iter()
            .filter(|(_, how, _, _)| how == "conflict")
            .map(|(p, _, _, _)| p.clone())
            .collect();
        if !conflicts.is_empty() && !force {
            return Err(SnapshotError::conflict(conflicts));
        }
        let step_paths: Vec<String> = steps.iter().map(|(p, _, _, _)| p.clone()).collect();
        let current = self._tree(now, &step_paths)?;
        let changes: Vec<(String, String)> = steps
            .iter()
            .map(|(p, _, result, _)| {
                (
                    _status(current.get(p), result.as_ref()).to_string(),
                    p.clone(),
                )
            })
            .collect();
        self._check_restore(&changes)?;
        let mut by_source: HashMap<String, Vec<String>> = HashMap::new();
        for (path, _, result, source) in steps {
            match result {
                None => self._remove(path)?,
                Some(Version::Bytes(bytes)) => {
                    self._clear_dir(path)?;
                    let target = self.workdir.join(path);
                    if let Some(parent) = target.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    fs::write(&target, bytes)?;
                }
                Some(Version::Blob { .. }) => {
                    self._clear_dir(path)?;
                    by_source
                        .entry(source.clone())
                        .or_default()
                        .push(path.clone());
                }
            }
        }
        for (source, paths) in by_source.iter() {
            for chunk in paths.chunks(200) {
                let mut args: Vec<&str> = vec!["checkout", source.as_str(), "--"];
                for p in chunk {
                    args.push(p);
                }
                self._git(&args)?;
            }
        }
        self.overwritten = if conflicts.is_empty() {
            None
        } else {
            Some((now.to_string(), conflicts))
        };
        Ok(changes)
    }

    pub fn restore_paths(
        &mut self,
        commit: &str,
        paths: &[String],
    ) -> Result<Vec<(String, String)>, SnapshotError> {
        // Put back only *paths*, of the files that changed since *commit*; the checkpoint stays.
        let _guard = self.locked();
        let wanted: HashSet<String> = paths.iter().cloned().collect();
        let changes: Vec<(String, String)> = self
            .changes_since(commit)?
            .into_iter()
            .filter(|(_, p)| wanted.contains(p))
            .collect();
        self._restore(commit, Some(changes))
    }

    pub fn restore(&mut self, commit: &str) -> Result<Vec<(String, String)>, SnapshotError> {
        // Put back every file that changed since *commit*. Returns those changes.
        let _guard = self.locked();
        self._restore(commit, None)
    }

    fn _check_restore(&self, changes: &[(String, String)]) -> Result<(), SnapshotError> {
        // Gitlinks save commit IDs, not the repositories that a directory replacement would erase.
        let mut checked: HashSet<PathBuf> = HashSet::new();
        for (_, path) in changes {
            let target = self.workdir.join(path);
            let mut parent = target.parent().map(|p| p.to_path_buf());
            while let Some(p) = parent {
                if p == self.workdir || !checked.insert(p.clone()) {
                    break;
                }
                self.check_dir(&p)?;
                parent = p.parent().map(|x| x.to_path_buf());
            }
            if target.is_dir() && !target.is_symlink() {
                self.check_dir_tree(&target)?;
            }
        }
        Ok(())
    }

    fn check_dir(&self, dir: &Path) -> Result<(), SnapshotError> {
        let git_path = dir.join(".git");
        if git_path.symlink_metadata().is_ok() {
            let rel = dir.strip_prefix(&self.workdir).ok();
            let rel = match rel {
                Some(r) => r.to_string_lossy().into_owned(),
                None => dir.to_string_lossy().into_owned(),
            };
            return Err(SnapshotError::Git(format!(
                "Cannot restore files: nested Git repository at {rel}. The checkpoint does not contain its \
                 files or history. No files were changed; checkpoints were kept. Restore other files \
                 individually or use Git for this repository."
            )));
        }
        Ok(())
    }

    fn check_dir_tree(&self, dir: &Path) -> Result<(), SnapshotError> {
        // os.walk with followlinks=False, raising on the first nested repository found.
        self.check_dir(dir)?;
        let read_dir = fs::read_dir(dir).map_err(|e| {
            SnapshotError::Git(format!(
                "Cannot check restore paths: {e}. No files were changed; checkpoints were kept."
            ))
        })?;
        for entry in read_dir.flatten() {
            let path = entry.path();
            if path.is_dir() && !path.is_symlink() {
                self.check_dir_tree(&path)?;
            }
        }
        Ok(())
    }

    fn _remove(&self, path: &str) -> Result<(), SnapshotError> {
        let target = self.workdir.join(path);
        if target.is_dir() && !target.is_symlink() {
            if target.exists() {
                fs::remove_dir_all(&target)?;
            }
        } else if target.exists() {
            fs::remove_file(&target)?;
        }
        let mut parent = target.parent().map(|p| p.to_path_buf());
        while let Some(p) = parent {
            if p == self.workdir {
                break;
            }
            let empty = match fs::read_dir(&p) {
                Ok(mut iter) => iter.next().is_none(),
                Err(_) => false,
            };
            if p.is_dir() && empty {
                let _ = fs::remove_dir(&p);
                parent = p.parent().map(|x| x.to_path_buf());
            } else {
                break;
            }
        }
        Ok(())
    }

    fn _clear_dir(&self, path: &str) -> Result<(), SnapshotError> {
        let target = self.workdir.join(path);
        if target.is_dir() && !target.is_symlink() {
            fs::remove_dir_all(target)?;
        }
        Ok(())
    }

    fn _restore(
        &mut self,
        commit: &str,
        changes: Option<Vec<(String, String)>>,
    ) -> Result<Vec<(String, String)>, SnapshotError> {
        let changes = match changes {
            Some(c) => c,
            None => self.changes_since(commit)?,
        };
        self._check_restore(&changes)?;
        let mut to_checkout: Vec<String> = Vec::new();
        for (status, path) in &changes {
            if status == "A" {
                self._remove(path)?;
            } else {
                self._clear_dir(path)?;
                to_checkout.push(path.clone());
            }
        }
        for chunk in to_checkout.chunks(200) {
            let mut args: Vec<&str> = vec!["checkout", commit, "--"];
            for p in chunk {
                args.push(p);
            }
            self._git(&args)?;
        }
        Ok(changes)
    }
}

pub fn _pairs(out: String) -> Vec<(String, String)> {
    let parts: Vec<&str> = out.split('\0').filter(|p| !p.is_empty()).collect();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 1 < parts.len() {
        out.push((parts[i].to_string(), parts[i + 1].to_string()));
        i += 2;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().to_path_buf();
        (dir, path)
    }

    fn write(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(path, text).expect("write");
    }

    #[test]
    fn literal_escapes_glob_characters() {
        assert_eq!(_literal("data [1].bin"), "data \\[1\\].bin");
        assert_eq!(_literal("a*b?.txt"), "a\\*b\\?.txt");
        assert_eq!(_literal("plain.txt"), "plain.txt");
        assert_eq!(_literal("trailing "), "trailing\\ ");
        assert_eq!(_literal("bang!#hash"), "bang\\!\\#hash");
    }

    #[test]
    fn status_ranks() {
        let blob = Version::Blob {
            mode: "100644".to_string(),
            oid: "abc".to_string(),
        };
        assert_eq!(_status(None, Some(&blob)), "D");
        assert_eq!(_status(Some(&blob), None), "A");
        assert_eq!(_status(Some(&blob), Some(&blob)), "M");
    }

    #[test]
    fn counts_added_deleted() {
        assert_eq!(_counts(b"a\n", b"a\n"), (0, 0));
        assert_eq!(_counts(b"a\n", b"a\nb\n"), (1, 0));
        assert_eq!(_counts(b"a\nb\n", b"a\n"), (0, 1));
        assert_eq!(_counts(b"a\n", b"b\n"), (1, 1));
        assert_eq!(_counts(b"", b""), (0, 0));
    }

    #[test]
    fn store_for_has_name_and_hash() {
        let (_t, dir) = tmpdir();
        let s = store_for(&dir);
        let name = s.file_name().unwrap().to_string_lossy().into_owned();
        let dir_name = dir.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with(&dir_name),
            "{name} should start with {dir_name}"
        );
        assert_eq!(name.len(), dir_name.len() + 1 + 16);
        let key = &name[dir_name.len() + 1..];
        assert!(key.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn checkpoint_and_undo_changes() {
        let (_t, root) = tmpdir();
        let work = root.join("work");
        let session = root.join("session");
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&session).unwrap();
        write(&work.join("a.txt"), "a1");
        write(&work.join("b.txt"), "b1");
        let mut snaps = Snapshots::new(&session, &work);
        let commit = snaps.checkpoint("edit things").expect("checkpoint");
        write(&work.join("a.txt"), "a2");
        fs::remove_file(work.join("b.txt")).unwrap();
        write(&work.join("new/deep/c.txt"), "c");
        let mut changed = snaps.changes_since(&commit).expect("changes_since");
        changed.sort();
        // Python test asserts sorted(changes_since) == [("A", "new/deep/c.txt"), ("D", "b.txt"), ("M", "a.txt")]
        assert!(
            changed
                .iter()
                .any(|(s, p)| s == &"A" && p == &"new/deep/c.txt"),
            "{changed:?}"
        );
        assert!(
            changed.iter().any(|(s, p)| s == &"D" && p == &"b.txt"),
            "{changed:?}"
        );
        assert!(
            changed.iter().any(|(s, p)| s == &"M" && p == &"a.txt"),
            "{changed:?}"
        );
        let (last, done) = snaps.undo(false, false).expect("undo").expect("some");
        assert_eq!(last.label, "edit things");
        assert_eq!(done.len(), 3);
        assert_eq!(fs::read_to_string(work.join("a.txt")).unwrap(), "a1");
        assert_eq!(fs::read_to_string(work.join("b.txt")).unwrap(), "b1");
        assert!(!work.join("new").exists());
        assert!(snaps.entries().is_empty());
    }

    #[test]
    fn diff_names_a_file_with_chinese_in_its_name_as_it_is() {
        let (_t, root) = tmpdir();
        let work = root.join("work");
        let session = root.join("session");
        fs::create_dir_all(work.join("docs")).unwrap();
        fs::create_dir_all(&session).unwrap();
        let mut snaps = Snapshots::new(&session, &work);
        let commit = snaps.checkpoint("write docs").expect("checkpoint");
        write(&work.join("docs/说明.md"), "这个文件\n");
        let d = snaps.diff(&commit, None, 400_000, "", None).expect("diff");
        let files: Vec<&str> = d.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(files, vec!["docs/说明.md"]);
        assert!(d.patch.contains("b/docs/说明.md"), "patch: {}", d.patch);
        assert!(!d.patch.contains("\\350"), "patch: {}", d.patch);
    }

    #[test]
    fn two_undos_go_back_two_turns() {
        let (_t, root) = tmpdir();
        let work = root.join("work");
        let session = root.join("session");
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&session).unwrap();
        let mut snaps = Snapshots::new(&session, &work);
        write(&work.join("f.txt"), "v1");
        snaps.checkpoint("one").expect("one");
        write(&work.join("f.txt"), "v2");
        snaps.checkpoint("two").expect("two");
        write(&work.join("f.txt"), "v3");
        snaps.undo(false, false).expect("undo").expect("some");
        assert_eq!(fs::read_to_string(work.join("f.txt")).unwrap(), "v2");
        snaps.undo(false, false).expect("undo").expect("some");
        assert_eq!(fs::read_to_string(work.join("f.txt")).unwrap(), "v1");
        assert!(snaps.undo(false, false).expect("undo").is_none());
    }

    #[test]
    fn undo_disabled_in_home_directory_or_root() {
        let (_t, root) = tmpdir();
        let session = root.join("session");
        fs::create_dir_all(&session).unwrap();
        let mut snaps = Snapshots::new(
            &session,
            &std::env::home_dir().unwrap_or_else(|| PathBuf::from("/tmp")),
        );
        // Only assert the disabled flag when the cwd is actually home.
        if let Some(home) = std::env::home_dir() {
            let mut snaps = Snapshots::new(&session, &home);
            assert!(snaps.checkpoint("x").is_none());
            assert!(snaps.disabled.is_some());
            return;
        }
        let _ = snaps;
    }

    // NOTE: upstream tests for large files, nested repositories, shared stores, and rewind
    // (plan/keep/conflict) are ported here partially; merge/conflict coverage lives in the
    // rewind tests below.
    #[test]
    fn rewind_keeps_later_edit_elsewhere_in_the_file() {
        let (_t, root) = tmpdir();
        let home = root.join("home");
        let sess = home.join("sessions").join("s1");
        let work = root.join("work");
        fs::create_dir_all(&sess).unwrap();
        fs::create_dir_all(&work).unwrap();
        let lines: String = (1..=8).map(|i| format!("line {i}\n")).collect();
        write(&work.join("a.txt"), &lines);
        let mut snaps = Snapshots::new(&sess, &work);
        let c1 = snaps.checkpoint("turn 1").expect("turn 1");
        write(&work.join("a.txt"), &lines.replace("line 2\n", "agent 2\n"));
        let end = snaps.diff(&c1, None, 0, "", None).expect("diff").to;
        snaps.finish(&c1, &end);
        write(
            &work.join("a.txt"),
            &fs::read_to_string(work.join("a.txt"))
                .unwrap()
                .replace("line 7\n", "mine 7\n"),
        );
        snaps.undo(true, false).expect("undo").expect("some");
        assert_eq!(
            fs::read_to_string(work.join("a.txt")).unwrap(),
            lines.replace("line 7", "mine 7")
        );
    }

    fn run_turns(
        work: &Path,
        snaps: &mut Snapshots,
        label: &str,
        edits: &[(&str, Option<&str>)],
    ) -> String {
        let commit = snaps.checkpoint(label).expect("checkpoint");
        for (path, text) in edits {
            match text {
                None => {
                    let _ = fs::remove_file(work.join(path));
                }
                Some(t) => write(&work.join(path), t),
            }
        }
        let end = snaps.diff(&commit, None, 0, "", None).expect("diff").to;
        snaps.finish(&commit, &end);
        commit
    }

    #[test]
    fn rewind_takes_back_only_the_turns_lines_and_keeps_edits_made_between_them() {
        let (_t, root) = tmpdir();
        let sess = root.join("home").join("sessions").join("s1");
        let work = root.join("work");
        fs::create_dir_all(&sess).unwrap();
        fs::create_dir_all(&work).unwrap();
        let lines: String = (1..=8).map(|i| format!("line {i}\n")).collect();
        write(&work.join("a.txt"), &lines);
        write(&work.join("b.txt"), "b0\n");
        let mut snaps = Snapshots::new(&sess, &work);
        let c1 = run_turns(
            &work,
            &mut snaps,
            "turn 1",
            &[("a.txt", Some(&lines.replace("line 1\n", "agent 1\n")))],
        );
        write(
            &work.join("a.txt"),
            &fs::read_to_string(work.join("a.txt"))
                .unwrap()
                .replace("line 8\n", "mine 8\n"),
        );
        run_turns(&work, &mut snaps, "turn 2", &[("b.txt", Some("b1\n"))]);
        write(
            &work.join("a.txt"),
            &fs::read_to_string(work.join("a.txt"))
                .unwrap()
                .replace("line 5\n", "mine 5\n"),
        );

        let preview: HashMap<String, RestoreRow> = snaps
            .preview_restore_to(&c1)
            .expect("preview")
            .into_iter()
            .map(|r| (r.path.clone(), r))
            .collect();
        assert!(
            preview["a.txt"].kept && !preview["a.txt"].conflict,
            "{preview:?}"
        );
        assert_eq!((preview["a.txt"].added, preview["a.txt"].deleted), (1, 1));
        assert!(!preview["b.txt"].kept);
        snaps.restore_to(&c1, true, false).expect("restore");
        assert_eq!(
            fs::read_to_string(work.join("a.txt")).unwrap(),
            lines
                .replace("line 8", "mine 8")
                .replace("line 5", "mine 5")
        );
        assert_eq!(fs::read_to_string(work.join("b.txt")).unwrap(), "b0\n");
        assert!(snaps.entries().is_empty());
        assert!(snaps.overwritten.is_none());
    }

    #[test]
    fn the_same_lines_changed_between_turns_stop_the_rewind_until_forced_and_can_be_put_back() {
        let (_t, root) = tmpdir();
        let sess = root.join("home").join("sessions").join("s1");
        let work = root.join("work");
        fs::create_dir_all(&sess).unwrap();
        fs::create_dir_all(&work).unwrap();
        write(&work.join("a.txt"), "a0\n");
        write(&work.join("b.txt"), "b0\n");
        write(&work.join("notes.txt"), "n0\n");
        let mut snaps = Snapshots::new(&sess, &work);
        let c1 = run_turns(
            &work,
            &mut snaps,
            "turn 1",
            &[("a.txt", Some("a1-agent\n"))],
        );
        write(&work.join("a.txt"), "a1-human\n");
        write(&work.join("notes.txt"), "n1-human\n");
        run_turns(
            &work,
            &mut snaps,
            "turn 2",
            &[("b.txt", Some("b1-agent\n"))],
        );

        let conflict_map: HashMap<String, bool> = snaps
            .preview_restore_to(&c1)
            .expect("preview")
            .into_iter()
            .map(|r| (r.path, r.conflict))
            .collect();
        let mut expected: HashMap<String, bool> = HashMap::new();
        expected.insert("a.txt".to_string(), true);
        expected.insert("b.txt".to_string(), false);
        assert_eq!(conflict_map, expected);
        let stopped = snaps
            .restore_to(&c1, true, false)
            .expect_err("conflict expected");
        let paths = match &stopped {
            SnapshotError::Conflict { paths, .. } => paths.clone(),
            other => panic!("expected conflict, got {other:?}"),
        };
        assert_eq!(paths, vec!["a.txt".to_string()]);
        assert!(
            format!("{stopped}").contains("a.txt changed after the agent edited it"),
            "{stopped}"
        );
        assert_eq!(
            fs::read_to_string(work.join("a.txt")).unwrap(),
            "a1-human\n"
        );
        assert_eq!(
            fs::read_to_string(work.join("b.txt")).unwrap(),
            "b1-agent\n"
        );
        assert_eq!(snaps.entries().len(), 2);

        snaps.restore_to(&c1, true, true).expect("forced");
        assert_eq!(fs::read_to_string(work.join("a.txt")).unwrap(), "a0\n");
        assert_eq!(fs::read_to_string(work.join("b.txt")).unwrap(), "b0\n");
        assert_eq!(
            fs::read_to_string(work.join("notes.txt")).unwrap(),
            "n1-human\n"
        );
        let (before, paths) = snaps.overwritten.clone().expect("overwritten");
        assert_eq!(paths, vec!["a.txt".to_string()]);
        snaps.restore_paths(&before, &paths).expect("restore_paths");
        assert_eq!(
            fs::read_to_string(work.join("a.txt")).unwrap(),
            "a1-human\n"
        );
        assert_eq!(fs::read_to_string(work.join("b.txt")).unwrap(), "b0\n");
    }

    #[test]
    fn a_file_the_person_already_put_back_is_left_alone() {
        let (_t, root) = tmpdir();
        let sess = root.join("home").join("sessions").join("s1");
        let work = root.join("work");
        fs::create_dir_all(&sess).unwrap();
        fs::create_dir_all(&work).unwrap();
        write(&work.join("a.txt"), "a0\n");
        let mut snaps = Snapshots::new(&sess, &work);
        let c1 = run_turns(&work, &mut snaps, "turn 1", &[("a.txt", Some("a1\n"))]);
        write(&work.join("a.txt"), "a0\n");
        assert!(snaps.preview_restore_to(&c1).expect("preview").is_empty());
        assert!(snaps
            .restore_to(&c1, true, false)
            .expect("restore")
            .is_empty());
    }

    #[test]
    fn files_whose_lines_cannot_be_merged_are_conflicts() {
        let (_t, root) = tmpdir();
        let sess = root.join("home").join("sessions").join("s1");
        let work = root.join("work");
        fs::create_dir_all(&sess).unwrap();
        fs::create_dir_all(&work).unwrap();
        write(&work.join("pic.bin"), "\0one");
        write(&work.join("keep.txt"), "k\n");
        let mut snaps = Snapshots::new(&sess, &work);
        let c1 = run_turns(
            &work,
            &mut snaps,
            "turn 1",
            &[("pic.bin", Some("\0two")), ("new.txt", Some("agent\n"))],
        );
        write(&work.join("pic.bin"), "\0three");
        write(&work.join("new.txt"), "agent\nmine\n");
        let stopped = snaps
            .restore_to(&c1, true, false)
            .expect_err("conflict expected");
        let paths = match &stopped {
            SnapshotError::Conflict { paths, .. } => paths.clone(),
            other => panic!("expected conflict, got {other:?}"),
        };
        assert_eq!(paths.len(), 2, "{paths:?}");
        assert!(
            paths.contains(&"new.txt".to_string()) && paths.contains(&"pic.bin".to_string()),
            "{paths:?}"
        );
        snaps.restore_to(&c1, true, true).expect("forced");
        assert_eq!(fs::read(&work.join("pic.bin")).unwrap(), b"\0one");
        assert!(!work.join("new.txt").exists());
    }
}

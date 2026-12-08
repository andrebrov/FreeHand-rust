//! Git actions the person starts from the page's header and composer: the one-click action (commit, push,
//! open a pull request), the branch, and a worktree of its own for a new conversation. Nothing here runs
//! for the model. Port of upstream `gitflow.py`.

use anyhow::{bail, Result};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::workbench::{self, WorkbenchError};

pub const PR_TTL: Duration = Duration::from_secs(60);

type PrCache = BTreeMap<(String, String), (Instant, Option<Value>)>;

static PRS: Mutex<PrCache> = Mutex::new(BTreeMap::new());

fn resolve(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

pub(crate) fn which(program: &str) -> Option<PathBuf> {
    which_in(program, std::env::var_os("PATH"))
}

fn which_in(program: &str, path_var: Option<std::ffi::OsString>) -> Option<PathBuf> {
    let candidate = Path::new(program);
    if candidate.components().count() > 1 || program.contains('/') {
        return candidate.is_file().then(|| candidate.to_path_buf());
    }
    let path_var = path_var?;
    for dir in std::env::split_paths(&path_var) {
        let full = dir.join(program);
        if is_executable(&full) {
            return Some(full);
        }
    }
    None
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// The web page of a GitHub (or GitHub-like) remote, for its compare and pull request pages.
pub fn web_url(remote: &str) -> Option<String> {
    let remote = remote.trim();
    // scp-like: git@github.com:me/proj.git ; url-like: (https|ssh)://[user@]host[:port]/me/proj.git
    let scp = regex::Regex::new(r"^[\w.-]+@([\w.-]+):([\w./-]+?)(?:\.git)?/?$").unwrap();
    let url = regex::Regex::new(r"^(?:https|ssh)://(?:[^@/]+@)?([\w.-]+)(?::\d+)?/([\w./-]+?)(?:\.git)?/?$").unwrap();
    let found = scp
        .captures(remote)
        .or_else(|| url.captures(remote));
    found.map(|c| format!("https://{}/{}", &c[1], &c[2]))
}

fn try_git(root: &Path, args: &[&str]) -> String {
    match workbench::git(root, args, 20) {
        Ok(out) => out.trim().to_string(),
        Err(_) => String::new(),
    }
}

pub fn default_branch(root: &Path, remote: &str) -> String {
    let head = if !remote.is_empty() {
        try_git(
            root,
            &["symbolic-ref", "--quiet", "--short", &format!("refs/remotes/{remote}/HEAD")],
        )
    } else {
        String::new()
    };
    if !head.is_empty() {
        return head.split_once('/').map(|(_, rest)| rest.to_string()).unwrap_or_else(|| head.clone());
    }
    let heads = try_git(root, &["for-each-ref", "--format=%(refname:short)", "refs/heads"]);
    let branches: Vec<&str> = heads.lines().collect();
    ["main", "master", "trunk"]
        .into_iter()
        .find(|b| branches.contains(b))
        .map(str::to_string)
        .unwrap_or_default()
}

type Runner<'a> = &'a dyn Fn(&Path, &[String], u64) -> Result<String>;

fn default_runner(cwd: &Path, args: &[String], timeout_s: u64) -> Result<String> {
    workbench::run(cwd, args, timeout_s)
}

/// The open or last pull request of *branch*, through the GitHub CLI when it is installed and signed in. A
/// minute's cache: the header asks after every turn, and `gh` asks the network.
pub fn pull_request(root: &Path, branch: &str) -> Option<Value> {
    pull_request_with(root, branch, which("gh"), &default_runner as &dyn Fn(&Path, &[String], u64) -> Result<String>)
}

pub fn pull_request_with(
    root: &Path,
    branch: &str,
    gh: Option<PathBuf>,
    runner: Runner,
) -> Option<Value> {
    if branch.is_empty() || gh.is_none() {
        return None;
    }
    let key = (root.to_string_lossy().to_string(), branch.to_string());
    {
        let cache = PRS.lock().unwrap();
        if let Some((at, value)) = cache.get(&key) {
            if at.elapsed() < PR_TTL {
                return value.clone();
            }
        }
    }
    let mut found: Option<Value> = None;
    let args: Vec<String> = vec![
        "gh".to_string(),
        "pr".to_string(),
        "view".to_string(),
        branch.to_string(),
        "--json".to_string(),
        "number,url,state,title".to_string(),
    ];
    if let Ok(out) = runner(root, &args, 8) {
        if let Ok(Value::Object(data)) = serde_json::from_str::<Value>(&out) {
            let url = data.get("url");
            let truthy = match url {
                Some(Value::Null) | None => false,
                Some(Value::Bool(b)) => *b,
                Some(Value::String(s)) => !s.is_empty(),
                Some(_) => true,
            };
            if truthy {
                let mut picked = Map::new();
                for k in ["number", "url", "state", "title"] {
                    picked.insert(k.to_string(), data.get(k).cloned().unwrap_or(Value::Null));
                }
                found = Some(Value::Object(picked));
            }
        }
    }
    PRS.lock()
        .unwrap()
        .insert(key, (Instant::now(), found.clone()));
    found
}

pub fn forget_pull_request(root: &Path, branch: &str) {
    PRS.lock()
        .unwrap()
        .remove(&(root.to_string_lossy().to_string(), branch.to_string()));
}

pub fn main_worktree(root: &Path) -> PathBuf {
    let listing = try_git(root, &["worktree", "list", "--porcelain"]);
    let first = listing.lines().next().unwrap_or("");
    match first.strip_prefix("worktree ") {
        Some(rest) => resolve(Path::new(rest)),
        None => root.to_path_buf(),
    }
}

fn get_str<'a>(s: &'a Value, key: &str) -> &'a str {
    s.get(key).and_then(Value::as_str).unwrap_or("")
}

fn get_i64(s: &Value, key: &str) -> i64 {
    s.get(key).and_then(Value::as_i64).unwrap_or(0)
}

/// What the header and the composer show about the repository *cwd* is in, and the one action offered.
pub fn summary(cwd: &Path, pr: bool) -> Result<Value> {
    let root = match workbench::git_root(cwd) {
        Ok(root) => root,
        Err(_) => return Ok(json!({"repo": false})),
    };
    let branch = try_git(&root, &["branch", "--show-current"]);
    let files: Vec<String> = workbench::git(
        &root,
        &["status", "--porcelain=v1", "--untracked-files=normal"],
        20,
    )?
    .lines()
    .filter(|line| !line.is_empty())
    .map(str::to_string)
    .collect();
    let remotes: Vec<String> = try_git(&root, &["remote"]).lines().map(str::to_string).collect();
    let upstream = try_git(&root, &["rev-parse", "--abbrev-ref", "@{upstream}"]);
    let (mut ahead, mut behind) = (0i64, 0i64);
    if !upstream.is_empty() {
        let counts = try_git(
            &root,
            &["rev-list", "--left-right", "--count", "HEAD...@{upstream}"],
        );
        let parts: Vec<&str> = counts.split_whitespace().collect();
        if parts.len() == 2 {
            ahead = parts[0].parse().unwrap_or(0);
            behind = parts[1].parse().unwrap_or(0);
        }
    } else if !branch.is_empty() {
        ahead = try_git(&root, &["rev-list", "--count", "HEAD"]).parse().unwrap_or(0);
    }
    let remote = if !upstream.is_empty() {
        upstream.split('/').next().unwrap_or("").to_string()
    } else if remotes.iter().any(|r| r == "origin") {
        "origin".to_string()
    } else {
        remotes.first().cloned().unwrap_or_default()
    };
    let base = default_branch(&root, &remote);
    let main = main_worktree(&root);
    let changed: Vec<String> = files
        .iter()
        .take(20)
        .map(|line| {
            line.get(3..)
                .unwrap_or("")
                .split(" -> ")
                .last()
                .unwrap_or("")
                .trim_matches('"')
                .to_string()
        })
        .collect();
    let branches: Vec<String> = try_git(
        &root,
        &["for-each-ref", "--sort=-committerdate", "--format=%(refname:short)", "refs/heads"],
    )
    .lines()
    .map(str::to_string)
    .collect();
    let pr_value = if pr && !remote.is_empty() && !branch.is_empty() && branch != base {
        pull_request(&root, &branch).unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let mut out = Map::new();
    out.insert("repo".into(), json!(true));
    out.insert("root".into(), json!(root.to_string_lossy()));
    out.insert("branch".into(), json!(branch));
    out.insert("changes".into(), json!(files.len()));
    out.insert("upstream".into(), json!(upstream));
    out.insert("changed".into(), json!(changed));
    out.insert("ahead".into(), json!(ahead));
    out.insert("behind".into(), json!(behind));
    out.insert("remote".into(), json!(remote));
    out.insert("default".into(), json!(base));
    out.insert(
        "web".into(),
        if !remote.is_empty() {
            json!(web_url(&try_git(&root, &["remote", "get-url", &remote])))
        } else {
            Value::Null
        },
    );
    out.insert("worktree".into(), json!(main != root));
    out.insert("main".into(), json!(main.to_string_lossy()));
    out.insert("gh".into(), json!(which("gh").is_some()));
    out.insert("branches".into(), json!(branches));
    out.insert("pr".into(), pr_value);
    let quick = quick_action(&Value::Object(out.clone()));
    out.insert("quick".into(), quick);
    Ok(Value::Object(out))
}

/// The header's one button, after the state of the branch: what most people do next with it. The person still
/// confirms what it does (a commit asks for its message, a push or a pull request says where it goes).
pub fn quick_action(s: &Value) -> Value {
    fn hint(label: &str, why: &str) -> Value {
        json!({"label": label, "action": Value::Null, "hint": why})
    }
    if !s.get("repo").and_then(Value::as_bool).unwrap_or(false) {
        return hint("Commit", "This folder is not a Git repository.");
    }
    let branch = get_str(s, "branch");
    if branch.is_empty() {
        return hint("Commit", "Switch to a branch first (the repository is on a detached HEAD).");
    }
    let open_pr = s
        .get("pr")
        .and_then(|p| p.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_uppercase()
        == "OPEN";
    let on_default = branch == get_str(s, "default");
    let changes = get_i64(s, "changes");
    let remote = get_str(s, "remote");
    let behind = get_i64(s, "behind");
    let ahead = get_i64(s, "ahead");
    if changes != 0 {
        if remote.is_empty() || behind != 0 {
            return json!({"label": "Commit", "action": "commit"});
        }
        if open_pr || on_default {
            return json!({"label": "Commit & push", "action": "commit-push"});
        }
        return json!({"label": "Commit, push & PR", "action": "commit-push-pr"});
    }
    if remote.is_empty() {
        return hint("Commit", "Nothing to commit, and no remote to push to.");
    }
    if behind != 0 && ahead != 0 {
        return hint("Sync", "The branch and its upstream have diverged: pull or rebase in the terminal.");
    }
    if behind != 0 {
        return json!({"label": "Pull", "action": "pull"});
    }
    if ahead != 0 {
        if open_pr || on_default {
            return json!({"label": "Push", "action": "push"});
        }
        return json!({"label": "Push & create PR", "action": "push-pr"});
    }
    if open_pr {
        return json!({"label": "View PR", "action": "view-pr"});
    }
    if !on_default && !get_str(s, "upstream").is_empty() {
        return json!({"label": "Create PR", "action": "pr"});
    }
    hint("Up to date", "Nothing to commit or push.")
}

fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

pub fn commit_all(root: &Path, message: &str) -> Result<String> {
    workbench::require(!message.trim().is_empty(), "Write a commit message.", 400)?;
    workbench::git(root, &["add", "--all"], 20)?;
    workbench::git(root, &["commit", "-m", &truncate_chars(message, 10_000)], 120)
}

pub fn push(root: &Path) -> Result<String> {
    let branch = try_git(root, &["branch", "--show-current"]);
    workbench::require(!branch.is_empty(), "Switch to a branch before pushing.", 400)?;
    if !try_git(root, &["rev-parse", "--abbrev-ref", "@{upstream}"]).is_empty() {
        return workbench::git(root, &["push"], 120);
    }
    let remotes: Vec<String> = try_git(root, &["remote"]).lines().map(str::to_string).collect();
    workbench::require(!remotes.is_empty(), "Add a remote in the Git panel before pushing.", 400)?;
    let remote = if remotes.iter().any(|r| r == "origin") {
        "origin"
    } else {
        remotes[0].as_str()
    };
    workbench::git(root, &["push", "--set-upstream", remote, &branch], 120)
}

/// `urllib.parse.quote(s, safe="")`: unreserved characters pass, everything else is percent-encoded UTF-8.
pub fn quote_ref(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

pub fn browser_compare_url(web: &str, default: &str, branch: &str) -> String {
    let base = if default.is_empty() { "main" } else { default };
    format!("{web}/compare/{}...{}?expand=1", quote_ref(base), quote_ref(branch))
}

/// A pull request of the current branch into the default one: with the GitHub CLI when there is one, else the
/// compare page in the browser, where the person writes it.
pub fn create_pr(root: &Path, title: &str, body: &str) -> Result<Value> {
    let s = summary(root, false)?;
    create_pr_from(root, title, body, &s, &default_runner)
}

pub fn create_pr_from(
    root: &Path,
    title: &str,
    body: &str,
    s: &Value,
    runner: Runner,
) -> Result<Value> {
    let branch = get_str(s, "branch").to_string();
    let default = get_str(s, "default").to_string();
    workbench::require(
        !branch.is_empty() && branch != default,
        format!(
            "Create a branch for this work first: pull requests go into {}.",
            if default.is_empty() { "the default branch" } else { &default }
        ),
        400,
    )?;
    if get_str(s, "upstream").is_empty() || get_i64(s, "ahead") != 0 {
        push(root)?;
    }
    forget_pull_request(root, &branch);
    if s.get("gh").and_then(Value::as_bool).unwrap_or(false) {
        let mut args: Vec<String> = vec![
            "gh".into(),
            "pr".into(),
            "create".into(),
            "--head".into(),
            branch.clone(),
        ];
        if !default.is_empty() {
            args.push("--base".into());
            args.push(default.clone());
        }
        if !title.trim().is_empty() {
            args.push("--title".into());
            args.push(truncate_chars(title, 300));
            args.push("--body".into());
            args.push(truncate_chars(body, 20_000));
        } else {
            args.push("--fill".into());
        }
        let out = runner(root, &args, 120)?;
        let url = out
            .split_whitespace()
            .rev()
            .find(|w| w.starts_with("https://"))
            .unwrap_or("")
            .to_string();
        return Ok(json!({"url": url, "output": out, "created": true}));
    }
    let web = get_str(s, "web").to_string();
    workbench::require(
        !web.is_empty(),
        "Install the GitHub CLI (gh), or add a GitHub remote, to open a pull request from here.",
        400,
    )?;
    Ok(json!({"url": browser_compare_url(&web, &default, &branch), "created": false}))
}

pub fn branch_name(raw: &Value) -> Result<String> {
    let text = match raw.as_str() {
        Some(text) if !text.trim().is_empty() => text.trim().to_string(),
        _ => bail!(WorkbenchError::new("Name the branch.", 400, "workbench")),
    };
    workbench::require(
        !text.starts_with('-') && text.chars().count() <= 200,
        "Invalid branch name.",
        400,
    )?;
    Ok(text)
}

fn sanitize(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// A worktree of *project*'s repository on a new *branch* (from *base*, else from what is checked out), in
/// `~/.freehand/worktrees/<repository>/`: its own files and index, the same history.
pub fn new_worktree(project: &Path, branch: &str, base: &str) -> Result<PathBuf> {
    new_worktree_at(project, branch, base, &crate::config::home())
}

pub fn new_worktree_at(project: &Path, branch: &str, base: &str, home: &Path) -> Result<PathBuf> {
    let root = workbench::git_root(project)?;
    let branch = branch_name(&Value::String(branch.to_string()))?;
    workbench::git(&root, &["check-ref-format", "--branch", &branch], 20)?;
    let existing: Vec<String> = try_git(&root, &["for-each-ref", "--format=%(refname:short)", "refs/heads"])
        .lines()
        .map(str::to_string)
        .collect();
    workbench::require(
        !existing.contains(&branch),
        format!("A branch named {branch} already exists. Choose another name."),
        409,
    )?;
    if !base.is_empty() {
        workbench::require(!base.starts_with('-'), "Invalid base branch.", 400)?;
        workbench::git(&root, &["rev-parse", "--verify", "--quiet", &format!("{base}^{{commit}}")], 20)?;
    }
    let repo_name = root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let repo_part = sanitize(&repo_name);
    let parent = home
        .join("worktrees")
        .join(if repo_part.is_empty() { "repository" } else { &repo_part });
    std::fs::create_dir_all(&parent)?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let branch_part: String = sanitize(&branch).chars().take(60).collect();
    let target = parent.join(format!("{branch_part}-{:06x}", nanos % 16u128.pow(6)));
    let mut args: Vec<&str> = vec!["worktree", "add", "-b", &branch, target.to_str().unwrap_or("")];
    if !base.is_empty() {
        args.push(base);
    }
    workbench::git(&root, &args, 120)?;
    Ok(resolve(&target))
}

/// Merge the branch of a linked worktree into the branch checked out in the repository's main folder. Refused,
/// not half done, when the main folder has changes of its own; a merge that conflicts is aborted.
pub fn merge_back(worktree: &Path) -> Result<Value> {
    let root = workbench::git_root(worktree)?;
    let main = main_worktree(&root);
    workbench::require(main != root, "This conversation is not in a linked worktree.", 400)?;
    let branch = try_git(&root, &["branch", "--show-current"]);
    workbench::require(!branch.is_empty(), "The worktree is not on a branch.", 400)?;
    workbench::require(
        workbench::git(&root, &["status", "--porcelain=v1", "--untracked-files=no"], 20)?
            .trim()
            .is_empty(),
        "Commit the worktree's changes first: only commits are merged.",
        409,
    )?;
    let target = try_git(&main, &["branch", "--show-current"]);
    workbench::require(!target.is_empty(), "The main folder is not on a branch.", 409)?;
    workbench::require(
        target != branch,
        "The main folder has this branch checked out already.",
        409,
    )?;
    workbench::require(
        workbench::git(&main, &["status", "--porcelain=v1", "--untracked-files=no"], 20)?
            .trim()
            .is_empty(),
        format!(
            "The main folder ({}) has uncommitted changes. Commit or stash them, then merge again.",
            main.display()
        ),
        409,
    )?;
    let out = match workbench::git(&main, &["merge", "--no-ff", "--no-edit", &branch], 120) {
        Ok(out) => out,
        Err(exc) => {
            let _ = try_git(&main, &["merge", "--abort"]);
            bail!(WorkbenchError::new(
                format!(
                    "The merge into {target} conflicts, so it was undone; nothing changed in {}. \
                     Merge in a terminal to resolve it.\n\n{exc}",
                    main.display()
                ),
                409,
                "workbench",
            ));
        }
    };
    Ok(json!({
        "output": out,
        "into": target,
        "main": main.to_string_lossy(),
        "branch": branch,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn run_git(cwd: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed in {}", cwd.display());
    }

    fn git_out(cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git").args(args).current_dir(cwd).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn init_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        run_git(dir, &["init", "-b", "main"]);
        run_git(dir, &["config", "user.name", "Test"]);
        run_git(dir, &["config", "user.email", "test@example.invalid"]);
        run_git(dir, &["config", "commit.gpgsign", "false"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        run_git(dir, &["add", "."]);
        run_git(dir, &["commit", "-m", "initial"]);
    }

    fn base_summary() -> Value {
        json!({
            "repo": true, "branch": "feature", "changes": 0, "remote": "origin",
            "upstream": "origin/x", "ahead": 0, "behind": 0, "default": "main", "pr": Value::Null,
        })
    }

    fn with_state(overrides: Value) -> Value {
        let mut s = base_summary();
        for (k, v) in overrides.as_object().unwrap() {
            s[k] = v.clone();
        }
        s
    }

    #[test]
    fn quick_action_table() {
        let cases: Vec<(Value, Option<&str>)> = vec![
            (json!({"repo": false}), None),
            (json!({"branch": "", "changes": 1}), None),
            (json!({"changes": 2, "remote": ""}), Some("commit")),
            (json!({"changes": 2, "behind": 1}), Some("commit")),
            (json!({"changes": 2, "branch": "main"}), Some("commit-push")),
            (json!({"changes": 2, "branch": "feature"}), Some("commit-push-pr")),
            (
                json!({"changes": 2, "branch": "feature", "pr": {"state": "OPEN"}}),
                Some("commit-push"),
            ),
            (json!({"behind": 3}), Some("pull")),
            (json!({"behind": 3, "ahead": 1}), None),
            (json!({"ahead": 1, "branch": "main"}), Some("push")),
            (json!({"ahead": 1, "branch": "feature"}), Some("push-pr")),
            (
                json!({"branch": "feature", "pr": {"state": "OPEN"}}),
                Some("view-pr"),
            ),
            (json!({"branch": "feature"}), Some("pr")),
            (json!({"branch": "main"}), None),
        ];
        for (state, expected) in cases {
            let found = quick_action(&with_state(state));
            assert_eq!(found.get("action").and_then(Value::as_str), expected, "state: {found}");
            assert!(!found.get("label").unwrap().as_str().unwrap().is_empty());
            assert!(expected.is_some() || found.get("hint").is_some(), "missing hint: {found}");
        }
    }

    #[test]
    fn web_addresses_of_remotes() {
        assert_eq!(web_url("git@github.com:me/proj.git").as_deref(), Some("https://github.com/me/proj"));
        assert_eq!(
            web_url("https://github.com/me/proj.git").as_deref(),
            Some("https://github.com/me/proj")
        );
        assert_eq!(
            web_url("ssh://git@gitlab.example.com:22/team/proj.git").as_deref(),
            Some("https://gitlab.example.com/team/proj")
        );
        assert_eq!(web_url("/some/local/path"), None);
        assert_eq!(web_url("  git@github.com:me/proj  ").as_deref(), Some("https://github.com/me/proj"));
    }

    #[test]
    fn browser_compare_url_encodes_both_refs() {
        let base = "release/#stable";
        let cases = [
            ("fix/#123", "fix%2F%23123"),
            ("feature/100%done", "feature%2F100%25done"),
            ("feature/a&b", "feature%2Fa%26b"),
            ("feature/中文", "feature%2F%E4%B8%AD%E6%96%87"),
        ];
        for (branch, encoded) in cases {
            let url = browser_compare_url("https://github.com/example/project", base, branch);
            assert_eq!(
                url,
                format!("https://github.com/example/project/compare/release%2F%23stable...{encoded}?expand=1")
            );
            assert!(!url.contains('#'), "fragment leak: {url}");
        }
    }

    #[test]
    fn summary_of_a_non_repo_is_repo_false() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(summary(dir.path(), true).unwrap(), json!({"repo": false}));
    }

    #[test]
    fn commit_and_push_from_summary_without_gh() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("project");
        let remote = tmp.path().join("remote.git");
        init_repo(&cwd);
        run_git(&tmp.path().join("remote.git").parent().unwrap(), &["init", "--bare", "-b", "main", remote.to_str().unwrap()]);
        run_git(&cwd, &["remote", "add", "origin", remote.to_str().unwrap()]);
        run_git(&cwd, &["push", "-u", "origin", "main"]);

        std::fs::write(cwd.join("b.txt"), "two\n").unwrap();
        let s = summary(&cwd, false).unwrap();
        assert_eq!(s["branch"], "main");
        assert_eq!(s["changes"], 1);
        assert_eq!(s["changed"], json!(["b.txt"]));
        assert_eq!(s["quick"]["action"], "commit-push");
        assert_eq!(s["default"], "main");
        assert_eq!(s["worktree"], false);

        // an empty message is refused before anything runs
        let err = commit_all(&cwd, "  ").unwrap_err();
        assert!(format!("{err}").contains("Write a commit message."));
        assert_eq!(err.downcast_ref::<WorkbenchError>().unwrap().status, 400);

        commit_all(&cwd, "add b").unwrap();
        push(&cwd).unwrap();
        let log = git_out(&remote, &["log", "--format=%s", "-1"]);
        assert!(log.contains("add b"), "remote log: {log}");

        run_git(&cwd, &["switch", "-c", "feature"]);
        std::fs::write(cwd.join("c.txt"), "three\n").unwrap();
        let s = summary(&cwd, false).unwrap();
        assert_eq!(s["quick"]["action"], "commit-push-pr");

        // fetch looks like GitHub, push goes to the local bare remote: the compare page link comes out
        run_git(&cwd, &["remote", "set-url", "origin", "git@github.com:me/proj.git"]);
        run_git(&cwd, &["remote", "set-url", "--push", "origin", remote.to_str().unwrap()]);
        commit_all(&cwd, "add c").unwrap();
        push(&cwd).unwrap();
        let mut s2 = summary(&cwd, false).unwrap();
        s2["gh"] = json!(false);
        let pr = create_pr_from(&cwd, "", "", &s2, &default_runner).unwrap();
        assert_eq!(pr["url"], "https://github.com/me/proj/compare/main...feature?expand=1");
        assert_eq!(pr["created"], false);
        assert!(git_out(&remote, &["branch"]).contains("feature"));
    }

    #[test]
    fn create_pr_requires_a_non_default_branch() {
        let dir = tempfile::tempdir().unwrap();
        let s = json!({
            "branch": "main", "default": "main", "upstream": "origin/main", "ahead": 0,
            "gh": false, "web": "https://github.com/me/proj",
        });
        let err = create_pr_from(dir.path(), "", "", &s, &default_runner).unwrap_err();
        assert!(format!("{err}").contains("Create a branch for this work first: pull requests go into main."));
    }

    #[test]
    fn create_pr_with_gh_builds_the_cli_args() {
        let dir = tempfile::tempdir().unwrap();
        let s = json!({
            "branch": "feature", "default": "main", "upstream": "origin/feature", "ahead": 0,
            "gh": true, "web": Value::Null,
        });
        let seen: std::sync::Arc<Mutex<Vec<String>>> = Default::default();
        let seen2 = seen.clone();
        let runner = move |_cwd: &Path, args: &[String], _timeout: u64| {
            *seen2.lock().unwrap() = args.to_vec();
            Ok("Creating pull request for feature into main in me/proj\nhttps://github.com/me/proj/pull/3\n".to_string())
        };
        let pr = create_pr_from(dir.path(), "Title", "Body", &s, &runner).unwrap();
        assert_eq!(pr["created"], true);
        assert_eq!(pr["url"], "https://github.com/me/proj/pull/3");
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec!["gh", "pr", "create", "--head", "feature", "--base", "main", "--title", "Title", "--body", "Body"]
        );
    }

    #[test]
    fn pull_request_caches_for_a_minute() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let calls2 = calls.clone();
        let runner = move |_cwd: &Path, _args: &[String], _timeout: u64| {
            calls2.fetch_add(1, Ordering::SeqCst);
            Ok(r#"{"number":7,"url":"https://github.com/me/proj/pull/7","state":"OPEN","title":"T"}"#.to_string())
        };
        let gh = Some(PathBuf::from("/usr/bin/gh"));

        // no gh installed: no call, no result
        assert_eq!(pull_request_with(root, "feature", None, &runner), None);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        // an empty branch never asks
        assert_eq!(pull_request_with(root, "", gh.clone(), &runner), None);

        let first = pull_request_with(root, "feature", gh.clone(), &runner).unwrap();
        assert_eq!(first["number"], 7);
        assert_eq!(first["state"], "OPEN");
        let second = pull_request_with(root, "feature", gh.clone(), &runner).unwrap();
        assert_eq!(second, first);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "second ask must come from the cache");

        forget_pull_request(root, "feature");
        let _ = pull_request_with(root, "feature", gh, &runner);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn branch_name_validation() {
        assert_eq!(branch_name(&json!(" fh/task ")).unwrap(), "fh/task");
        for bad in [json!(42), json!(""), json!("   "), json!("-x"), json!("a".repeat(201))] {
            assert!(branch_name(&bad).is_err(), "should reject {bad}");
        }
        let err = branch_name(&json!("-x")).unwrap_err();
        assert!(format!("{err}").contains("Invalid branch name."));
    }

    #[test]
    fn new_worktree_and_merge_back() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("project");
        let home = tmp.path().join("home");
        init_repo(&cwd);

        let work = new_worktree_at(&cwd, "fh/task", "", &home).unwrap();
        assert_ne!(resolve(&work), resolve(&cwd));
        assert!(work.starts_with(resolve(&home.join("worktrees"))), "worktree under home: {}", work.display());
        assert_eq!(git_out(&work, &["branch", "--show-current"]), "fh/task");

        // the same branch again is a 409
        let err = new_worktree_at(&cwd, "fh/task", "", &home).unwrap_err();
        assert!(format!("{err}").contains("already exists"), "unexpected: {err}");

        let s = summary(&work, false).unwrap();
        assert_eq!(s["worktree"], true);
        assert_eq!(resolve(Path::new(s["main"].as_str().unwrap())), resolve(&cwd));

        std::fs::write(work.join("a.txt"), "from the worktree\n").unwrap();
        let err = merge_back(&work).unwrap_err();
        assert!(format!("{err}").contains("Commit the worktree's changes first"), "unexpected: {err}");

        run_git(&work, &["commit", "-am", "work"]);
        let merged = merge_back(&work).unwrap();
        assert_eq!(merged["into"], "main");
        assert_eq!(merged["branch"], "fh/task");
        assert_eq!(std::fs::read_to_string(cwd.join("a.txt")).unwrap(), "from the worktree\n");

        // merging from the main folder itself is refused
        let err = merge_back(&cwd).unwrap_err();
        assert!(format!("{err}").contains("not in a linked worktree"), "unexpected: {err}");
    }
}

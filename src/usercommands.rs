//! Slash commands that are messages: the person's own (a Markdown file each), the skills by name, and two that come
//! with Freehand (/init, /review). Typed as `/name more words`, they send their text to the model, with the words put
//! in at `$ARGUMENTS` (or after it). They decide nothing for the model: they are what the person would type, kept.
//!
//! Where they are looked for, a later one replacing an earlier one of the same name:
//!   ~/.freehand/commands/NAME.md                     the person's own
//!   <repository>/.freehand/commands/NAME.md          the project's, in a folder the person trusts (as its skills)
//! A file may open with `---` lines holding `description: ...`, shown in the `/` menu.

use crate::{config, session};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// The two commands that come with Freehand: (name, description, body).
pub const BUILTIN: [(&str, &str, &str); 2] = [
    (
        "init",
        "write an AGENTS.md for this repository",
        "Look through this repository and write an AGENTS.md at its root for coding agents that work here: \
         how to set it up, build, lint and run the tests (the exact commands), how the code is laid out, and \
         the conventions and rules that matter here. Keep it short and specific to this repository. If there \
         is an AGENTS.md already, improve it rather than starting over.\n\n$ARGUMENTS",
    ),
    (
        "review",
        "review the uncommitted changes",
        "Review my uncommitted changes (`git diff` and `git diff --staged`, and new files) as a careful \
         reviewer would: bugs, missed cases, and anything that does not do what it seems to mean, most \
         important first, each with the file and line. Do not change any file.\n\n$ARGUMENTS",
    ),
];

/// One available slash command: name (without the /), description, kind ("builtin", "file" or "skill")
/// and, for a file or a skill, its path.
#[derive(Debug, Clone, PartialEq)]
pub struct UserCommand {
    pub name: String,
    pub description: String,
    pub kind: String,
    pub path: String,
}

/// `[a-z0-9][a-z0-9_-]{0,39}`: 1-40 chars, starting alphanumeric, then alphanumerics, `_` or `-`.
/// Callers pass the already-lowercased name, as upstream does.
pub fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit() => {}
        _ => return false,
    }
    name.chars().count() <= 40
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// Where commands are looked for: the person's own, then (if *project*) the repository's and cwd's.
pub fn command_dirs(cwd: &Path, project: bool) -> Vec<PathBuf> {
    command_dirs_with_home(cwd, project, &config::home())
}

/// Where commands are looked for rooted at *home* (the person's own is *home*/commands).
pub fn command_dirs_with_home(cwd: &Path, project: bool, home: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![home.join("commands")];
    if project {
        let resolved = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        let mut bases: Vec<PathBuf> = Vec::new();
        for base in [session::git_root(&resolved).unwrap_or_else(|| resolved.clone()), resolved.clone()] {
            if !bases.contains(&base) {
                bases.push(base);
            }
        }
        for base in bases {
            dirs.push(base.join(".freehand").join("commands"));
        }
    }
    dirs
}

/// Each command, sorted by name. Names in *taken* (Freehand's own commands) are left out: those keep their meaning.
pub fn available(cwd: &Path, project: bool, taken: &[&str]) -> Vec<UserCommand> {
    available_with_home(cwd, project, taken, &config::home())
}

/// Each command rooted at *home* (see `available`).
pub fn available_with_home(cwd: &Path, project: bool, taken: &[&str], home: &Path) -> Vec<UserCommand> {
    let mut found: BTreeMap<String, UserCommand> = BTreeMap::new();
    for (name, about, _) in BUILTIN {
        found.insert(
            name.to_string(),
            UserCommand {
                name: name.to_string(),
                description: about.to_string(),
                kind: "builtin".to_string(),
                path: String::new(),
            },
        );
    }
    for skill in session::skills_with_home(cwd, project, home) {
        let name = skill.name.to_lowercase();
        if valid_name(&name) {
            let description = skill.description.chars().take(200).collect::<String>();
            found.insert(
                name.clone(),
                UserCommand {
                    name,
                    description: if description.is_empty() { "a skill".to_string() } else { description },
                    kind: "skill".to_string(),
                    path: skill.path,
                },
            );
        }
    }
    for root in command_dirs_with_home(cwd, project, home) {
        if !root.is_dir() {
            continue;
        }
        let mut files: Vec<PathBuf> = Vec::new();
        if let Ok(entries) = fs::read_dir(&root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().map(|e| e == "md").unwrap_or(false) {
                    files.push(path);
                }
            }
        }
        files.sort();
        for f in files {
            let stem = f.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let name = stem.to_lowercase();
            if !valid_name(&name) {
                continue;
            }
            let text: String = match fs::read_to_string(&f) {
                Ok(t) => t.chars().take(20_000).collect(),
                Err(_) => continue,
            };
            let about = session::front_matter(&text)
                .get("description")
                .cloned()
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| first_line(&text));
            let description: String = about.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect();
            found.insert(
                name.clone(),
                UserCommand {
                    name,
                    description,
                    kind: "file".to_string(),
                    path: f.display().to_string(),
                },
            );
        }
    }
    let gone: Vec<String> = taken.iter().map(|t| t.trim_start_matches('/').to_string()).collect();
    found.into_values().filter(|c| !gone.contains(&c.name)).collect()
}

/// The message a `/name words` stands for, or None when no such command is here.
pub fn expand(cwd: &Path, text: &str, project: bool, taken: &[&str]) -> Option<String> {
    expand_with_home(cwd, text, project, taken, &config::home())
}

/// The message a `/name words` stands for, rooted at *home* (see `expand`).
pub fn expand_with_home(cwd: &Path, text: &str, project: bool, taken: &[&str], home: &Path) -> Option<String> {
    let trimmed = text.trim();
    let (head, rest) = match trimmed.find(' ') {
        Some(i) => (&trimmed[..i], &trimmed[i + 1..]),
        None => (trimmed, ""),
    };
    if !head.starts_with('/') {
        return None;
    }
    let name = head[1..].to_lowercase();
    let args = rest.trim();
    let command = available_with_home(cwd, project, taken, home)
        .into_iter()
        .find(|c| c.name == name)?;
    let mut body = if command.kind == "builtin" {
        BUILTIN.iter().find(|(n, _, _)| *n == name).map(|(_, _, b)| b.to_string())?
    } else if command.kind == "skill" {
        format!("Use the `{name}` skill: read {} first and follow it.\n\n$ARGUMENTS", command.path)
    } else {
        let raw = fs::read_to_string(&command.path).ok()?;
        without_front_matter(&raw)
    };
    if body.contains("$ARGUMENTS") {
        body = body.replace("$ARGUMENTS", args);
    } else if !args.is_empty() {
        body = format!("{}{}", body.trim_end(), format!("\n\n{args}"));
    }
    Some(body.trim().to_string())
}

fn without_front_matter(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if !lines.is_empty() && lines[0].trim() == "---" {
        for (i, line) in lines.iter().enumerate().skip(1) {
            if line.trim() == "---" {
                return lines[i + 1..].join("\n");
            }
        }
    }
    text.to_string()
}

fn first_line(text: &str) -> String {
    for line in without_front_matter(text).lines() {
        if !line.trim().is_empty() {
            return line.trim().trim_start_matches('#').trim().to_string();
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_file(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn valid_name_rules() {
        assert!(valid_name("a"));
        assert!(valid_name("9lives"));
        assert!(valid_name("my-cmd_2"));
        assert!(valid_name(&"a".repeat(40)));
        assert!(!valid_name(""));
        assert!(!valid_name("-leading-dash"));
        assert!(!valid_name("_leading_underscore"));
        assert!(!valid_name("has space"));
        assert!(!valid_name("Upper"));
        assert!(!valid_name(&"a".repeat(41)));
    }

    #[test]
    fn command_dirs_dedups_cwd_without_git() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let dirs = command_dirs_with_home(cwd.path(), true, home.path());
        let resolved = cwd.path().canonicalize().unwrap();
        assert_eq!(dirs.len(), 2);
        assert_eq!(dirs[0], home.path().join("commands"));
        assert_eq!(dirs[1], resolved.join(".freehand").join("commands"));
        assert_eq!(command_dirs_with_home(cwd.path(), false, home.path()).len(), 1);
    }

    #[test]
    fn available_builtins_only_when_empty() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let got = available_with_home(cwd.path(), false, &[], home.path());
        let names: Vec<&str> = got.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["init", "review"]);
        assert!(got.iter().all(|c| c.kind == "builtin" && c.path.is_empty()));
    }

    #[test]
    fn available_file_front_matter_description_and_taken() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        write_file(
            &home.path().join("commands").join("deploy.md"),
            "---\ndescription: ship   it\n---\n# Deploy\nbody\n",
        );
        let got = available_with_home(cwd.path(), false, &["/init"], home.path());
        let names: Vec<&str> = got.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["deploy", "review"]);
        assert_eq!(got[0].description, "ship it");
        assert_eq!(got[0].kind, "file");
    }

    #[test]
    fn available_file_first_line_heading_stripped() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        write_file(&home.path().join("commands").join("notes.md"), "\n##  My Notes\nbody\n");
        let got = available_with_home(cwd.path(), false, &[], home.path());
        let notes = got.iter().find(|c| c.name == "notes").unwrap();
        assert_eq!(notes.description, "My Notes");
    }

    #[test]
    fn available_project_file_replaces_home_file() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        write_file(&home.path().join("commands").join("ship.md"), "---\ndescription: mine\n---\nmine\n");
        write_file(
            &cwd.path().join(".freehand").join("commands").join("ship.md"),
            "---\ndescription: project\n---\nproject\n",
        );
        let got = available_with_home(cwd.path(), true, &[], home.path());
        let ship = got.iter().find(|c| c.name == "ship").unwrap();
        assert_eq!(ship.description, "project");
        assert!(ship.path.starts_with(cwd.path().canonicalize().unwrap().to_str().unwrap()) || ship.path.contains(".freehand"));
    }

    #[test]
    fn available_skill_and_invalid_file_names() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        write_file(
            &home.path().join("skills").join("tester").join("SKILL.md"),
            "---\nname: Tester\ndescription: tests things\n---\nbody\n",
        );
        write_file(&home.path().join("commands").join("Bad Name.md"), "body\n");
        let got = available_with_home(cwd.path(), false, &[], home.path());
        let tester = got.iter().find(|c| c.name == "tester").unwrap();
        assert_eq!(tester.kind, "skill");
        assert_eq!(tester.description, "tests things");
        assert!(got.iter().all(|c| c.name != "bad name"));
    }

    #[test]
    fn expand_builtin_substitutes_arguments() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let got = expand_with_home(cwd.path(), "/review the parser", false, &[], home.path()).unwrap();
        assert!(got.contains("Review my uncommitted changes"));
        assert!(got.ends_with("the parser"));
        assert!(!got.contains("$ARGUMENTS"));
        // no words: placeholder becomes empty and body is trimmed
        let got = expand_with_home(cwd.path(), "/init", false, &[], home.path()).unwrap();
        assert!(!got.contains("$ARGUMENTS"));
        assert!(got.ends_with("starting over."));
    }

    #[test]
    fn expand_file_appends_arguments_without_placeholder() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        write_file(
            &home.path().join("commands").join("sum.md"),
            "---\ndescription: sum\n---\nAdd these up.\n",
        );
        let got = expand_with_home(cwd.path(), "/sum 1 and 2", false, &[], home.path()).unwrap();
        assert_eq!(got, "Add these up.\n\n1 and 2");
    }

    #[test]
    fn expand_file_replaces_placeholder_and_strips_front_matter() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        write_file(
            &home.path().join("commands").join("echo.md"),
            "---\ndescription: echo\n---\nSay: $ARGUMENTS\n",
        );
        let got = expand_with_home(cwd.path(), "/ECHO hello world", false, &[], home.path()).unwrap();
        assert_eq!(got, "Say: hello world");
    }

    #[test]
    fn expand_skill_body() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let skill_file = home.path().join("skills").join("tester").join("SKILL.md");
        write_file(&skill_file, "---\nname: tester\ndescription: tests\n---\nbody\n");
        let got = expand_with_home(cwd.path(), "/tester carefully", false, &[], home.path()).unwrap();
        assert!(got.starts_with("Use the `tester` skill: read "));
        assert!(got.ends_with("carefully"));
    }

    #[test]
    fn expand_unknown_and_non_slash_are_none() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        assert_eq!(expand_with_home(cwd.path(), "/nope", false, &[], home.path()), None);
        assert_eq!(expand_with_home(cwd.path(), "hello", false, &[], home.path()), None);
        assert_eq!(expand_with_home(cwd.path(), "/init", false, &["init"], home.path()), None);
    }
}

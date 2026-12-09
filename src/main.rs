use clap::{Parser, Subcommand};
use freehand::agent::Agent;
use freehand::mcp;
use freehand::session;
use freehand::{auth, config};
use serde_json::Value;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(name = "freehand", version, about = "A Rust implementation of Freehand", disable_help_subcommand = true)]
struct Cli {
    /// Run one task and exit.
    #[arg(short = 'p', long = "prompt", value_name = "TEXT")]
    prompt: Option<String>,
    /// Alias for --prompt.
    #[arg(short = 'm', long = "message", value_name = "TEXT")]
    message: Option<String>,
    /// Session id/path to resume (defaults to the latest session in this cwd).
    #[arg(short = 'r', long = "resume", value_name = "SESSION")]
    resume: Option<String>,
    /// Start a new session even if one exists for this cwd.
    #[arg(long)]
    new: bool,
    /// Override the model for this session.
    #[arg(long)]
    model: Option<String>,
    /// Working directory for bash commands.
    #[arg(long)]
    workdir: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Sign in with a ChatGPT account, or write an API-key profile.
    Login {
        #[arg(long)]
        api_key: Option<String>,
        #[arg(long, value_name = "KIND", help = "api_key or chatgpt")]
        auth: Option<String>,
        #[arg(long)]
        api_base: Option<String>,
        #[arg(long)]
        model: Option<String>,
    },
    /// List sessions for this directory (or --all).
    Sessions {
        #[arg(long)]
        all: bool,
    },
    /// Print a session transcript.
    Transcript {
        session: String,
    },
    /// Show or set one persisted setting.
    Config {
        key: Option<String>,
        value: Option<String>,
    },
    /// Print runtime paths.
    Paths,
    /// MCP server management.
    Mcp {
        #[command(subcommand)]
        command: McpCommand,
    },
    /// ACP v1 agent over stdio for editors and other clients.
    Acp {
        #[arg(long = "session-model")]
        session_model: Option<String>,
        #[arg(long = "session-effort")]
        session_effort: Option<String>,
        #[arg(long)]
        provider: Option<String>,
        #[arg(long = "api-base")]
        api_base: Option<String>,
        #[arg(long = "api-key-env")]
        api_key_env: Option<String>,
    },
}

#[derive(Subcommand)]
enum McpCommand {
    /// List configured MCP servers.
    Servers,
    /// Describe an MCP server (command/URL).
    Describe {
        name: String,
    },
    /// List tools exposed by an MCP server.
    Tools {
        name: String,
    },
    /// Call a tool on an MCP server.
    Call {
        name: String,
        tool: String,
        #[arg(value_name = "ARGS_JSON")]
        args: Option<String>,
    },
    /// Run a server's persistent daemon (internal; spawned by persistent clients).
    #[command(name = "_daemon", hide = true)]
    Daemon {
        name: String,
    },
}

fn main() {
    if let Err(e) = real_main() {
        eprintln!("freehand: {e:#}");
        std::process::exit(1);
    }
}

fn real_main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    if let Some(command) = cli.command {
        return match command {
            Commands::Login { api_key, auth, api_base, model } => {
                let out = auth::login(api_key, auth, api_base, model)?;
                println!("{}", serde_json::to_string_pretty(&out)?);
                Ok(())
            }
            Commands::Sessions { all } => {
                let cwd = std::env::current_dir()?;
                let sessions = session::list_sessions(if all { None } else { Some(&cwd) })?;
                for path in sessions {
                    println!("{}\t{}", session::session_id(&path), session::title(&path));
                }
                Ok(())
            }
            Commands::Transcript { session } => {
                let path = session::resolve(&session)?;
                let data = freehand::util::read_json(&path.join("transcript.json"))?
                    .unwrap_or_else(|| serde_json::json!({"items": []}));
                println!("{}", serde_json::to_string_pretty(&data)?);
                Ok(())
            }
            Commands::Config { key, value } => {
                let mut settings = session::read_settings()?;
                match (key, value) {
                    (Some(key), Some(value)) => {
                        settings[key] = serde_json::from_str(&value).unwrap_or_else(|_| Value::String(value));
                        session::write_settings(&settings)?;
                    }
                    (Some(key), None) => println!("{}", settings.get(&key).cloned().unwrap_or(Value::Null)),
                    (None, _) => println!("{}", serde_json::to_string_pretty(&settings)?),
                }
                Ok(())
            }
            Commands::Paths => {
                println!("home: {}", config::home().display());
                println!("sessions: {}", session::sessions_dir().display());
                Ok(())
            }
            Commands::Acp { session_model, session_effort, provider, api_base, api_key_env } => {
                let mut overrides = serde_json::Map::new();
                if let Some(v) = session_model {
                    overrides.insert("model".to_string(), Value::String(v));
                }
                if let Some(v) = session_effort {
                    overrides.insert("reasoning_effort".to_string(), Value::String(v));
                }
                if let Some(v) = provider {
                    overrides.insert("provider".to_string(), Value::String(v));
                }
                if let Some(v) = api_base {
                    overrides.insert("api_base".to_string(), Value::String(v));
                }
                if let Some(v) = api_key_env {
                    overrides.insert("api_key_env".to_string(), Value::String(v));
                }
                let overrides = if overrides.is_empty() {
                    None
                } else {
                    Some(Value::Object(overrides))
                };
                std::process::exit(freehand::acp::run(
                    overrides,
                    std::sync::Arc::new(freehand::control::RealControllerFactory),
                ));
            }
            Commands::Mcp { command } => match command {
                McpCommand::Servers => {
                    let settings = session::read_settings()?;
                    for (name, spec) in mcp::servers(&settings) {
                        println!("{}\t{}", name, mcp::describe(&spec));
                    }
                    Ok(())
                }
                McpCommand::Describe { name } => {
                    let settings = session::read_settings()?;
                    let spec = settings
                        .get("mcp_servers")
                        .and_then(Value::as_object)
                        .and_then(|m| m.get(&name))
                        .ok_or_else(|| anyhow::anyhow!("MCP server not found: {name}"))?;
                    println!("{}", mcp::describe(spec));
                    Ok(())
                }
                McpCommand::Tools { name } => {
                    let settings = session::read_settings()?;
                    let spec = settings
                        .get("mcp_servers")
                        .and_then(Value::as_object)
                        .and_then(|m| m.get(&name))
                        .ok_or_else(|| anyhow::anyhow!("MCP server not found: {name}"))?;
                    let mut client = freehand::acp_mcp::open_client(&name, spec, mcp::TIMEOUT_S)?;
                    let tools = client.tools()?;
                    for t in tools {
                        let tname = t.get("name").and_then(Value::as_str).unwrap_or("?");
                        let desc = t.get("description").and_then(Value::as_str).unwrap_or("");
                        println!("{}\t{}", tname, desc);
                    }
                    client.close();
                    Ok(())
                }
                McpCommand::Call { name, tool, args } => {
                    let settings = session::read_settings()?;
                    let spec = settings
                        .get("mcp_servers")
                        .and_then(Value::as_object)
                        .and_then(|m| m.get(&name))
                        .ok_or_else(|| anyhow::anyhow!("MCP server not found: {name}"))?;
                    let mut client = freehand::acp_mcp::open_client(&name, spec, mcp::TIMEOUT_S)?;
                    let arguments = args
                        .as_deref()
                        .map(|s| serde_json::from_str(s).map_err(|e| anyhow::anyhow!("invalid args JSON: {e}")))
                        .transpose()?
                        .unwrap_or_else(|| Value::Object(Default::default()));
                    let result = client.call(&tool, &arguments)?;
                    println!("{}", mcp::result_text(&result, None));
                    client.close();
                    Ok(())
                }
                McpCommand::Daemon { name } => {
                    let settings = session::read_settings()?;
                    let known = mcp::servers(&settings);
                    let spec = match known.iter().find(|(n, _)| n == &name) {
                        Some((_, spec)) => spec.clone(),
                        None => {
                            let names: Vec<&str> = known.iter().map(|(n, _)| n.as_str()).collect();
                            if names.is_empty() {
                                eprintln!("No MCP server is called '{name}'; none is set up (`freehand mcp add`).");
                            } else {
                                eprintln!("No MCP server is called '{name}'; there are: {}.", names.join(", "));
                            }
                            std::process::exit(2);
                        }
                    };
                    #[cfg(unix)]
                    std::process::exit(mcp::serve_daemon(&name, &spec, mcp::DAEMON_IDLE_S));
                    #[cfg(not(unix))]
                    {
                        let _ = &spec;
                        std::process::exit(1);
                    }
                }
            },
        };
    }

    let cwd = match cli.workdir {
        Some(ref p) => p.canonicalize().unwrap_or_else(|_| p.clone()),
        None => std::env::current_dir()?,
    };
    let root = match cli.resume {
        Some(ref id) => session::resolve(id)?,
        None if !cli.new => match session::latest_for_cwd(&cwd)? {
            Some(path) => path,
            None => session::new_session(&cwd)?,
        },
        None => session::new_session(&cwd)?,
    };
    let mut agent = Agent::new(&root);
    agent.load_config();
    if let Some(model) = cli.model {
        agent.cfg.model = model;
        agent.save_config()?;
    }
    if let Some(ref workdir) = cli.workdir {
        agent.cfg.workdir = cwd.display().to_string();
        let _ = workdir;
    }
    if let Some(task) = cli.prompt.or(cli.message) {
        agent.api_key_override = auth::credentials(&agent.cfg)?.0;
        let result = agent.run_with_task(&task)?;
        println!("{}", result.1);
        return Ok(());
    }
    interactive(agent)
}

trait AgentExtras {
    fn save_config(&self) -> anyhow::Result<()>;
    fn run_with_task(&mut self, task: &str) -> anyhow::Result<(String, String)>;
}

impl AgentExtras for Agent {
    fn save_config(&self) -> anyhow::Result<()> {
        let mut value = serde_json::to_value(&self.cfg)?;
        if let Some(obj) = value.as_object_mut() {
            obj.remove("api_key_env");
            if let Some(env) = &self.cfg.api_key_env {
                obj.insert("api_key_env".into(), Value::String(env.clone()));
            }
        }
        freehand::util::write_json(&self.h.join("config.json"), &value)?;
        Ok(())
    }

    fn run_with_task(&mut self, task: &str) -> anyhow::Result<(String, String)> {
        let _ = self.start();
        self.items.push(freehand::provider::user(self.provider, task));
        self.save_transcript(true);
        let (status, summary) = self.run_turn(false);
        self.finish(&status, &summary);
        Ok((status, summary))
    }
}

fn interactive(mut agent: Agent) -> anyhow::Result<()> {
    let root = agent.h.clone();
    agent.api_key_override = auth::credentials(&agent.cfg)?.0;
    let _ = agent.start();
    println!("Freehand (Rust) — {} · {} · /help for commands", session::session_id(&root), agent.cfg.model);
    loop {
        print!("> ");
        io::stdout().flush()?;
        let mut line = String::new();
        let mut stdin = io::stdin().lock();
        if stdin.read_line(&mut line)? == 0 {
            break;
        }
        drop(stdin);
        let text = line.trim_end_matches('\n');
        if text.is_empty() {
            continue;
        }
        if let Some(command) = text.strip_prefix('/') {
            match command.trim() {
                "help" => {
                    println!("/new  /quit  /exit  /transcript  /model <name>  /status  /resume <id>");
                }
                "quit" | "exit" | "q" => break,
                "new" => {
                    let cwd = std::env::current_dir()?;
                    let new_root = session::new_session(&cwd)?;
                    agent = Agent::new(&new_root);
                    agent.load_config();
                    agent.api_key_override = auth::credentials(&agent.cfg)?.0;
                    let _ = agent.start();
                    println!("new session {}", session::session_id(&new_root));
                }
                "transcript" => {
                    println!("{}", serde_json::to_string_pretty(&serde_json::json!({"items": agent.items}))?);
                }
                "status" => println!("{}", agent.status_line()),
                cmd if cmd.starts_with("model ") => {
                    agent.cfg.model = cmd[6..].trim().to_string();
                    agent.save_config()?;
                    agent.save_transcript(true);
                    println!("model: {}", agent.cfg.model);
                }
                cmd if cmd.starts_with("resume ") => {
                    let path = session::resolve(cmd[7..].trim())?;
                    agent = Agent::new(&path);
                    agent.load_config();
                    agent.api_key_override = auth::credentials(&agent.cfg)?.0;
                    let _ = agent.start();
                    println!("resumed {}", session::session_id(&path));
                }
                other => println!("unknown command /{other}"),
            }
            continue;
        }
        let (status, summary) = match agent.submit(text, vec![], true) {
            Ok(pair) => pair,
            Err(busy) => {
                eprintln!("[harness] {busy}");
                continue;
            }
        };
        println!("{summary}");
        if status == "error" {
            eprintln!("[harness] {summary}");
        }
    }
    agent.save_transcript(true);
    agent.save_meta();
    Ok(())
}

#[allow(dead_code)]
fn _config_path(root: &Path) -> PathBuf {
    root.join("config.json")
}

use clap::{Parser, Subcommand};
use freehand::agent::Agent;
use freehand::cli_cmds;
use freehand::mcp;
use freehand::session;
use freehand::{auth, config};
use serde_json::Value;
use std::fs;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Parser)]
#[command(name = "freehand", version, about = "A Rust implementation of Freehand", disable_help_subcommand = true)]
struct Cli {
    /// Run one task and exit; activity goes to stderr, the final summary to stdout.
    /// `-p -` reads the task from standard input.
    #[arg(short = 'p', long = "print", alias = "prompt", value_name = "TASK")]
    prompt: Option<String>,
    /// Alias for --print.
    #[arg(short = 'm', long = "message", value_name = "TEXT")]
    message: Option<String>,
    /// With -p: print one JSON event per line on stdout (text, tool_start, tool_end, ..., then result).
    #[arg(long)]
    json: bool,
    /// Continue the most recent session in this directory (with -p: TASK is its next message).
    #[arg(short = 'c', long = "continue")]
    cont: bool,
    /// Resume a session by ID (prefix), or pick one from this directory.
    #[arg(short = 'r', long = "resume", value_name = "SESSION", num_args = 0..=1, default_missing_value = "")]
    resume: Option<String>,
    /// With --resume or -c: go on in a copy of the session, leaving it as it was.
    #[arg(long = "fork", alias = "fork-session")]
    fork: bool,
    /// Model for this session.
    #[arg(long)]
    model: Option<String>,
    /// Reasoning effort for this session, among those the model takes (none: thinking off).
    #[arg(long = "effort", value_parser = ["none", "low", "medium", "high", "xhigh", "max"])]
    session_effort: Option<String>,
    /// The model API: OpenAI Responses (default), Anthropic, Copilot, or OpenAI-compatible Chat Completions.
    #[arg(long, value_parser = ["openai-responses", "openai-chat", "anthropic", "copilot"])]
    provider: Option<String>,
    /// API base URL, e.g. https://openrouter.ai/api/v1 for --provider openai-chat.
    #[arg(long = "api-base")]
    api_base: Option<String>,
    /// Environment variable that holds the API key.
    #[arg(long = "api-key-env")]
    api_key_env: Option<String>,
    /// Start a new session even if one exists for this cwd (kept for compatibility; ignored).
    #[arg(long, hide = true)]
    new: bool,
    /// Working directory for bash commands.
    #[arg(long)]
    workdir: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Sign in with a ChatGPT account, or save an API key for a service (`login openai`, ...).
    Login {
        /// Service: chatgpt (the default), copilot, openai, anthropic, vertex, ...
        service: Option<String>,
        #[arg(long)]
        api_key: Option<String>,
        #[arg(long, value_name = "KIND", help = "api_key or chatgpt")]
        auth: Option<String>,
        /// Save a key under this variable's name instead of the service's own.
        #[arg(long = "key-env", value_name = "NAME")]
        key_env: Option<String>,
        /// Make this the provider of new sessions.
        #[arg(long = "default")]
        make_default: bool,
        /// The region of a regional service (bedrock: default AWS_REGION or us-east-1).
        #[arg(long)]
        region: Option<String>,
        /// The resource name in an Azure service's address (azure, azure-claude).
        #[arg(long)]
        resource: Option<String>,
        /// The deployment name an Azure service calls the model by.
        #[arg(long)]
        deployment: Option<String>,
        /// The Google Cloud project of a Vertex AI service (default GOOGLE_CLOUD_PROJECT).
        #[arg(long)]
        project: Option<String>,
        /// Register another ChatGPT account (accepted; the paste-back sign-in always starts fresh).
        #[arg(long = "new-account")]
        new_account: bool,
        /// Local callback port (accepted; the paste-back sign-in uses no listener).
        #[arg(long)]
        port: Option<u16>,
        /// Print the sign-in link instead of opening a browser (the sign-in always prints it).
        #[arg(long = "no-browser")]
        no_browser: bool,
        #[arg(long)]
        api_base: Option<String>,
        #[arg(long)]
        model: Option<String>,
    },
    /// Revoke and remove the ChatGPT sign-in, or remove a saved API key.
    Logout {
        /// Service whose key to remove (default: chatgpt).
        service: Option<String>,
        #[arg(long = "key-env", value_name = "NAME")]
        key_env: Option<String>,
    },
    /// Show the sign-in and which API keys are there.
    Status,
    /// List the models you can use, or sync pricing/context windows from the catalog.
    Models {
        #[arg(long, value_name = "PROVIDER")]
        provider: Option<String>,
        /// Refresh models.json context windows and pricing from the model catalog (models.dev).
        #[arg(long)]
        sync: bool,
        /// Override the catalog JSON URL for --sync.
        #[arg(long = "catalog-url")]
        catalog_url: Option<String>,
    },
    /// List, export or delete sessions.
    Sessions {
        /// list (the default), export or rm.
        #[arg(value_parser = ["list", "export", "rm"])]
        action: Option<String>,
        /// Session ID (a unique prefix is enough) for export/rm.
        id: Option<String>,
        /// List sessions from every directory.
        #[arg(long)]
        all: bool,
        #[arg(long, default_value_t = 30)]
        limit: usize,
        /// Export: write to this file instead of stdout (.html for a web page).
        #[arg(short = 'o', long)]
        output: Option<String>,
        /// Export: a self-contained web page instead of Markdown.
        #[arg(long)]
        html: bool,
        /// rm: do not ask.
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// What each model call of a session was sent and got back.
    Trace {
        /// Session ID (default: the latest session here).
        id: Option<String>,
        /// Print request N exactly as it was sent (JSON).
        #[arg(long)]
        request: Option<i64>,
        /// Rebuild every request and check it against its hash.
        #[arg(long)]
        verify: bool,
        /// --request: write to this file instead of stdout.
        #[arg(short = 'o', long)]
        output: Option<String>,
    },
    /// The skills a session started here would be told about.
    Skills,
    /// Token use: Freehand, and Codex and Claude Code from their local logs.
    Stats {
        /// Period in days (default 7).
        #[arg(long, default_value_t = 7.0)]
        days: f64,
        /// One row per tool and model.
        #[arg(long = "by-model")]
        by_model: bool,
    },
    /// Offline environment and security self-check (no API calls).
    Doctor,
    /// Reclaim disk space under ~/.freehand (old trash, orphan traces, snapshots).
    Gc {
        /// Clean trash and outputs older than this many days (default 30).
        #[arg(long, default_value_t = 30.0)]
        days: f64,
        /// Show what would be removed without deleting anything.
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
    /// Upgrade Freehand (this self-contained binary: replace it with the new release).
    Update,
    /// Live check of a provider or sign-in with a tiny agent run.
    Check {
        /// Service preset (e.g. gemini, deepseek).
        service: Option<String>,
        #[arg(long, value_name = "PROVIDER")]
        provider: Option<String>,
        #[arg(long = "api-base")]
        api_base: Option<String>,
        #[arg(long = "api-key-env")]
        api_key_env: Option<String>,
        /// Model slug (default: preset model, or the check model on ChatGPT).
        #[arg(long)]
        model: Option<String>,
        /// Reasoning effort (default low).
        #[arg(long, default_value = "low", value_parser = ["low", "medium", "high"])]
        effort: String,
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
    /// The interface in a browser window, served to this machine only.
    Web {
        /// Port on 127.0.0.1 (default: any free one).
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// Print the address instead of opening a browser.
        #[arg(long = "no-open")]
        no_open: bool,
        /// For the desktop app: use the background server (or start one) and print its address as one JSON line.
        #[arg(long)]
        background: bool,
        /// The background server itself (internal; spawned by --background).
        #[arg(long, hide = true)]
        daemon: bool,
        /// Print the address as one JSON line and open nothing (what the desktop app uses).
        #[arg(long = "json")]
        json: bool,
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
    /// List the servers in config.json.
    #[command(name = "list", alias = "servers")]
    List,
    /// Add a server: `add NAME -- COMMAND [ARGS...]` or `add NAME --url URL`.
    Add {
        #[arg(value_name = "NAME")]
        name: String,
        /// A server reached over HTTP.
        #[arg(long)]
        url: Option<String>,
        /// A header for --url, NAME=VALUE; ${VAR} is taken from the environment at each call.
        #[arg(long = "header", value_name = "NAME=VALUE")]
        headers: Vec<String>,
        /// A variable for the server's process, NAME=VALUE; ${VAR} is taken from the environment at each call.
        #[arg(long = "env", value_name = "NAME=VALUE")]
        envs: Vec<String>,
        /// Keep a stdio server running in the background across calls (idle timeout 5 min).
        #[arg(long)]
        persistent: bool,
        /// After `--`: the command that starts the server.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "COMMAND")]
        argv: Vec<String>,
    },
    /// Remove a server.
    Remove {
        #[arg(value_name = "NAME")]
        name: String,
    },
    /// Describe an MCP server (command/URL).
    Describe {
        name: String,
    },
    /// A server's tools; with a tool's name, its description and input schema.
    Tools {
        name: String,
        tool: Option<String>,
        /// Every tool with its schema, as JSON.
        #[arg(long)]
        json: bool,
        /// Seconds to wait for the server (default 120).
        #[arg(long, default_value_t = 120.0)]
        timeout: f64,
    },
    /// Call a tool: `call NAME TOOL '{"key": "value"}'` (`-` reads the JSON from stdin).
    Call {
        name: String,
        tool: String,
        #[arg(value_name = "ARGS_JSON", default_value = "{}")]
        arguments: String,
        /// Seconds to wait for the server (default 120).
        #[arg(long, default_value_t = 120.0)]
        timeout: f64,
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
    let raw: Vec<String> = std::env::args().collect();
    let prog = raw.first().cloned().unwrap_or_else(|| "freehand".to_string());
    let (rest, first) = first_message(&raw[1.min(raw.len())..]);
    let mut parse_argv = vec![prog];
    parse_argv.extend(rest);
    let cli = Cli::parse_from(parse_argv);
    let task_opt = cli.prompt.clone().or_else(|| cli.message.clone());
    if first.is_some() && task_opt.is_some() {
        eprintln!("error: give the task once: after -p, or as {:?} without -p", first.as_deref().unwrap_or(""));
        std::process::exit(2);
    }
    if !matches!(cli.command, Some(Commands::Web { .. })) {
        if let Err(e) = session::read_settings() {
            eprintln!("{e}");
            std::process::exit(2);
        }
    }
    if let Some(command) = cli.command {
        return match command {
            Commands::Login { service, api_key, auth, key_env, make_default, region, resource, deployment, project, new_account, port, no_browser, api_base, model } => {
                let _ = (new_account, port, no_browser);
                let places: Vec<(String, String)> = [
                    ("region", region),
                    ("resource", resource),
                    ("deployment", deployment),
                    ("project", project),
                ]
                .into_iter()
                .filter_map(|(k, v)| v.map(|v| (k.to_string(), v)))
                .collect();
                let svc = service.as_deref().unwrap_or("chatgpt");
                if svc == "copilot" && key_env.is_none() && api_key.is_none() {
                    // Deviation: Copilot sign-in goes through the official SDK runtime, which this
                    // build does not bundle (the paste-back ChatGPT sign-in and API keys work).
                    eprintln!(
                        "GitHub Copilot sign-in uses the official Copilot SDK runtime, which this Rust build does not \
                         bundle. Use `freehand login` (ChatGPT) or `freehand login openai` (an API key) instead."
                    );
                    std::process::exit(1);
                }
                if cli_cmds::GOOGLE_SERVICES.iter().any(|(s, ..)| *s == svc) && key_env.is_none() {
                    std::process::exit(cli_cmds::cmd_login_google(svc, &places));
                }
                if key_env.is_some() || cli_cmds::key_service(svc).is_some() {
                    std::process::exit(cli_cmds::cmd_login_key(
                        svc,
                        key_env.as_deref(),
                        api_key,
                        make_default,
                        &places,
                    ));
                }
                let out = auth::login(api_key, auth, api_base, model)?;
                println!("{}", serde_json::to_string_pretty(&out)?);
                Ok(())
            }
            Commands::Logout { service, key_env } => {
                std::process::exit(cli_cmds::cmd_logout(
                    service.as_deref().unwrap_or("chatgpt"),
                    key_env.as_deref(),
                ));
            }
            Commands::Status => {
                std::process::exit(cli_cmds::cmd_status());
            }
            Commands::Models { provider, sync, catalog_url } => {
                std::process::exit(cli_cmds::cmd_models(provider.as_deref(), sync, catalog_url.as_deref()));
            }
            Commands::Sessions { action, id, all, limit, output, html, yes } => {
                std::process::exit(cli_cmds::cmd_sessions(
                    action.as_deref(),
                    id.as_deref(),
                    all,
                    limit,
                    output.as_deref(),
                    html,
                    yes,
                ));
            }
            Commands::Trace { id, request, verify, output } => {
                std::process::exit(cli_cmds::cmd_trace(id.as_deref(), request, verify, output.as_deref()));
            }
            Commands::Skills => {
                std::process::exit(cli_cmds::cmd_skills());
            }
            Commands::Stats { days, by_model } => {
                std::process::exit(cli_cmds::cmd_stats(days, by_model));
            }
            Commands::Doctor => {
                std::process::exit(cli_cmds::cmd_doctor());
            }
            Commands::Gc { days, dry_run } => {
                std::process::exit(cli_cmds::cmd_gc(days, dry_run));
            }
            Commands::Update => {
                std::process::exit(cli_cmds::cmd_update());
            }
            Commands::Check { service, provider, api_base, api_key_env, model, effort } => {
                std::process::exit(cli_cmds::cmd_check(
                    service.as_deref(),
                    provider.as_deref(),
                    api_base.as_deref(),
                    api_key_env.as_deref(),
                    model.as_deref(),
                    &effort,
                ));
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
            Commands::Web { port, no_open, background, daemon, json } => {
                let cwd = std::env::current_dir()?;
                if daemon {
                    freehand::daemon::serve(&cwd)?;
                    return Ok(());
                }
                if background {
                    match freehand::daemon::ensure(&cwd) {
                        Ok(value) => {
                            println!("{}", serde_json::to_string(&value)?);
                            return Ok(());
                        }
                        Err(err) => {
                            eprintln!("{err}");
                            std::process::exit(1);
                        }
                    }
                }
                let server = match freehand::server::WebServer::bind(&cwd, port) {
                    Ok(server) => server,
                    Err(err) => {
                        eprintln!("Could not listen on 127.0.0.1:{port} ({err}).");
                        std::process::exit(1);
                    }
                };
                let url = server.address();
                if json {
                    println!("{}", serde_json::json!({"url": url, "version": freehand::VERSION}));
                } else {
                    println!(
                        "Freehand {} is at {url}\nIt answers this machine only, and only someone with this address. Ctrl-C stops it.",
                        freehand::VERSION
                    );
                    if !no_open {
                        open_browser(&url);
                    }
                }
                freehand::server::install_signal_shutdown(server.shutdown_flag());
                server.serve();
                server.close();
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
                McpCommand::List => {
                    let settings = session::read_settings()?;
                    let known = known_mcp_servers(&settings, true);
                    if known.is_empty() {
                        println!(
                            "No MCP servers. Add one with `freehand mcp add NAME -- COMMAND [ARGS...]` or \
                             `freehand mcp add NAME --url URL`."
                        );
                    }
                    for (name, spec) in known {
                        let label = if spec.get("_acp_socket").is_some() {
                            "ACP session server".to_string()
                        } else {
                            mcp::describe(&spec)
                        };
                        let tag = if spec.get("persistent") == Some(&Value::Bool(true)) { " (persistent)" } else { "" };
                        println!("{name}  {label}{tag}");
                    }
                    Ok(())
                }
                McpCommand::Add { name, url, headers, envs, persistent, argv } => {
                    std::process::exit(cli_cmds::mcp_add(
                        &name,
                        url.as_deref(),
                        &headers,
                        &envs,
                        persistent,
                        &argv,
                    ));
                }
                McpCommand::Remove { name } => {
                    std::process::exit(cli_cmds::mcp_remove(&name));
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
                McpCommand::Tools { name, tool, json, timeout } => {
                    let settings = session::read_settings()?;
                    let spec = mcp_spec_or_exit(&settings, &name, true);
                    let mut client = freehand::acp_mcp::open_client(&name, &spec, timeout)?;
                    let tools = client.tools()?;
                    if json {
                        println!("{}", serde_json::to_string_pretty(&tools)?);
                    } else if let Some(tool_name) = &tool {
                        match tools.iter().find(|t| t.get("name").and_then(Value::as_str) == Some(tool_name.as_str())) {
                            Some(t) => {
                                println!(
                                    "{}\n{}\n\nInput schema:\n{}",
                                    t.get("name").and_then(Value::as_str).unwrap_or(""),
                                    t.get("description").and_then(Value::as_str).unwrap_or("").trim(),
                                    serde_json::to_string_pretty(t.get("inputSchema").unwrap_or(&Value::Null))?
                                );
                            }
                            None => {
                                let names: Vec<String> = tools
                                    .iter()
                                    .filter_map(|t| t.get("name").and_then(Value::as_str).map(String::from))
                                    .collect();
                                eprintln!("{name} has no tool {tool_name:?}; it has: {}.", names.join(", "));
                                client.close();
                                std::process::exit(1);
                            }
                        }
                    } else {
                        for t in &tools {
                            let first = t
                                .get("description")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim()
                                .lines()
                                .next()
                                .unwrap_or("");
                            println!(
                                "{}\t{}",
                                t.get("name").and_then(Value::as_str).unwrap_or("?"),
                                first.chars().take(160).collect::<String>()
                            );
                        }
                        if tools.is_empty() {
                            println!("{name} offers no tools.");
                        }
                    }
                    client.close();
                    Ok(())
                }
                McpCommand::Call { name, tool, arguments, timeout } => {
                    let settings = session::read_settings()?;
                    let spec = mcp_spec_or_exit(&settings, &name, true);
                    let text = if arguments == "-" {
                        let mut buf = String::new();
                        std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)?;
                        buf
                    } else {
                        arguments
                    };
                    let trimmed = if text.trim().is_empty() { "{}" } else { text.trim() };
                    let parsed: Value = match serde_json::from_str(trimmed) {
                        Ok(v) => v,
                        Err(e) => {
                            eprintln!("The arguments are not valid JSON ({e}).");
                            std::process::exit(2);
                        }
                    };
                    if !parsed.is_object() {
                        eprintln!("The arguments must be a JSON object, e.g. '{{\"path\": \"README.md\"}}'.");
                        std::process::exit(2);
                    }
                    let mut client = freehand::acp_mcp::open_client(&name, &spec, timeout)?;
                    let result = client.call(&tool, &parsed)?;
                    println!("{}", mcp::result_text(&result, None));
                    client.close();
                    if result.get("isError") == Some(&Value::Bool(true)) {
                        std::process::exit(1);
                    }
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
    let _ = cli.new;
    let mut overrides = serde_json::Map::new();
    if let Some(v) = &cli.model {
        overrides.insert("model".to_string(), Value::String(v.clone()));
    }
    if let Some(v) = &cli.session_effort {
        overrides.insert("reasoning_effort".to_string(), Value::String(v.clone()));
    }
    if let Some(v) = &cli.provider {
        overrides.insert("provider".to_string(), Value::String(v.clone()));
    }
    if let Some(v) = &cli.api_base {
        overrides.insert("api_base".to_string(), Value::String(v.clone()));
    }
    if let Some(v) = &cli.api_key_env {
        overrides.insert("api_key_env".to_string(), Value::String(v.clone()));
    }
    if cli.provider.as_deref() == Some("openai-chat") && !(cli.api_base.is_some() && cli.model.is_some()) {
        eprintln!(
            "--provider openai-chat needs --api-base and --model (for example --api-base https://openrouter.ai/api/v1 \
             --model <model id> --api-key-env OPENROUTER_API_KEY)."
        );
        std::process::exit(2);
    }
    let resumed_requested = cli.cont || cli.resume.is_some();
    if let Some(effort) = &cli.session_effort {
        if !resumed_requested {
            let mut probe_overrides = overrides.clone();
            probe_overrides.remove("reasoning_effort");
            let probe = session::new_config(&cwd, false, Some(&Value::Object(probe_overrides)));
            let offered = session::model_efforts(&probe, None);
            if !offered.iter().any(|e| e == effort) {
                let model = probe.get("model").and_then(Value::as_str).unwrap_or("");
                if offered.is_empty() {
                    eprintln!("The reasoning effort of {model} cannot be set.");
                } else {
                    eprintln!("{model} takes the reasoning effort {}.", offered.join(", "));
                }
                std::process::exit(2);
            }
        }
    }
    let code = if let Some(task) = task_opt {
        run_print(task, &cwd, &overrides, cli.json, cli.cont, cli.resume.clone())
    } else {
        run_interactive(&cwd, cli.resume.clone(), cli.cont, cli.fork, &overrides, first)
    };
    std::process::exit(code);
}

const COMMAND_NAMES: &[&str] = &[
    "diff", "undo", "copy", "fork", "context", "thinking", "export", "new", "resume", "rename", "status",
    "quit", "model", "effort", "usage", "login", "logout", "mcp", "skills", "theme", "vim", "mouse", "help",
];

const SUBCOMMAND_NAMES: &[&str] = &[
    "login", "logout", "status", "models", "sessions", "trace", "skills", "stats", "doctor", "gc", "update",
    "check", "transcript", "config", "paths", "mcp", "web", "acp",
];

const UNTRUSTED_HEADLESS: &str = "This folder is not trusted, so its AGENTS.md and project skills are left out. \
                                  To load them, run `freehand` here once and trust the folder.";

/// `freehand "fix the failing test"`: a first word that is not a subcommand is the session's first message.
fn first_message(argv: &[String]) -> (Vec<String>, Option<String>) {
    const VALUE_OPTIONS: &[&str] = &[
        "-p", "--print", "--prompt", "-m", "--message", "--model", "--effort", "--provider", "--api-base",
        "--api-key-env", "--workdir",
    ];
    let mut i = 0;
    while i < argv.len() {
        let arg = &argv[i];
        if arg == "--" {
            return (argv.to_vec(), None);
        }
        if arg.starts_with('-') && arg.len() > 1 {
            i += if VALUE_OPTIONS.contains(&arg.as_str()) { 2 } else { 1 };
            if (arg == "--resume" || arg == "-r")
                && i < argv.len()
                && !argv[i].starts_with('-')
                && !SUBCOMMAND_NAMES.contains(&argv[i].as_str())
            {
                i += 1;
            }
            continue;
        }
        if SUBCOMMAND_NAMES.contains(&arg.as_str()) {
            return (argv.to_vec(), None);
        }
        let mut rest = argv.to_vec();
        let message = rest.remove(i);
        return (rest, Some(message));
    }
    (argv.to_vec(), None)
}

/// Warn about connection overrides a resumed session keeps its own of; return the rest.
fn unbound_overrides(overrides: &serde_json::Map<String, Value>) -> serde_json::Map<String, Value> {
    let bound: Vec<&str> = ["provider", "api_base", "api_key_env"]
        .into_iter()
        .filter(|k| overrides.contains_key(*k))
        .collect();
    if !bound.is_empty() {
        let flags: Vec<String> = bound.iter().map(|k| format!("--{}", k.replace('_', "-"))).collect();
        eprintln!("Ignored for a resumed session: {}.", flags.join(", "));
    }
    overrides
        .iter()
        .filter(|(k, _)| !bound.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Headless: one task, activity on stderr, the model's final reply on stdout.
fn run_print(
    task: String,
    cwd: &Path,
    overrides: &serde_json::Map<String, Value>,
    as_json: bool,
    cont: bool,
    resume: Option<String>,
) -> i32 {
    let mut task = task;
    if task.trim() == "-" {
        task = String::new();
        let _ = io::stdin().read_to_string(&mut task);
    }
    if task.trim().is_empty() {
        eprintln!("No task: give it after -p, or use `-p -` and write it to standard input.");
        return 2;
    }
    let mut d: Option<PathBuf> = None;
    if let Some(wanted) = resume.as_deref() {
        if !wanted.is_empty() {
            match session::find(wanted) {
                Some(path) => d = Some(path),
                None => {
                    eprintln!("No single session matches {wanted:?} (see `freehand sessions --all`).");
                    return 2;
                }
            }
        }
    }
    if d.is_none() && (cont || resume.is_some()) {
        let found = session::for_cwd(cwd, false);
        if let Some(entry) = found.first() {
            d = entry.get("path").and_then(Value::as_str).map(PathBuf::from);
        } else {
            eprintln!("No earlier session in this directory; starting a new one.");
        }
    }
    let (rc, summary) = if let Some(dir) = d {
        let filtered = unbound_overrides(overrides);
        run_headless(&dir, as_json, Some(task.trim()), &filtered)
    } else {
        let trusted = session::trust(cwd) == Some(true);
        if !trusted
            && (!session::project_files(cwd).is_empty()
                || session::skills(cwd, true) != session::skills(cwd, false))
        {
            eprintln!("{UNTRUSTED_HEADLESS}");
        }
        let dir = match session::create(Some(cwd), false, Some(&Value::Object(overrides.clone())), true, None) {
            Ok(dir) => dir,
            Err(e) => {
                eprintln!("freehand: {e:#}");
                return 1;
            }
        };
        let mut agent = Agent::new(&dir);
        agent.load_config();
        let cfg_value = freehand::util::read_json(&dir.join("config.json"))
            .ok()
            .flatten()
            .unwrap_or_else(|| Value::Object(Default::default()));
        if let Some(problem) = session::credentials_problem(&cfg_value) {
            freehand::ui::discard(&dir);
            eprintln!("{problem}");
            if as_json {
                println!(
                    "{}",
                    serde_json::json!({"type": "result", "status": "error", "summary": problem})
                );
            }
            return 2;
        }
        let expanded = freehand::usercommands::expand(cwd, task.trim(), trusted, COMMAND_NAMES)
            .unwrap_or_else(|| task.trim().to_string());
        let body = format!("{}{expanded}\n", session::context_block(cwd, trusted, None));
        let _ = fs::write(dir.join("task.md"), body);
        run_headless(&dir, as_json, None, &serde_json::Map::new())
    };
    if !summary.is_empty() {
        if rc == 0 {
            println!("{summary}");
        } else {
            eprintln!("{summary}");
        }
    }
    rc
}

/// Run a session without the interface: a new one works on its task.md; with *message* an earlier one
/// gets that as its next message and ends when the model replies.
fn run_headless(
    dir: &Path,
    as_json: bool,
    message: Option<&str>,
    overrides: &serde_json::Map<String, Value>,
) -> (i32, String) {
    let mut agent = Agent::new(dir);
    agent.log_to_stderr = false;
    agent.load_config();
    let workdir = if agent.cfg.workdir.is_empty() {
        std::env::current_dir().unwrap_or_default()
    } else {
        PathBuf::from(&agent.cfg.workdir)
    };
    freehand::hooks::attach(&mut agent, dir, &workdir);
    let events: Option<Arc<Mutex<freehand::ui::JsonEvents<io::Stdout>>>> = if as_json {
        let mut ev = freehand::ui::JsonEvents::new(io::stdout());
        let id = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        ev.emit(&serde_json::json!({
            "type": "session",
            "schema": freehand::ui::JSON_SCHEMA,
            "id": id,
            "path": dir.display().to_string(),
            "version": freehand::VERSION,
            "resumed": message.is_some(),
        }));
        Some(Arc::new(Mutex::new(ev)))
    } else {
        None
    };
    if let Some(ev) = &events {
        let evc = ev.clone();
        agent.observer = Some(Arc::new(move |kind: &str, data: Value| {
            if let Ok(mut guard) = evc.lock() {
                guard.call(kind, &data);
            }
        }));
    } else {
        let (tw, th) = crossterm::terminal::size().unwrap_or((80, 24));
        let renderer = Arc::new(Mutex::new(freehand::ui::Renderer::new(
            tw.max(20) as usize,
            th.max(4) as usize,
            false,
            "titles",
            &workdir,
        )));
        let rc2 = renderer.clone();
        agent.observer = Some(Arc::new(move |kind: &str, data: Value| {
            if let Ok(mut guard) = rc2.lock() {
                guard.call(kind, &data);
                for line in guard.take_lines() {
                    eprintln!("{line}");
                }
            }
        }));
    }
    let (rc, status, summary) = if let Some(msg) = message {
        agent.start();
        if let Some(model) = overrides.get("model").and_then(Value::as_str) {
            agent.cfg.model = model.to_string();
        }
        if let Some(effort) = overrides.get("reasoning_effort").and_then(Value::as_str) {
            agent.cfg.reasoning_effort = effort.to_string();
        }
        agent.api_key_override = freehand::auth::credentials(&agent.cfg).map(|c| c.0).ok().flatten();
        let mut cfg_value = freehand::util::read_json(&dir.join("config.json"))
            .ok()
            .flatten()
            .unwrap_or_else(|| Value::Object(Default::default()));
        for (k, v) in overrides {
            cfg_value[k] = v.clone();
        }
        if let Some(problem) = session::credentials_problem(&cfg_value) {
            eprintln!("{problem}");
            if let Some(ev) = &events {
                if let Ok(mut guard) = ev.lock() {
                    guard.emit(&serde_json::json!({
                        "type": "result",
                        "status": "error",
                        "summary": problem,
                        "session": dir.display().to_string(),
                    }));
                }
            }
            return (2, String::new());
        }
        let trusted = agent.cfg.extra.get("project_instructions") != Some(&Value::Bool(false));
        let expanded = freehand::usercommands::expand(&workdir, msg, trusted, COMMAND_NAMES)
            .unwrap_or_else(|| msg.to_string());
        match agent.submit(&expanded, vec![], true) {
            Ok((status, summary)) => {
                let rc = if status == "error" || status == "stopped_usage_limit" { 1 } else { 0 };
                (rc, status, summary)
            }
            Err(busy) => {
                eprintln!("{busy}");
                (1, "error".to_string(), busy.to_string())
            }
        }
    } else {
        match agent.run() {
            Ok(rc) => (rc, agent.meta.status.clone(), agent.meta.finish_summary.clone().unwrap_or_default()),
            Err(e) => {
                eprintln!("{e:#}");
                (1, "error".to_string(), String::new())
            }
        }
    };
    if let Some(ev) = &events {
        let meta = &agent.meta;
        let usage = serde_json::json!({
            "model_calls": meta.model_calls,
            "tool_calls": meta.tool_calls,
            "input_tokens": meta.input_tokens,
            "cached_tokens": meta.cached_tokens,
            "cache_write_tokens": meta.cache_write_tokens,
            "output_tokens": meta.output_tokens,
            "cost_usd": meta.cost_usd,
        });
        if let Ok(mut guard) = ev.lock() {
            guard.emit(&serde_json::json!({
                "type": "result",
                "status": status,
                "summary": summary,
                "session": dir.display().to_string(),
                "model": agent.cfg.model,
                "usage": usage,
            }));
        }
        (rc, String::new())
    } else {
        eprintln!("{} · {} · session {}", freehand::ui::status_text(&agent), status, dir.display());
        (rc, summary)
    }
}

/// The first time in a folder: whether the person trusts what is in it.
/// None when they backed out (or the answer could not be recorded).
fn ask_trust(cwd: &Path) -> Option<bool> {
    let rows = vec![
        (
            "Yes, I trust this folder".to_string(),
            "its AGENTS.md and project skills are loaded".to_string(),
        ),
        (
            "No".to_string(),
            "its AGENTS.md and project skills are left out".to_string(),
        ),
    ];
    let subtitle = format!(
        "{}\n Either way, commands run with your permissions: Freehand has no sandbox. \
         Use a container for code you do not trust.",
        session::project_key(cwd)
    );
    let trusted = match freehand::tui::run_select(
        "Do you trust the files in this folder?",
        rows,
        &subtitle,
        0,
        false,
        None,
    ) {
        Some(freehand::tui::SelectOutcome::Pick(Some(0))) => true,
        Some(freehand::tui::SelectOutcome::Pick(_)) => false,
        _ => return None,
    };
    session::set_trust(cwd, trusted).ok()?;
    Some(trusted)
}

fn run_interactive(
    cwd: &Path,
    resume: Option<String>,
    cont: bool,
    fork: bool,
    overrides: &serde_json::Map<String, Value>,
    first: Option<String>,
) -> i32 {
    let tty = unsafe { libc::isatty(0) == 1 };
    if !tty {
        eprintln!("The interactive session needs a terminal; use `freehand -p \"<task>\"` for scripts.");
        return 2;
    }
    let mut d: Option<PathBuf> = None;
    if let Some(wanted) = resume.as_deref() {
        if !wanted.is_empty() {
            match session::find(wanted) {
                Some(path) => d = Some(path),
                None => {
                    eprintln!("No single session matches {wanted:?}.");
                    return 2;
                }
            }
        }
    }
    if d.is_none() && cont {
        let found = session::for_cwd(cwd, true);
        if let Some(entry) = found.first() {
            d = entry.get("path").and_then(Value::as_str).map(PathBuf::from);
        } else {
            eprintln!("No earlier session in this directory; starting a new one.");
        }
    }
    if d.is_none() && resume.as_deref() == Some("") {
        // Bare `--resume`: pick from this directory's sessions; Esc starts a new one.
        let found = session::for_cwd(cwd, true);
        if found.is_empty() {
            eprintln!("No earlier session in this directory; starting a new one.");
        } else if let Some(freehand::tui::SelectOutcome::Pick(Some(i))) = freehand::tui::run_select(
            "Resume a session",
            freehand::ui::session_rows(&found, false),
            "Esc starts a new session",
            0,
            true,
            None,
        ) {
            d = found[i].get("path").and_then(Value::as_str).map(PathBuf::from);
        }
    }
    let resumed = d.is_some();
    if d.is_some() && fork {
        let before = d
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        match session::fork(d.as_ref().expect("session picked")) {
            Ok(new) => {
                let name = new.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                eprintln!("Forked {before} into {name}.");
                d = Some(new);
            }
            Err(e) => {
                eprintln!("freehand: {e:#}");
                return 1;
            }
        }
    }
    let dir = match d {
        Some(path) => path,
        None => {
            if session::trust(cwd).is_none() && ask_trust(cwd).is_none() {
                return 0;
            }
            match session::create(Some(cwd), true, Some(&Value::Object(overrides.clone())), true, None) {
                Ok(path) => path,
                Err(e) => {
                    eprintln!("freehand: {e:#}");
                    return 1;
                }
            }
        }
    };
    let mut agent = Agent::new(&dir);
    agent.log_to_stderr = false;
    agent.load_config();
    if resumed {
        let _ = unbound_overrides(overrides);
        if let Some(model) = overrides.get("model").and_then(Value::as_str) {
            agent.cfg.model = model.to_string();
        }
        if let Some(effort) = overrides.get("reasoning_effort").and_then(Value::as_str) {
            agent.cfg.reasoning_effort = effort.to_string();
        }
    }
    match interactive(agent, first, resumed) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("freehand: {e:#}");
            1
        }
    }
}

trait AgentExtras {
    fn save_config(&self) -> anyhow::Result<()>;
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

}

fn interactive(agent: Agent, first: Option<String>, resumed: bool) -> anyhow::Result<()> {
    if std::env::var_os("FREEHAND_NO_TUI").is_none() {
        return freehand::interactive::run(agent, first, resumed);
    }
    interactive_repl(agent, first)
}

fn interactive_repl(mut agent: Agent, first: Option<String>) -> anyhow::Result<()> {
    let root = agent.h.clone();
    agent.api_key_override = auth::credentials(&agent.cfg)?.0;
    let _ = agent.start();
    println!("Freehand (Rust) — {} · {} · /help for commands", session::session_id(&root), agent.cfg.model);
    if let Some(first) = first {
        let workdir = if agent.cfg.workdir.is_empty() {
            std::env::current_dir()?
        } else {
            PathBuf::from(&agent.cfg.workdir)
        };
        let trusted = agent.cfg.extra.get("project_instructions") != Some(&Value::Bool(false));
        let text = freehand::usercommands::expand(&workdir, &first, trusted, COMMAND_NAMES)
            .unwrap_or(first);
        match agent.submit(&text, vec![], true) {
            Ok((status, summary)) => {
                println!("{summary}");
                if status == "error" {
                    eprintln!("[harness] {summary}");
                }
            }
            Err(busy) => eprintln!("[harness] {busy}"),
        }
    }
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

/// The MCP servers `mcp list/tools/call` act on: inside a session run by an ACP client
/// (`FREEHAND_SESSION` set), the session's bound servers shadow the configured ones (upstream
/// `cmd_mcp`); failing that, the servers in config.json.
fn known_mcp_servers(settings: &Value, acp_aware: bool) -> Vec<(String, Value)> {
    if acp_aware {
        if let Ok(dir) = std::env::var("FREEHAND_SESSION") {
            match freehand::acp_mcp::servers(settings, Path::new(&dir)) {
                Ok(map) => return map.into_iter().collect(),
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
        }
    }
    mcp::servers(settings)
}

/// One named server's spec, or the upstream "no such server" message and exit 2.
fn mcp_spec_or_exit(settings: &Value, name: &str, acp_aware: bool) -> Value {
    let known = known_mcp_servers(settings, acp_aware);
    match known.iter().find(|(n, _)| n == name) {
        Some((_, spec)) => spec.clone(),
        None => {
            if known.is_empty() {
                eprintln!("No MCP server is called {name:?}; none is set up (`freehand mcp add`).");
            } else {
                let names: Vec<&str> = known.iter().map(|(n, _)| n.as_str()).collect();
                eprintln!("No MCP server is called {name:?}; there are: {}.", names.join(", "));
            }
            std::process::exit(2);
        }
    }
}

#[allow(dead_code)]
fn _config_path(root: &Path) -> PathBuf {
    root.join("config.json")
}

fn open_browser(url: &str) {
    let prog = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    let _ = std::process::Command::new(prog)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

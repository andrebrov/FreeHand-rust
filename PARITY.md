# FreeHand Rust — Parity Checklist

Reference upstream: `~/IdeaProjects/finsios/FreeHand-upstream` (clone of https://github.com/microsoft/FreeHand)
Target: `~/IdeaProjects/finsios/FreeHand-rust`

Status key: `done` = implemented in Rust, `partial` = subset implemented, `missing` = not started.

## Upstream modules under `src/freehand/`

| Upstream module | Rust file(s) | Status | Notes |
|---|---|---|---|
| `agent.py` (runtime/) | `src/agent.rs` | partial | Agent loop, Meta, run/run_turn/submit; provider wiring |
| `cli.py` | `src/main.rs` | partial | clap subcommands (Login, Sessions, Transcript, Config, Paths), interactive mode |
| `config.py` | `src/config.rs` | partial | Config::load/Default, Pricing struct |
| `connections.py` | `src/connections.rs` | partial | ProviderInfo/get(), label(), identity(), materialize(), activate(), switch_provider(), credential(), saved_models(); clean_models, validate, service_preset, picker_config() partially implemented; overview, mutate, models() remaining |
| `mcp.py` | `src/mcp.rs` | partial | MCP transport (Stdio, Http), Client, result_text, note; wired into CLI via `mcp servers/describe/tools/call` subcommands |
| `modelmetadata.py` | `src/modelmetadata.rs` | partial | clean(), capabilities(), build(), effort_levels(), build_efforts(), efforts(), bundled()/bundled_efforts(), lookup(); reads bundled model-metadata.json when present |
| `acp.py` | `src/provider.rs` | missing | ACP not implemented |
| `meter.py` / pricing | `src/pricing.rs` | partial | cost(), estimate_cost(), Usage, pricing table |
| `session.py` | `src/session.rs` | partial | new_session, resolve, list_sessions, title, settings, gateway(), gateway_route(), models_cache(), models_stale(), context_window(), model_metadata(), set_title(), auto_titles(), find(), for_cwd(), info(), new_config(), create(), model_changes, fit_effort, model_efforts, trust, project_key |
| `terminals.py` | `src/tools.rs` | partial | bash tool, env filtering, validate_args |
| `prompt.md` | `src/lib.rs` (PROMPT) | done | include_str!("../prompt.md") |
| `__main__.py` | `src/main.rs` | partial | main entry point |
| `server.py` | — | missing | HTTP server not implemented |
| `tui.py` | — | missing | TUI not implemented |
| `ui.py` | — | missing | UI not implemented |
| `web/` | — | missing | Web frontend not implemented |
| `desktop/` | — | missing | Desktop app not implemented |
| `auth` (cli Login) | `src/auth.rs` | partial | ChatGPT OAuth authorize/token/refresh, auth.json |
| `runtime/` (agent harness) | `src/agent.rs` | partial | Core run loop present |

## Rust-specific modules

| Rust module | Status | Notes |
|---|---|---|
| `src/workbench.rs` | done | WorkbenchError, require, endpoint, validate_advanced, ADVANCED settings |
| `src/modelmetadata.rs` | done | clean(), capabilities(), build(), effort_levels(), build_efforts(), efforts(), bundled()/bundled_efforts(), lookup() |
| `src/lib.rs` | done | Crate root, VERSION, PROMPT |
| `src/util.rs` | done | now(), sha(), read/write_json, truncate_middle, estimate_tokens |
| `tests/runtime.rs` | done | Mock HTTP server; 12 tests passing |

## Build/test gates

- `cargo build` — green at every commit
- `cargo test` — green at every commit

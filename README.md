# FreeHand (Rust)

A Rust implementation of the FreeHand model-directed agent harness: a terminal
coding agent that runs a model against your repo with bash/file tools, keeps
every session on disk (transcript, journal, file-change checkpoints), and can
be driven from a full-screen TUI, one-shot print mode, a browser workbench, or
ACP over stdio.

This is a rewrite of the upstream Python implementation with behavioral parity
as the goal: same session/config file formats, same JSON keys, same defaults
and messages. [`PARITY.md`](PARITY.md) is the ledger — what is ported, what is
partial, and every known deviation, module by module.

## Status

Working, but not finished. The CLI, headless `-p` mode, session handling,
snapshots/undo, the HTTP server + web workbench, MCP management, and the
interactive TUI (banner/replay, completion menu, model/resume/effort/thinking/
theme pickers, `/undo`, `/diff`, `/copy`, `/export`, mouse selection) are in.
Known gaps, all tracked in `PARITY.md`:

- the TUI renders plain text — no rich styles or Markdown yet, and `/theme`
  applies at the text level only;
- provider calls stream (Responses/Chat/Anthropic SSE relayed to the agent
  and flushed live in the TUI/`--json`), a running bash command shows its
  output tail live above the input, and the idle footer shows
  model·effort, the hint (or a flash), the context bar and cost, giving
  pieces up in upstream's order as the row narrows, and a classifier
  refusal ends the turn keeping nothing from that response;
- Copilot session execution stays with the upstream Python adapter process
  (there is no Rust Copilot SDK); the pure-logic bridge is ported.

## Build

Requires Rust 1.85 or newer.

```sh
cargo build --release        # binary at target/release/freehand
cargo test                   # unit + integration suites
```

## Quick start

```sh
freehand login               # ChatGPT sign-in, or save an API key (`login openai`, ...)
freehand status              # who is signed in, which keys are saved
freehand                     # interactive session in this directory
freehand "fix the flaky test"  # first message as a task
freehand -p "explain this repo"        # one-shot: summary to stdout, activity to stderr
freehand -p --json "add a README"      # one JSON event per line, then a result line
freehand -c                  # continue the most recent session here
freehand --resume            # pick a session from this directory
freehand --resume <id-prefix> --fork   # continue a copy, leaving the original as it was
```

Providers: OpenAI Responses (default), Anthropic, Copilot, or any
OpenAI-compatible Chat Completions endpoint. Overrides for a session:
`--model`, `--effort` (`none|low|medium|high|xhigh|max`, validated against
what the model takes), `--provider`, `--api-base`, `--api-key-env`,
`--workdir`.

## Subcommands

```
login      ChatGPT sign-in, or save an API key for a service
logout     Revoke/remove a sign-in or saved key
status     Sign-in state and saved keys
models     List usable models; --sync refreshes pricing/context from the catalog
sessions   List, export (HTML/Markdown), or delete sessions
trace      What each model call of a session was sent and got back
skills     Skills a session started here would be told about
stats      Token use: FreeHand plus Codex/Claude Code local logs
doctor     Offline environment/security self-check (no API calls)
gc         Reclaim space under the state dir (trash, orphan traces, snapshots)
update     Replace this self-contained binary with a new release
check      Live provider/sign-in check with a tiny agent run
transcript Print a session transcript
config     Show or set one persisted setting
paths      Print runtime paths
mcp        MCP server management (list/add/remove/tools/call)
web        Browser workbench, served to this machine only
acp        ACP v1 agent over stdio for editors and other clients
```

## Interactive TUI

Slash commands: `/new`, `/resume`, `/rename`, `/fork` (`/branch`), `/status`,
`/transcript`, `/model [name]`, `/effort`, `/thinking`, `/diff`, `/undo`,
`/copy [N|code]`, `/export [path]`, `/usage`, `/skills`, `/mcp`, `/context`,
`/theme`, `/mouse`, `/help`, `/login`, `/logout`, `/quit`. Type `/` or `@` for the completion menu;
`!cmd` runs a shell command whose output the model sees (`!!cmd` keeps it
private). Messages typed while a turn runs queue and send as one follow-up.

Keys: Enter send · Alt+Enter newline · ↑↓/Ctrl-P/N history (and menu) ·
Esc/Ctrl-C stop a running turn · Ctrl-D quit on an empty input ·
PgUp/PgDn and wheel scroll · Ctrl-O fold/unfold commands · Ctrl-L redraw ·
Alt-P switch model · Ctrl-F search the conversation (enter/n older, N newer,
esc close) · Ctrl-R search what you sent (↑ also browses it; history is
kept per project across sessions) · Ctrl-G / Ctrl-X Ctrl-E edit the draft in
`$VISUAL`/`$EDITOR` · Ctrl-V attaches a clipboard image · `?` on an empty input shows the shortcuts
help (↑↓/PgUp/PgDn page it, Esc or typing closes) · Alt+↑↓ jump between your messages ·
drag to select (release copies; double-click selects a word), `/mouse off`
hands selection back to the terminal.

`/undo` checkpoints files before every turn: it lists what would be restored,
confirms, and can put your own later edits back.

Set `FREEHAND_NO_TUI=1` to fall back to the plain REPL.

## Data layout

State lives under `$FREEHAND_HOME` (default `~/.freehand`); credentials
resolve from saved keys, the ChatGPT sign-in, or the provider's
`api_key_env` variable. Configuration layers user settings → project settings
→ explicit per-run overrides; an existing session's `config.json` is
authoritative for that session.

```
$FREEHAND_HOME/
  config.json                 saved keys + user settings
  sessions/<id>/
    config.json               this session's config
    session.json              cwd, created, mode
    transcript.json           {"items": [...]}
    log/journal.jsonl         append-only event journal
    .state/                   locks and snapshot state
  trash/                      sessions deleted from the resume picker (recoverable)
```

## Development

`src/main.rs` is dispatch and headless print mode; `src/cli_cmds.rs` holds
the subcommand implementations. The interactive loop is `src/interactive.rs`
over the ported plain-text pieces in `src/tui.rs` (log, input buffer, pickers)
and `src/ui.rs` (renderer state machine). `src/agent.rs` is the agent loop;
`src/provider.rs` the model clients; `src/session.rs`, `src/snapshots.rs`,
`src/export.rs` own on-disk state; `src/server.rs` + `web/` are the loopback
HTTP workbench; `src/acp_mcp.rs`, `src/control.rs`, `src/daemon.rs` cover
ACP/MCP daemon plumbing.

Tests: `cargo test` (346 unit tests plus binary integration suites). TUI
behavior changes are verified with PTY probes that drive the real binary in a
pseudo-terminal against seeded sessions.

## License

MIT — see [LICENSE](LICENSE).

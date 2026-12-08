# FreeHand Rust — Parity Checklist

Reference upstream: `~/IdeaProjects/finsios/FreeHand-upstream` (clone of https://github.com/microsoft/FreeHand)
Target: `~/IdeaProjects/finsios/FreeHand-rust`

Status key: `done` = implemented in Rust, `partial` = subset implemented, `missing` = not started.

## Upstream modules under `src/freehand/`

| Upstream module | Rust file(s) | Status | Notes |
|---|---|---|---|
| `agent.py` (runtime/) | `src/agent.rs` | partial | Agent loop, Meta, run/run_turn/submit; provider wiring |
| `brand.py` | `src/brand.rs` | done | MARK, ALONG, WIDTH=9, NAME="Freehand", SLOGAN="Give the model a freehand!"; mark(p), slogan(p), banner(p, version, lines, drawn) |
| `cli.py` | `src/main.rs` | partial | clap subcommands (Login, Sessions, Transcript, Config, Paths), interactive mode |
| `config.py` | `src/config.rs` | partial | Config::load/Default, Pricing struct |
| `daemon.py` | `src/daemon.rs` | partial | state_path()/read_state() (+*_at home-rooted variants, truthy url/token required), build_id() (FREEHAND_WEB_BUILD override; executable hash for this build, build_id_at() is upstream's sorted-tree hash), call()/ping() (std-TCP HTTP, bearer auth, chunked decode, HTTP status vs transport errors), ensure()/ensure_with() (reuse same build, keep busy stale, replace idle stale incl. 409/refusal handling, log rotation at 5MB, spawn current_exe `web --daemon` in own session, 45s start wait with log tail), write_state_at()/clear_state_at() (0600 atomic state file from serve()); serve() itself deferred pending server.py — default ensure cannot complete until the `web` subcommand exists |
| `gitflow.py` | `src/gitflow.rs` | done | web_url() (scp-like + https/ssh remotes), default_branch(), pull_request() via `gh pr view` with 60s cache (+pull_request_with runner seam, forget_pull_request()), main_worktree(), summary() (repo/branch/changes/upstream/ahead/behind/changed≤20/web/worktree/gh/branches/pr/quick), quick_action() table, commit_all()/push() (120s timeouts, message truncated to 10k chars), create_pr() (`gh pr create` with --base/--title/--body, else browser compare URL with both refs percent-encoded, safe=""), branch_name(), new_worktree() (check-ref-format, duplicate→409, base verified, ~/.freehand/worktrees/<repo>/, +new_worktree_at home seam), merge_back() (--no-ff into main folder branch, dirty/conflict refusal 409, abort on conflict); adds workbench::run()/git()/git_root() helpers (GIT_* env stripped, GIT_LITERAL_PATHSPECS=1, GIT_TERMINAL_PROMPT=0, 1M-char stdout cap, stderr tail as 409) |
| `inputs.py` | `src/inputs.rs` | done | existing() (expanduser, AM/PM plain-space ↔ U+202F variants), image_file() (literal first, Windows-absolute → wslpath on Linux only, else shell-unescape), is_windows_absolute(), FileIndex (git ls-files -z -co, GENERATED filter, 20k cap; fallback walk skipping SKIP_DIRS/hidden; 15s refresh, dirs set, matches() rank 0–4 with fuzzy subsequence), ProjectHistory (FileHistory format, this-folder-first newest-first, store/load), InputCompleter (slash commands / @file completions as Completion{text,start_position,display}), find_images()/find_images_with() (quoted + unquoted IMAGE_RE matches with the trailing-boundary lookahead checked manually, dedupe, size/validity problems; image_part/image_mime sniffing ported here), image_path(), clipboard_image() (macOS osascript/sips, Linux wl-paste/xclip, 5/10s timeouts), run_shell() (bash -lc in own process group, stdout+stderr merged into one pipe, ShellHandle/stop_shell SIGTERM→SIGKILL group stop, live chunks via shared Arc, truncate_middle), shown_so_far() (last-200-chunks/limit-bytes tail, \r progress collapse); converter/platform seams (find_images_with/image_path_with/image_file_with) replace upstream monkeypatching of sys.platform/subprocess.run; prompt_toolkit Completer/History traits have no Rust counterpart — plain structs/functions instead |
| `connections.py` | `src/connections.rs` | partial | ProviderInfo/get(), label(), identity(), materialize(), activate(), switch_provider(), credential(), saved_models(), clean_models, validate, service_preset, overview, mutate, picker_config(), models() (via ui::list_models + session metadata), discovery_error() implemented; DiscoveryGuidance equivalent is ui::ModelsError::Guidance |
| `hooks.py` | `src/hooks.rs` | done | HookSpec, configured(), run_event() with file-based I/O and timeout polling, attach() wiring; pre_bash/post_bash hooks wired into agent::tool_bash |
| `html_preview.py` | `src/html_preview.rs` | done | HTMLPreviews::url()/close() (lazy loopback listener, grant per root with 128-cap eviction), Host check (403) / non-GET (501), hidden-component/traversal/symlink-escape rejection (404), per-suffix TYPES map, 30MB cap (413), sandboxed CSP headers; std-TCP accept loop instead of ThreadingHTTPServer, asset_max overridable for tests |
| `limits.py` | `src/limits.rs` | done | find_codex()/find_npm() (PATH, node's realpath dir, ~/.local/bin, /opt/homebrew/bin, /usr/local/bin), rpc() JSONL app-server dialog (initialize/id matching, timeout kill), codex_windows() (primary/secondary, clamped used_percent, minutes/resets_at null rules), chatgpt_with() (missing/can_install, error detail truncated to 200, signed_out on 401/unauthorized/not-logged-in/auth, ok with planType via rateLimitsByLimitId.codex or rateLimits fallback), install_codex_with() (fixed `npm install -g @openai/codex`, 300s timeout, last-6-lines/600-char tail), LimitsCache read()/install() (60s cache, install clears); explicit PATH/home/cache/closure seams instead of env mutation; auth::USAGE_URL constant added; workbench limits/limits-install endpoints remain in workbench.py/server.py |
| `mcp.py` | `src/mcp.rs` | partial | MCP transport (Stdio, Http), Client, result_text, note; wired into CLI via `mcp servers/describe/tools/call` subcommands |
| `modelmetadata.py` | `src/modelmetadata.rs` | partial | clean(), capabilities(), build(), effort_levels(), build_efforts(), efforts(), bundled()/bundled_efforts(), lookup(); reads bundled model-metadata.json when present |
| `modelicons.py` | `src/modelicons.rs`, `src/model-icons.json`, `src/model-icons.LICENSE` | done | norm(), base() (dated/latest/:free suffix stripping), build() (model/family maker voting with own-service weight 3 and first-seen tie breaks, heads), index()/icon_for()/icons_for() (longest known model or ≤3-word family scan, brand tries incl. loose maker prefix), svg() slug-validated bundled lookup; bundled JSON + LICENSE copied verbatim from upstream; `/api/model-icons` endpoints themselves live in server.py, not yet ported |
| `acp.py` | `src/provider.rs` | missing | ACP not implemented |
| `meter.py` / pricing | `src/pricing.rs`, `src/ui.rs` | done | cost(), estimate_cost(), Usage, pricing table; pure utilities: blend, oklch, _hex, tint, shimmer, is_dark, hot, ease, bar_width, ramp, spectrum, gradient; Cell struct, Slam class (clock/done/line/edge), bar(), _block(), footer(), stage() animation frames |
| `session.py` | `src/session.rs` | partial | new_session, resolve, list_sessions, title, settings, gateway(), gateway_route(), models_cache(), models_stale(), context_window(), model_metadata(), set_title(), auto_titles(), find(), for_cwd(), info(), new_config(), create(), model_changes, fit_effort, model_efforts, trust, project_key, git_root() (core.fsmonitor=false), front_matter(), skill_dirs()/skills() (SKILL.md discovery, model_invocation flag), all_sessions(); context_block()/environment()/project_files()/user_file()/own_command() not yet ported |
| `snapshots.py` | `src/snapshots.rs` | done | Snapshots class with checkpoint, checkpoint_async, finish, plan, undo, restore_to, restore, restore_paths, preview_restore_to, diff, changes_since; SnapshotError/SnapshotConflict; _literal, _status, _counts; git-backed storage with shared repository, object borrowing, large-file exclusion, file locking; tempdir merge-file for conflict resolution |
| `stats.py` | `src/stats.rs` | done | Totals (+add unpriced tracking), estimate() at base API rates (no long-context tier; built-in table via pricing_for, then cached_pricing() from synced models.json), freehand()/codex()/claude_code() log readers (+_from/_at variants rooted at explicit sessions/dirs for tests), collect()/collect_at(), report() byte-identical to upstream (header, grouping, $ grouping, cached %); CLI `stats` subcommand itself lives in cli.py, not yet ported |
| `suggestions.py` | `src/suggestions.rs` | done | Suggestions (one tool-free background prediction per completed turn, persisted to JSON, pending-on-restart becomes cancelled in memory, cancel(turn), timeout sweep), clean() rejection rules, context() bounded to last 8 public user/assistant texts (3k chars each, 10k serialized), default sender posts exactly one request with `tools: []` via provider::send; blocking-send deviation: an in-flight socket cannot be cut like upstream `agent.cancel()` — stop flag is checked before/after send and late results are discarded as cancelled |
| `terminal_child.py` | `src/bin/terminal_child.rs` | done | Unix-only shim binary: ioctl TIOCSCTTY on stdin, then exec the last argv (shell) with -i; non-unix exits 1 |
| `terminal_theme.py` | `src/terminal_theme.rs` | done | ColorParser (report extraction from the input stream, bracketed-paste protection, partial-report holdback, flush) and ThemeNegotiator (mode-2031 negotiation state machine returning raw writes + decided theme name); prompt_toolkit Vt100Parser wiring has no crossterm counterpart — caller feeds raw chunks and writes returned strings |
| `terminals.py` | `src/tools.rs` | partial | bash tool, env filtering, validate_args |
| `usercommands.py` | `src/usercommands.rs` | done | BUILTIN (/init, /review), command_dirs(), available() (builtins + skills + ~/.freehand/commands/*.md with front-matter or first-line descriptions, taken filtered), expand() ($ARGUMENTS substitution/appending); *_with_home variants for env-free testing |
| `prompt.md` | `src/lib.rs` (PROMPT) | done | include_str!("../prompt.md") |
| `__main__.py` | `src/main.rs` | partial | main entry point |
| `server.py` | — | missing | HTTP server not implemented |
| `style.py` | `src/style.rs`, `src/ui.rs` | done | PALETTES (dark/light with s1..s8 spectrum via _with_spectrum), THEMES, background_theme (OSC 11 RGB decode), detect (named palette → cached OSC 11 ask via ask_background → COLORFGBG → dark), ask_background (unix termios cbreak + poll, restores TCSADRAIN), rich_theme/syntax_theme/pt_style as name→style-spec maps, CJK _words tokeniser (cjk_words). ui::PALETTES re-exports style::PALETTES |
| `tui.py` | `src/tui.rs`, `src/ui.rs` | partial | Pure utility functions ported to src/ui.rs: cwidth, pad, fit, cells, highlight, wrap, ago, duration. ScreenLog state logic (write/splice/scroll/view/search/selection/press/drag/release, OSC+ANSI parse cache), LogConsole (blocks as width->String render closures, starts/marks/drop_from/reflow anchor/redraw_from, owns the ScreenLog), editor_command, copy_to_clipboard (pbcopy/wl-copy/xclip → OSC 52) ported to src/tui.rs; prompt_toolkit Window rendering deferred to ratatui. LogControl, ShellMark, InputBuffer, InputArea classes and picker/select/confirm/secret/ask/wait functions not ported yet |
| `ui.py` | `src/ui.rs` | partial | Standalone functions ported: EFFORTS, ALIASES, GATEWAY_DOC, INDENT, TAIL_LINES, WAIT_NOTE_S, MCP_TIMEOUT_S, PERMISSION_KEYS, DIFF_LINES, REPLAY_STEPS, SCROLLBACK_LINES, IRREGULAR, NOT_VERBS; compaction_note, past_tense, size_text, kfmt, edit_note, viewed_note, cost_text, status_text, context_share, footer_parts, key_text, service_text, plan_text, user_item_text, short_path, command_kind, summary_text, plain_line, paste_lines, bash_parts, tail_lines, said_item. Plus tui.py pure utilities: cwidth, pad, fit, cells, highlight, wrap, ago, duration; plus meter.py pure utilities: blend, tint, shimmer, is_dark, hot, ease, bar_width, ramp, spectrum, gradient. KINDS constant, Deferred class, Commands struct, CommandEntry struct. Tail helpers: label_text, urlparse_host, models_key, models_scope, effort_label, efforts_text, plan_signs, MODELS_FRESH_S/WARM cache, fetch_models/list_models/models_now/warm_models/offered_models/models_reply (typed ModelsError; Copilot bridge branch returns guidance, session.refresh_models models.json side-effect not yet ported), code_blocks, session_rows, JsonEvents (+JSON_SCHEMA), diff_view, discard (+trace_dir_for), file_changes (delegates to snapshots::Snapshots::diff). Renderer class, Interactive class, Markdown rendering classes remaining |
| `web/` | — | missing | Web frontend not implemented |
| `desktop/` | — | missing | Desktop app not implemented |
| `auth` (cli Login) | `src/auth.rs` | partial | ChatGPT OAuth authorize/token/refresh, auth.json |
| `runtime/` (agent harness) | `src/agent.rs` | partial | Core run loop present |

## Remaining upstream modules (not yet started)

Discovered by census of `src/freehand/`; port in size order, smallest first.

| Upstream module | Lines | Status | Notes |
|---|---|---|---|
| `workbench_state.py` | 89 | missing | SQLite UI state (needs rusqlite or equivalent); KEYS allowlist, draft revision seqs, 48MB/96MB limits |
| `copilot_bridge.py` | 296 | missing | Copilot SDK bridge (referenced by ui models discovery) |
| `export.py` | 375 | missing | transcript export |
| `acp.py` | 444 | missing | Agent Client Protocol (listed above against provider.rs) |
| `acp_mcp.py` | 329 | missing | ACP↔MCP bridge |
| `workbench.py` | 774 | partial | HTTP workbench endpoints; `src/workbench.rs` covers WorkbenchError/require/run/git/git_root/endpoint/validate_advanced/ADVANCED only |
| `control.py` | 1134 | missing | control plane |
| `server.py` | 1244 | missing | HTTP server (listed above) |
| `cli.py` remainder | — | partial | beyond current clap subcommands |

## Rust-specific modules

| Rust module | Status | Notes |
|---|---|---|
| `src/workbench.rs` | partial | WorkbenchError, require, run, git, git_root, endpoint, validate_advanced, ADVANCED settings |
| `src/modelmetadata.rs` | done | clean(), capabilities(), build(), effort_levels(), build_efforts(), efforts(), bundled()/bundled_efforts(), lookup() |
| `src/lib.rs` | done | Crate root, VERSION, PROMPT |
| `src/util.rs` | done | now(), sha(), read/write_json, truncate_middle, estimate_tokens |
| `tests/runtime.rs` | done | Mock HTTP server; 12 tests passing |

## Build/test gates

- `cargo build` — green at every commit
- `cargo test` — green at every commit

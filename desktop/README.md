# Freehand Desktop

**A local-first AI workbench with a bundled Freehand CLI.**  
Native macOS (Apple Silicon) and Linux builds. No Python, no uv, no separate install required.

---

## Download

### macOS (Apple Silicon) — v0.1.3
| Format | Size | SHA256 |
|--------|------|--------|
| [Freehand-0.1.3-arm64.dmg](https://github.com/microsoft/FreeHand/releases/download/v0.1.3/Freehand-0.1.3-arm64.dmg) | 125 MB | `pending` |
| [Freehand-0.1.3-arm64-mac.zip](https://github.com/microsoft/FreeHand/releases/download/v0.1.3/Freehand-0.1.3-arm64-mac.zip) | 120 MB | `pending` |

**Install:** Open the DMG, drag Freehand to Applications. First launch: right-click → Open (ad-hoc signed preview).  
**Requires:** macOS 13+ (Ventura or later). Linux: AppImage, .deb, .rpm on GitHub Releases.

> **Note:** Preview builds use the `preview` update channel (includes prereleases). For the `stable` channel, wait for the first signed release.

---

## What is Freehand Desktop?

Freehand Desktop is a lightweight Electron wrapper around `freehand web` — the same local interface you get in a browser, but as a native app with:

- **Dock/Taskbar presence** — badge when a turn finishes in the background
- **Folder picker** — "Open another folder…" opens the system dialog
- **Persistent project memory** — remembers your last project across restarts
- **Native menus** — New Session (`⌘N`), Open Folder (`⌘O`), Go Anywhere (`⌘K`), Settings (`⌘,`)
- **File actions** — Show in Finder, Open in Preview, Download, Copy path (works identically to browser)
- **Self-contained** — bundles `freehand`, `terminal_child`, `acp_mcp_worker` (Rust); zero external deps

```
┌─────────────────────────────────────────────────────────────┐
│  Freehand.app (Electron)                                    │
│  ┌─────────────────────────────────────────────────────┐   │
│  │  freehand web --background                          │   │
│  │  → http://127.0.0.1:<port>/?token=…                 │   │
│  │  (embedded web/ UI, same as browser)                │   │
│  └─────────────────────────────────────────────────────┘   │
│  ┌─────────────────────────────────────────────────────┐   │
│  │  Resources/freehand/                                │   │
│  │  ├── freehand          (14 MB)  — main CLI          │   │
│  │  ├── terminal_child    (424 KB) — integrated PTYs   │   │
│  │  └── acp_mcp_worker    (4.3 MB) — ACP v1 over stdio │   │
│  └─────────────────────────────────────────────────────┘   │
└─────────────────────────────────────────────────────────────┘
```

Sessions, settings, and credentials live in `~/.freehand` — shared with the terminal. A session started in one continues in the other.

---

## Screenshots

> Screenshots require a display environment. Placeholder until CI captures them.

| | |
|---|---|
| **Main window — session list + chat** | **Project sidebar + folder picker** |
| ![session](docs/screenshots/session.png) | ![sidebar](docs/screenshots/sidebar.png) |
| **Command palette (`⌘K`)** | **Settings / Help → Check for updates** |
| ![palette](docs/screenshots/palette.png) | ![settings](docs/screenshots/settings.png) |

*Run `FREEHAND_DESKTOP_SHOT=~/Desktop/freehand.png npm run smoke` from source to capture your own.*

---

## Quick Start (from source)

```bash
# Prerequisites: Node 22.12+, cargo (Rust)
cd desktop
npm ci
npm start                # development window (uses your installed `freehand`)
npm run smoke            # headless smoke test (exits 0 on success)
npm run app              # unpacked app → desktop/dist/mac-arm64/Freehand.app
npm run dist             # installers → desktop/dist/*.dmg, *.zip, AppImage, .deb, .rpm
```

`npm run app` bundles the CLI via `cargo build --release` (3 binaries), copies them to `runtime/freehand/`, then launches the Electron dev build.

---

## Features at a Glance

| Feature | Terminal | Desktop | Notes |
|---------|----------|---------|-------|
| Multi-session tabs | ✅ | ✅ | Shared `~/.freehand/sessions/` |
| Integrated PTY terminals | ✅ | ✅ | `terminal_child` binary |
| ACP v1 (editor clients) | ✅ | ✅ | `acp_mcp_worker` binary |
| Background server (`web --background`) | ✅ | ✅ | Auto-starts, 10-min idle shutdown |
| OAuth (ChatGPT) + API keys | ✅ | ✅ | Shared `auth.json` |
| Model catalog + pricing | ✅ | ✅ | `freehand models` |
| Compaction / rewind / undo | ✅ | ✅ | `src/compaction.rs`, `src/session.rs` |
| Update checker (preview channel) | — | ✅ | `electron-updater` + GitHub Releases |
| macOS notarized / signed | — | 🚧 | Needs Developer ID + CI secrets |

---

## Architecture

- **Electron shell** (`main.js`, `preload.js`, `notice.js`, `updates.js`, `recovery.js`) — ported from upstream Python FreeHand, zero agent logic
- **Rust CLI** — single binary (`freehand`) with subcommands: `login`, `web`, `acp`, `sessions`, `models`, `mcp`, `check`, `doctor`, `gc`, `update`, `stats`, `skills`, `config`, `paths`, `transcript`, `trace`, `status`, `logout`
- **Background HTTP server** — loopback-only, token-authenticated, serves embedded `web/` assets (HTML/JS/CSS/SVG) + JSON API
- **Integrated terminals** — PTY via `terminal_child`, surfaced over WebSocket to the page
- **ACP v1 over stdio** — `freehand acp` for editor integrations (VS Code, Zed, etc.)

---

## Herdr Integration

Freehand registers as a first-class harness in Herdr:

```json
// ~/.config/herdr/fleet-accounts.json
{
  "harness": "freehand",
  "label": "fh1",
  "home": "~/.freehand",
  "owner": "herdr",
  "spare": false,
  "plan": "pro"
}
```

**Capabilities:**
- `herdr agent list` shows freehand agents with model metadata
- `freehand acp` speaks ACP v1 over stdio for editor clients
- `freehand mcp` manages MCP servers (add/list/remove/describe/tools/call)
- Sessions persist across herdr restarts via `~/.freehand/`

```bash
# From a herdr pane or terminal:
freehand --version          # 0.1.3
freehand web --background   # {"url":"http://127.0.0.1:…/?token=…","version":"0.1.3","reused":false,"stale":false}
freehand acp                # ACP v1 over stdio
freehand mcp list           # configured MCP servers
```

---

## Building Installers (for maintainers)

```bash
# macOS (arm64) — on Apple Silicon runner
npm run dist
# → desktop/dist/Freehand-<version>-arm64.dmg
# → desktop/dist/Freehand-<version>-arm64-mac.zip

# Linux x64 — on Ubuntu 24.04
npm run dist
# → desktop/dist/*.AppImage, *.deb, *.rpm
```

**Signing (macOS):** Requires `MAC_CSC_LINK`, `MAC_CSC_KEY_PASSWORD`, `APPLE_API_KEY_CONTENT`, `APPLE_API_KEY_ID`, `APPLE_API_ISSUER` in CI secrets. Workflow verifies notarization before accepting artifacts. Preview builds use `allow_unsigned=true`.

**Icons:** Regenerate from `web/favicon.svg`:
```bash
python3 desktop/scripts/render-icons.py
```

---

## Update Channels

| Channel | Behavior |
|---------|----------|
| **preview** (default) | Checks latest 100 GitHub releases, includes prereleases, compares SemVer |
| **stable** | GitHub latest stable release only, excludes prereleases |

Neither installs an older/equal version. No background polling. Download + install each require confirmation. Running turns/terminals block installation.

---

## Project Structure

```
desktop/
├── main.js                 # Electron main process
├── preload.js              # window.freehandDesktop bridge
├── notice.js / notice.html # In-app completion toast
├── updates.js              # electron-updater (preview/stable channels)
├── recovery.js             # Service Health & Recovery
├── package.json            # electron-builder config
├── build/
│   ├── entitlements.mac.plist
│   ├── icon.png            # Linux/Windows (square)
│   └── icon-mac.png        # macOS (824/1024 with shadow)
├── scripts/
│   ├── bundle-cli.sh       # cargo build --release (3 binaries)
│   ├── dev-app.js          # dev signing flags
│   ├── release-updates.js  # release feed generator
│   └── render-icons.py     # favicon.svg → PNG/ICNS
└── runtime/freehand/       # bundled binaries (gitignored)
    ├── freehand
    ├── terminal_child
    └── acp_mcp_worker
```

---

## Related

- [Workbench Guide](../docs/workbench.md) — all panels, safety/compatibility boundaries
- [Releasing](../docs/releasing.md) — signed release workflow
- [Upstream FreeHand](https://github.com/microsoft/FreeHand) — Python original
- [FreeHand Rust](https://github.com/andrebrov/FreeHand-rust) — this port

---

**Version:** 0.1.3 (preview)  
**License:** MIT  
**Repository:** https://github.com/microsoft/FreeHand
# terminal-use (`tu`)

Headless virtual terminal for AI agents. Binary is called `tu`. See issue #1 for the full project spec.

## Build & Test

```bash
cargo build          # dev build
cargo build --release
cargo test           # run unit tests
cargo fmt --check    # check formatting (CI enforces this)
cargo clippy -- -D warnings  # lint (CI enforces this)
RUSTDOCFLAGS="-Dwarnings" cargo doc --all-features --no-deps  # doc lint (CI enforces this)
```

## Architecture

CLI client → Unix socket (JSON-over-newline) → background daemon → per-session PTY + alacritty_terminal emulator.

- `src/main.rs` — clap CLI, command dispatch
- `src/daemon/server.rs` — Unix socket listener, daemon lifecycle. `Wait` and `Mouse` requests run outside the manager lock so they don't block `monitor` polls. Commands go through `request()`: `ensure_daemon` checks the daemon's version first (`Version` request). A daemon from an **older** tu is restarted when idle (`ShutdownIfIdle`, granted once) and otherwise warned about on stderr. A newer one is never downgraded, and a dev build (0.0.0) restarts nothing, so two installs side by side don't fight (#24). The request is retried once on a fresh daemon only when it certainly didn't run (no socket, or `SHUTTING_DOWN`). A daemon holds an exclusive flock on `tu.lock` (pid inside) for its life, re-binds its socket (and rewrites its pid file) if deleted, and unlinks only its own socket. On shutdown it answers requests still queued with `SHUTTING_DOWN` and lets running ones finish (≤2s), so no client is dropped. "Is a daemon up" means its socket accepts connections (`is_serving`), not that a pid file exists. `TU_DEBUG_VERSION` (debug builds only) makes a binary report another version, for tests.
- `src/daemon/session.rs` — PTY + emulator per session, plus a per-session `MouseTracker` (synthetic cursor, held buttons, last event)
- `src/daemon/manager.rs` — session map, request handling, `handle_mouse_glided` (interpolated mouse motion)
- `src/daemon/protocol.rs` — JSON request/response types, mouse action/target/state types
- `src/emu.rs` — wrapper around `alacritty_terminal` + its embedded `vte::ansi` parser; exposes the small Parser/Screen/Cell/Color slice the rest of the codebase consumes. Capture proxy queues `Event::PtyWrite` replies (DA, DCS, etc.) for the reader to forward back to the PTY.
- `src/pty/` — PTY spawn (ECHOCTL off so curses subshell apps see clean ESC echo), input injection, resize
- `src/keys.rs` — key name → escape sequence mapping
- `src/mouse.rs` — wire encoders for SGR / Default / UTF-8 mouse protocols, screen-search helpers (`find_text` / `find_regex`)
- `src/commands/` — CLI command handlers (each talks to daemon)
- `src/render/` — text and image screenshot renderers (PNG paints a magenta `△` cursor overlay)

## Conventions

- Follow lineark patterns: `usage` command for LLM reference, `version = "0.0.0"` patched by CI, `binary-release` feature flag.
- `usage` ≠ `--help`. `usage` is a hand-maintained <1000 token cheatsheet for agents. `--help` is verbose clap output for humans.
- Commands that don't need the daemon (usage, self update) are handled before daemon connection.
- Default terminal size: 120x40, TERM=xterm-256color, COLORTERM=truecolor (overridable via `--env COLORTERM=...`).

## Embedded fonts: keep them current

The PNG renderer embeds JetBrains Mono from `src/render/fonts/` (OFL, `OFL.txt` alongside). Whenever you start work on a feature or fix, check whether JetBrains Mono has a newer **tagged release** than the embedded one:

```bash
gh release view -R JetBrains/JetBrainsMono --json tagName --jq .tagName        # latest release, e.g. v2.304
fc-query src/render/fonts/JetBrainsMono-Regular.ttf | grep fontversion          # embedded (fontversion / 65536 ≈ version)
```

Only tagged releases count. Ignore font builds that exist only on the repo's `master`; those report a higher `fontversion` than the release (v2.304 = `150995`, a master build = `151060`). When in doubt, compare sha256 against the files in the release zip. If a newer release exists, offer the user an update right away and do it in the same PR you're already working on. Update every embedded face together (from the release zip's `fonts/ttf/`) so they all stay on one version, and refresh `OFL.txt` if it changed.

## Git Commits

- Do NOT include `Co-Authored-By` attribution in commits
- Do NOT include the "Generated with Claude Code" footer in commits

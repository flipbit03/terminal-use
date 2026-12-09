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
- `src/render/` — text and image screenshot renderers (PNG paints a magenta `△` cursor overlay). The PNG grid is whole pixels, as in a terminal: the cell size is the font's `M` advance and 1.2× the font size, each rounded once to whole pixels (`whole()` in `image.rs`), so every cell is identical and cell `(col, row)` starts at `(col * cell_w, row * cell_h)`. Box-drawing lines are light ≈ 0.1 em, heavy 2× light, double light + gap + light. As in real terminals, a line whose width and the cell's differ in parity sits half a pixel off centre, identically in every cell (`box_lines_sit_at_the_same_offset_in_every_cell`). That was a deliberate choice: forcing odd sizes to centre every line exactly made text spacing, line weights and half blocks less faithful to the font and to real terminals. Only glyph drawing inside a cell is fractional.
- `src/render/boxdraw.rs` — box drawing (U+2500–U+257F), block elements (U+2580–U+259F) and Braille (U+2800–U+28FF) drawn as shapes on the exact cell rectangle, as terminals do, instead of font glyphs. Font glyphs for box drawing and blocks stop short of tu's 1.2× rows, which left seams in bars and borders. A font's Braille left a wider gap every 4 dot rows (stripes in graphs); drawn Braille dots sit on an even 2×4 grid over the whole cell, about 60% of the dot pitch and pixel-snapped, so they never merge. The line table comes from the characters' Unicode names. Applies with `--font` too.
- `src/render/fonts.rs` — the four faces (embedded JetBrains Mono or `--font*`) plus the per-glyph fallback chain; `FontSet::pick` chooses the font for each cell, `FontSet::shape_sequence` combines emoji sequences. `src/render/color.rs` paints color (COLRv1) emoji with tiny-skia. See "Embedded fonts" below.

## Conventions

- Follow lineark patterns: `usage` command for LLM reference, `version = "0.0.0"` patched by CI, `binary-release` feature flag.
- `usage` ≠ `--help`. `usage` is a hand-maintained <1000 token cheatsheet for agents. `--help` is verbose clap output for humans.
- Commands that don't need the daemon (usage, self update) are handled before daemon connection.
- Default terminal size: 120x40, TERM=xterm-256color, COLORTERM=truecolor (overridable via `--env COLORTERM=...`).

## Embedded fonts: keep them current

### JetBrains Mono (primary)

The PNG renderer embeds JetBrains Mono from `src/render/fonts/` (OFL, `OFL.txt` alongside). Whenever you start work on a feature or fix, check whether JetBrains Mono has a newer **tagged release** than the embedded one:

```bash
gh release view -R JetBrains/JetBrainsMono --json tagName --jq .tagName        # latest release, e.g. v2.304
fc-query src/render/fonts/JetBrainsMono-Regular.ttf | grep fontversion          # embedded (fontversion / 65536 ≈ version)
```

Only tagged releases count. Ignore font builds that exist only on the repo's `master`; those report a higher `fontversion` than the release (v2.304 = `150995`, a master build = `151060`). When in doubt, compare sha256 against the files in the release zip. If a newer release exists, offer the user an update right away and do it in the same PR you're already working on. Update every embedded face together (from the release zip's `fonts/ttf/`) so they all stay on one version, and refresh `OFL.txt` if it changed.

### Fallback fonts (DejaVu subsets + Noto Color Emoji)

No single font covers what TUIs draw, so like a real terminal the PNG renderer falls back per glyph (#19). The fallbacks are embedded rather than looked up with fontconfig, so screenshots are identical on every machine. They apply behind the embedded faces and behind a user `--font`. The chain, in `src/render/fonts/`:

| Tier | File | Covers | Source |
|---|---|---|---|
| 1 | `DejaVuSansMono-Fallback.ttf` | Everything DejaVu Sans Mono has and JetBrains Mono lacks: geometric shapes (`◐◓◑◒` spinners), arrows, dingbats, math, extra Latin/Greek/Cyrillic | Generated subset |
| 2 | `DejaVuSans-Fallback.ttf` | Symbols (U+2000–U+2BFF) neither has, e.g. `⟳`. It also holds Braille, but single Braille cells are drawn as shapes (`boxdraw.rs`) | Generated subset |
| 3 | `NotoColorEmoji-COLRv1.ttf` | Emoji, in color (vector COLRv1), plus the sequence rules (GSUB) for flags, ZWJ families, skin tones and keycaps | Unmodified, googlefonts/noto-emoji release `v2026-09-24-unicode18_0`, `2D/fonts/Noto-COLRv1.ttf` |

Licenses: `DejaVu-LICENSE.txt` (Bitstream Vera + public domain; modified copies, such as these subsets, may not use the names "Bitstream" or "Vera", so keep the `DejaVu…` names) and `NotoColorEmoji-OFL.txt` (OFL 1.1).

Keep all three tiers. An emoji font holds only emoji: Noto Color Emoji covers 3% of tier 1 and almost none of tier 2, and none of the spinners (`◐ ⠋ ⟳`), arrows, math or shapes.

How it works:
- **Choosing a font** (`FontSet::pick`): emoji presentation comes first. A wide cell (emoji such as `⚡ ✅ 😀` are wide; CJK isn't in the emoji font, so it falls through) or a character followed by U+FE0F (`❤️`) is drawn from the color emoji font, unless U+FE0E asks for text style. Otherwise the cell's face is used if it has every character, else the first fallback that does, else the first fallback that has the base (first) character when the face lacks it, else the face's `.notdef`. Behind any user `--font*` file, embedded JetBrains Mono Regular is the first fallback (the DejaVu subsets only hold what it lacks). Plain `❤ ☀ ⚠` stay text glyphs. Bold cells get synthetic bold from the outline fallbacks, but color glyphs don't.
- **Fitting** (`Fitted`): each fallback reports the regular face's vertical metrics and centres or shrinks each glyph into one cell, or two for wide characters. That gives fallback glyphs the primary's em size and baseline, because ab_glyph scales by `px / (ascent - descent)` and imageproc puts the baseline at `ascent`. `Tier::glyph_transform` applies the same fit to color glyphs. If an `ab_glyph`/`imageproc` upgrade changes how glyphs are scaled or placed, `fallbacks_are_fitted_to_the_regular_cell_and_baseline` and `fallback_glyphs_draw_in_their_cell_on_the_shared_baseline` fail.
- **Color glyphs** (`src/render/color.rs`): ttf-parser walks each emoji's COLRv1 paint graph (glyph clips, solid fills, linear and radial gradients, transforms, layers with blend modes). A `tiny-skia` painter rasterizes it into a small pixmap over the glyph's cells, which is then blended onto the screenshot. Color glyphs keep their own colors (SGR colors don't tint them), and dim darkens them. Noto uses no sweep gradients (tiny-skia has none), so those are approximated by their first color. The scratch pixmap is clipped to the image and capped at 4096² px: at absurd sizes (a cell over ~2000 px, `--font-size` ≳ 4000) a color glyph, or an arc/diagonal, is skipped.
- **Emoji sequences** (`FontSet::shape_sequence`, `combined_sequences` in `image.rs`): these are the only text tu shapes, using `rustybuzz` with the emoji font's GSUB. alacritty_terminal keeps no grapheme clusters, so a sequence is spread over cells: a ZWJ ends the cell before the next emoji, and a skin tone and each regional indicator get cells of their own (keycaps and tag flags fit in one). Cells are regrouped (a trailing ZWJ or leading skin tone joins cells, and regional indicators pair left to right), shaped with U+FE0F removed (Noto builds sequences without it), and drawn as one glyph centred over the columns the sequence occupies. A group that doesn't shape to a single glyph is drawn cell by cell.

**Updating**: `scripts/update-fallback-fonts.py` (needs `pip install fonttools`) downloads the pinned DejaVu and Noto Color Emoji releases, rebuilds both subsets, copies the emoji font and the licenses, and prints each file's sha256. Pass `--dejavu X.YY` / `--noto-emoji <tag>` for newer releases, and `--only dejavu|emoji` to update one source. Run it:
- whenever JetBrains Mono is updated (in the same PR): `fallback_subsets_only_hold_what_jetbrains_mono_lacks` fails when the subsets have gone stale;
- for a newer DejaVu release: `gh release view -R dejavu-fonts/dejavu-fonts --json tagName` (2.37, from 2016, is the latest);
- for a newer Noto Color Emoji release (new Unicode emoji): `gh release view -R googlefonts/noto-emoji --json tagName`.

Afterwards, update the defaults in the script, the release tag above and in the `EMOJI` doc comment, and the Noto Color Emoji and license hashes in `embedded_files_match_their_releases`. The DejaVu subsets aren't hash-pinned, because their bytes depend on the fontTools version (current ones were built with fontTools 4.69.1). Before committing, check a PNG of a screen with `◐ ⠋ ⟳ 😀 🇧🇷 👨‍👩‍👧`.

## Git Commits

- Do NOT include `Co-Authored-By` attribution in commits
- Do NOT include the "Generated with Claude Code" footer in commits

//! Terminal-emulator wrapper around `alacritty_terminal` (and its embedded
//! `vte::ansi` parser).
//!
//! Why this layer exists: tu started on the `vt100` crate, which doesn't
//! consume modern shell-integration escapes (OSC 133 semantic prompts, APC,
//! and friends) — they leak into cells and render as `^[…` artifacts. We
//! switched to alacritty's emulator which handles those silently.
//!
//! The public surface here intentionally mirrors what we previously consumed
//! from `vt100`:
//!
//! - `Parser::new(rows, cols, scrollback)`, `parser.process(&[u8])`,
//!   `parser.screen()` / `screen_mut()`.
//! - `Screen::cell(row, col)`, `cursor_position()`, `size()`, `set_size(...)`,
//!   `contents()` / `contents_formatted()`, plus mouse-mode introspection.
//! - `Cell::contents/fgcolor/bgcolor/underline_color/attrs/style/is_wide_continuation`,
//!   with every SGR attribute alacritty tracks carried in [`CellStyle`].
//! - `Color::{Default, Idx, Rgb}`.
//!
//! That kept the rest of the codebase mostly untouched. Where alacritty's
//! data model differs (it has no "default" color sentinel — Named/Indexed/Spec
//! collapse onto each other), we map back to a 3-variant `Color` to preserve
//! the SGR emission in [`CellStyle::sgr`].

use std::ops::Range;
use std::sync::{Arc, Mutex};

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::{Cell as AlacCell, Flags as AlacFlags};
use alacritty_terminal::term::test::TermSize as AlacSize;
use alacritty_terminal::term::{Config as AlacConfig, Term, TermMode};
use alacritty_terminal::vte::ansi;

/// Drop-in stand-in for `vt100::Color`, serialized by [`CellStyle::sgr`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    Default,
    Idx(u8),
    Rgb(u8, u8, u8),
}

impl Color {
    fn from_alac(c: ansi::Color) -> Self {
        match c {
            ansi::Color::Named(named) => match named {
                // The "logical default" colors map back to Default so our
                // SGR-emission omits a foreground/background code (matching
                // vt100's behaviour and how a real terminal renders).
                ansi::NamedColor::Foreground | ansi::NamedColor::Background => Color::Default,
                other => Color::Idx(other as u8),
            },
            ansi::Color::Spec(rgb) => Color::Rgb(rgb.r, rgb.g, rgb.b),
            ansi::Color::Indexed(i) => Color::Idx(i),
        }
    }
}

/// Mouse reporting mode the inner app has DECSET'd. Alacritty does not
/// separately track X10 press-only mode — anything that turns on click
/// reporting is reported here as `PressRelease`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseProtocolMode {
    None,
    PressRelease,
    ButtonMotion,
    AnyMotion,
}

/// Wire encoding for mouse reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseProtocolEncoding {
    Default,
    Utf8,
    Sgr,
}

/// Underline style, as set by SGR `4` / `4:N` and cleared by `24`. (SGR 21 is
/// "bold off" in alacritty's vte, not double underline.)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UnderlineStyle {
    #[default]
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

impl UnderlineStyle {
    fn from_flags(flags: AlacFlags) -> Self {
        if flags.contains(AlacFlags::DOUBLE_UNDERLINE) {
            Self::Double
        } else if flags.contains(AlacFlags::UNDERCURL) {
            Self::Curly
        } else if flags.contains(AlacFlags::DOTTED_UNDERLINE) {
            Self::Dotted
        } else if flags.contains(AlacFlags::DASHED_UNDERLINE) {
            Self::Dashed
        } else if flags.contains(AlacFlags::UNDERLINE) {
            Self::Single
        } else {
            Self::None
        }
    }

    /// SGR parameter that selects this style (`None` when not underlined).
    /// Single is plain `4` (not `4:1`) for the widest host compatibility.
    fn sgr_param(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Single => Some("4"),
            Self::Double => Some("4:2"),
            Self::Curly => Some("4:3"),
            Self::Dotted => Some("4:4"),
            Self::Dashed => Some("4:5"),
        }
    }
}

/// SGR text attributes of a cell (everything except colors).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellAttrs {
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: UnderlineStyle,
    pub inverse: bool,
    pub hidden: bool,
    pub strikeout: bool,
}

/// Everything that determines a cell's SGR state: attributes plus colors.
/// Two cells with equal `CellStyle`s need no SGR between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellStyle {
    pub fg: Color,
    pub bg: Color,
    /// SGR 58 underline color; `None` means "use the foreground".
    pub underline_color: Option<Color>,
    pub attrs: CellAttrs,
}

impl Default for CellStyle {
    fn default() -> Self {
        Self {
            fg: Color::Default,
            bg: Color::Default,
            underline_color: None,
            attrs: CellAttrs::default(),
        }
    }
}

impl CellStyle {
    /// The complete SGR sequence (`ESC[0;…m`) that puts a terminal into this
    /// style from any prior state. This is the single SGR serializer shared by
    /// the PNG hand-off ([`Screen::contents_formatted`]) and `tu monitor`
    /// (`Session::screenshot_cells`), so the two can't drift apart.
    pub fn sgr(&self) -> String {
        let a = &self.attrs;
        let mut s = String::from("\x1b[0");
        if a.bold {
            s.push_str(";1");
        }
        if a.dim {
            s.push_str(";2");
        }
        if a.italic {
            s.push_str(";3");
        }
        // Underline is always set as plain `4` here; a non-single style is
        // refined below.
        if a.underline != UnderlineStyle::None {
            s.push_str(";4");
        }
        if a.inverse {
            s.push_str(";7");
        }
        if a.hidden {
            s.push_str(";8");
        }
        if a.strikeout {
            s.push_str(";9");
        }
        push_color_sgr(&mut s, self.fg, ColorSlot::Fg);
        push_color_sgr(&mut s, self.bg, ColorSlot::Bg);
        s.push('m');

        // Colon sub-parameters (`4:N` styles, `58:…` underline color) go in a
        // second CSI of their own. `tu monitor` forwards these bytes to the
        // host terminal; one that rejects any CSI containing `:` then drops
        // only the refinement, never the reset, colors and other attributes.
        let mut ext: Vec<String> = Vec::new();
        if a.underline != UnderlineStyle::Single {
            if let Some(p) = a.underline.sgr_param() {
                ext.push(p.to_string());
            }
        }
        if let Some(ul) = self.underline_color {
            let mut c = String::new();
            push_underline_color_sgr(&mut c, ul);
            if let Some(stripped) = c.strip_prefix(';') {
                ext.push(stripped.to_string());
            }
        }
        if !ext.is_empty() {
            s.push_str("\x1b[");
            s.push_str(&ext.join(";"));
            s.push('m');
        }
        s
    }
}

#[derive(Clone, Copy)]
enum ColorSlot {
    Fg,
    Bg,
}

/// Append `;<params>` selecting `color` as foreground or background.
/// `Color::Default` emits nothing: the preceding `0` already reset fg/bg.
fn push_color_sgr(s: &mut String, color: Color, slot: ColorSlot) {
    use std::fmt::Write;
    let (base, bright, ext) = match slot {
        ColorSlot::Fg => (30, 90, 38),
        ColorSlot::Bg => (40, 100, 48),
    };
    match color {
        Color::Default => {}
        Color::Idx(i) if i < 8 => {
            let _ = write!(s, ";{}", base + i as u16);
        }
        Color::Idx(i) if i < 16 => {
            let _ = write!(s, ";{}", bright + (i as u16 - 8));
        }
        Color::Idx(i) => {
            let _ = write!(s, ";{ext};5;{i}");
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(s, ";{ext};2;{r};{g};{b}");
        }
    }
}

/// Append the SGR 58 underline color in the ITU colon form (`58:5:n`,
/// `58:2::r:g:b`). `tu monitor` forwards these bytes to the host terminal;
/// one that doesn't know SGR 58 ignores a colon sub-parameter group as a
/// whole, whereas the semicolon form would be misread as separate codes
/// (`58;5;196` → 5 = blink; `58;2;255;0;0` → 2 = dim, then 0 = reset).
fn push_underline_color_sgr(s: &mut String, color: Color) {
    use std::fmt::Write;
    match color {
        Color::Default => {}
        Color::Idx(i) => {
            let _ = write!(s, ";58:5:{i}");
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(s, ";58:2::{r}:{g}:{b}");
        }
    }
}

/// One snapshot cell, owned and `Send`-safe, mirroring vt100's `Cell` API.
#[derive(Debug, Clone)]
pub struct Cell {
    contents: String,
    style: CellStyle,
    is_wide_continuation: bool,
}

impl Cell {
    pub fn contents(&self) -> &str {
        &self.contents
    }
    pub fn fgcolor(&self) -> Color {
        self.style.fg
    }
    pub fn bgcolor(&self) -> Color {
        self.style.bg
    }
    pub fn underline_color(&self) -> Option<Color> {
        self.style.underline_color
    }
    pub fn attrs(&self) -> CellAttrs {
        self.style.attrs
    }
    pub fn style(&self) -> CellStyle {
        self.style
    }
    pub fn is_wide_continuation(&self) -> bool {
        self.is_wide_continuation
    }
}

fn cell_from_alac(c: &AlacCell) -> Cell {
    let flags = c.flags;
    let attrs = CellAttrs {
        bold: flags.contains(AlacFlags::BOLD),
        dim: flags.contains(AlacFlags::DIM),
        italic: flags.contains(AlacFlags::ITALIC),
        underline: UnderlineStyle::from_flags(flags),
        inverse: flags.contains(AlacFlags::INVERSE),
        hidden: flags.contains(AlacFlags::HIDDEN),
        strikeout: flags.contains(AlacFlags::STRIKEOUT),
    };
    let is_wide_continuation = flags.contains(AlacFlags::WIDE_CHAR_SPACER);

    // A cell whose `c` is `' '` and which has no zero-width characters reads
    // as "empty" to the rest of tu (matches vt100's `cell.contents().is_empty()`
    // behaviour). Encode that by emitting an empty string. With zero-width
    // characters the base space is kept: re-emitting a bare mark would attach
    // it to the previous cell and shift the rest of the row left by one.
    let has_zerowidth = c.zerowidth().is_some_and(|zw| !zw.is_empty());
    let mut contents = if c.c == ' ' && !flags.contains(AlacFlags::WIDE_CHAR) && !has_zerowidth {
        String::new()
    } else {
        let mut s = String::new();
        s.push(c.c);
        s
    };
    if let Some(zw) = c.zerowidth() {
        for ch in zw {
            contents.push(*ch);
        }
    }

    Cell {
        contents,
        style: CellStyle {
            fg: Color::from_alac(c.fg),
            bg: Color::from_alac(c.bg),
            underline_color: c.underline_color().map(Color::from_alac),
            attrs,
        },
        is_wide_continuation,
    }
}

/// EventListener proxy that captures `PtyWrite` events into a shared buffer.
///
/// Why this matters: alacritty's `Term` does not write to the PTY itself —
/// when the inner application sends a query that needs a reply (Device
/// Attributes, cursor-position report, etc.), alacritty produces an
/// `Event::PtyWrite(reply)` and expects the listener to forward those bytes
/// to the PTY master. Dropping them silently is what made mc, vim, and other
/// curses apps freeze on startup waiting for terminal responses.
///
/// The buffer is `Arc<Mutex<…>>` so the proxy (which lives inside `Term` by
/// value) and `Parser::take_pending_writes` can access it from the same task
/// without ownership gymnastics. The mutex never sees contention because
/// the parent `Session` already serialises every `process()` + drain pair
/// behind its own tokio mutex.
#[derive(Default, Clone)]
struct CaptureProxy {
    pending: Arc<Mutex<Vec<u8>>>,
}

impl EventListener for CaptureProxy {
    fn send_event(&self, ev: Event) {
        if let Event::PtyWrite(bytes) = ev {
            if let Ok(mut buf) = self.pending.lock() {
                buf.extend_from_slice(bytes.as_bytes());
            }
        }
    }
}

/// Alacritty-backed terminal parser. Public surface mirrors the slice of
/// `vt100::Parser` we used.
pub struct Parser {
    term: Term<CaptureProxy>,
    processor: ansi::Processor,
    rows: u16,
    cols: u16,
    pending_writes: Arc<Mutex<Vec<u8>>>,
}

impl Parser {
    pub fn new(rows: u16, cols: u16, scrollback: usize) -> Self {
        let size = AlacSize::new(cols as usize, rows as usize);
        let config = AlacConfig {
            scrolling_history: scrollback,
            ..Default::default()
        };
        let pending_writes: Arc<Mutex<Vec<u8>>> = Arc::default();
        let proxy = CaptureProxy {
            pending: pending_writes.clone(),
        };
        let term = Term::new(config, &size, proxy);
        Self {
            term,
            processor: ansi::Processor::new(),
            rows,
            cols,
            pending_writes,
        }
    }

    /// Feed PTY bytes through the vte parser into the alacritty terminal.
    pub fn process(&mut self, bytes: &[u8]) {
        self.processor.advance(&mut self.term, bytes);
    }

    /// Drain any bytes the terminal wants to write back to the PTY (replies
    /// to Device Attributes queries, cursor reports, etc.). Caller is
    /// responsible for actually writing these to the master fd.
    pub fn take_pending_writes(&mut self) -> Vec<u8> {
        match self.pending_writes.lock() {
            Ok(mut buf) => std::mem::take(&mut *buf),
            Err(_) => Vec::new(),
        }
    }

    pub fn screen(&self) -> Screen<'_> {
        Screen { parser: self }
    }

    pub fn screen_mut(&mut self) -> ScreenMut<'_> {
        ScreenMut { parser: self }
    }
}

/// Read-only view into the parser's terminal state.
pub struct Screen<'a> {
    parser: &'a Parser,
}

impl<'a> Screen<'a> {
    pub fn cell(&self, row: u16, col: u16) -> Option<Cell> {
        if row >= self.parser.rows || col >= self.parser.cols {
            return None;
        }
        let grid = self.parser.term.grid();
        let cell = &grid[Line(row as i32)][Column(col as usize)];
        Some(cell_from_alac(cell))
    }

    /// Visible-screen cursor position as `(row, col)`, both 0-based.
    /// Wraps the alacritty cursor to row 0 if it sits off-screen (this
    /// matches what vt100 returned and what `tu cursor` documents).
    pub fn cursor_position(&self) -> (u16, u16) {
        let p: Point = self.parser.term.grid().cursor.point;
        let row = p.line.0.max(0).min((self.parser.rows as i32) - 1) as u16;
        let col = p.column.0.min(self.parser.cols.saturating_sub(1) as usize) as u16;
        (row, col)
    }

    pub fn size(&self) -> (u16, u16) {
        (self.parser.rows, self.parser.cols)
    }

    /// Visible-screen text as one `String` per row, with one Unicode character
    /// per terminal column. Wide-char continuation cells are emitted as `' '`
    /// so `chars().count()` of any row equals the terminal's column count —
    /// downstream code that maps byte / char offsets to screen columns
    /// (text targeting, regex matching, wait-for-text) won't drift.
    pub fn text_rows(&self) -> Vec<String> {
        let (rows, cols) = self.size();
        let mut out = Vec::with_capacity(rows as usize);
        for r in 0..rows {
            let mut line = String::new();
            for c in 0..cols {
                let cell = self.cell(r, c);
                match cell {
                    Some(cell) if cell.is_wide_continuation() => line.push(' '),
                    Some(cell) if cell.contents().is_empty() => line.push(' '),
                    Some(cell) => line.push_str(cell.contents()),
                    None => line.push(' '),
                }
            }
            out.push(line);
        }
        out
    }

    /// Plain-text dump of visible screen + scrollback, line by line.
    pub fn contents(&self) -> String {
        let grid = self.parser.term.grid();
        let total = grid.total_lines() as i32;
        let screen_lines = grid.screen_lines() as i32;
        // History extends from -(history_size) to -1; visible from 0 to
        // screen_lines-1.
        let history_size = (total - screen_lines).max(0);
        let range: Range<i32> = -history_size..screen_lines;
        let mut out = String::new();
        for line in range {
            let mut buf = String::new();
            for col in 0..self.parser.cols as usize {
                let cell = &grid[Line(line)][Column(col)];
                if cell.flags.contains(AlacFlags::WIDE_CHAR_SPACER) {
                    continue;
                }
                buf.push(cell.c);
                if let Some(zw) = cell.zerowidth() {
                    for ch in zw {
                        buf.push(*ch);
                    }
                }
            }
            // Trim trailing spaces; the consumer can re-pad if it cares.
            while buf.ends_with(' ') {
                buf.pop();
            }
            out.push_str(&buf);
            out.push('\n');
        }
        // Drop trailing newline if present so callers that join lines
        // don't get a double-newline at the end.
        if out.ends_with('\n') {
            out.pop();
        }
        out
    }

    /// Re-emit the visible screen as raw ANSI bytes — used by the PNG path
    /// to feed a fresh emulator on the client side.
    pub fn contents_formatted(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.parser.rows as usize * self.parser.cols as usize);
        // Reset and place cursor at home.
        out.extend_from_slice(b"\x1b[2J\x1b[H");
        let mut prev = CellStyle::default();
        for row in 0..self.parser.rows {
            for col in 0..self.parser.cols {
                let Some(cell) = self.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation {
                    continue;
                }
                if cell.style != prev {
                    out.extend_from_slice(cell.style.sgr().as_bytes());
                    prev = cell.style;
                }
                let s = cell.contents();
                if s.is_empty() {
                    out.push(b' ');
                } else {
                    out.extend_from_slice(s.as_bytes());
                }
            }
            if row + 1 < self.parser.rows {
                out.extend_from_slice(b"\r\n");
            }
        }
        out.extend_from_slice(b"\x1b[0m");
        out
    }

    pub fn mouse_protocol_mode(&self) -> MouseProtocolMode {
        let mode = self.parser.term.mode();
        // Inspect in order of strongest report set (AnyMotion implies the rest).
        if mode.contains(TermMode::MOUSE_MOTION) {
            MouseProtocolMode::AnyMotion
        } else if mode.contains(TermMode::MOUSE_DRAG) {
            MouseProtocolMode::ButtonMotion
        } else if mode.contains(TermMode::MOUSE_REPORT_CLICK) {
            // Alacritty doesn't separately track "report on press only"
            // (DECSET 9, the original X10 protocol) versus "press + release"
            // (DECSET 1000). Anything that enables MOUSE_REPORT_CLICK in
            // alacritty is press+release in practice — that's what every
            // modern app uses.
            MouseProtocolMode::PressRelease
        } else {
            MouseProtocolMode::None
        }
    }

    pub fn mouse_protocol_encoding(&self) -> MouseProtocolEncoding {
        let mode = self.parser.term.mode();
        if mode.contains(TermMode::SGR_MOUSE) {
            MouseProtocolEncoding::Sgr
        } else if mode.contains(TermMode::UTF8_MOUSE) {
            MouseProtocolEncoding::Utf8
        } else {
            MouseProtocolEncoding::Default
        }
    }
}

pub struct ScreenMut<'a> {
    parser: &'a mut Parser,
}

impl<'a> ScreenMut<'a> {
    pub fn set_size(&mut self, rows: u16, cols: u16) {
        let size = AlacSize::new(cols as usize, rows as usize);
        self.parser.term.resize(size);
        self.parser.rows = rows;
        self.parser.cols = cols;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parser_reads_ascii() {
        let mut p = Parser::new(2, 10, 0);
        p.process(b"hi");
        let s = p.screen();
        let c = s.cell(0, 0).unwrap();
        assert_eq!(c.contents(), "h");
        let c = s.cell(0, 1).unwrap();
        assert_eq!(c.contents(), "i");
    }

    #[test]
    fn sgr_red_foreground_round_trip() {
        let mut p = Parser::new(2, 10, 0);
        p.process(b"\x1b[31mA");
        let c = p.screen().cell(0, 0).unwrap();
        assert!(matches!(c.fgcolor(), Color::Idx(1)));
        assert_eq!(c.contents(), "A");
    }

    #[test]
    fn osc_133_silently_consumed_no_caret_artifact() {
        // OSC 133;A (semantic prompt mark, terminated by ST = ESC \).
        // Followed by visible text. The ESC should NOT end up in any cell.
        let mut p = Parser::new(2, 10, 0);
        p.process(b"\x1b]133;A\x1b\\hello");
        let mut buf = String::new();
        for col in 0..10 {
            let cell = p.screen().cell(0, col).unwrap();
            if cell.contents().is_empty() {
                buf.push(' ');
            } else {
                buf.push_str(cell.contents());
            }
        }
        assert!(
            !buf.contains('\u{1b}'),
            "row contained an unparsed ESC byte: {buf:?}"
        );
        assert!(
            buf.starts_with("hello"),
            "expected hello prefix, got {buf:?}"
        );
    }

    #[test]
    fn apc_silently_consumed() {
        let mut p = Parser::new(2, 10, 0);
        // APC: ESC _ <payload> ESC \\
        p.process(b"\x1b_xyz\x1b\\hello");
        let mut buf = String::new();
        for col in 0..10 {
            let cell = p.screen().cell(0, col).unwrap();
            if cell.contents().is_empty() {
                buf.push(' ');
            } else {
                buf.push_str(cell.contents());
            }
        }
        assert!(
            !buf.contains('\u{1b}') && !buf.contains('_'),
            "APC bled through into cells: {buf:?}"
        );
        assert!(buf.starts_with("hello"));
    }

    #[test]
    fn mouse_decset_1000_then_1006() {
        let mut p = Parser::new(2, 10, 0);
        p.process(b"\x1b[?1000h\x1b[?1006h");
        assert_eq!(
            p.screen().mouse_protocol_mode(),
            MouseProtocolMode::PressRelease
        );
        assert_eq!(
            p.screen().mouse_protocol_encoding(),
            MouseProtocolEncoding::Sgr
        );
    }

    #[test]
    fn cursor_position_after_writes() {
        let mut p = Parser::new(3, 10, 0);
        p.process(b"abc");
        assert_eq!(p.screen().cursor_position(), (0, 3));
    }

    #[test]
    fn resize_updates_dimensions() {
        let mut p = Parser::new(2, 4, 0);
        p.process(b"hi");
        p.screen_mut().set_size(4, 8);
        assert_eq!(p.screen().size(), (4, 8));
    }

    #[test]
    fn alt_screen_content_is_reachable_via_cell() {
        let mut p = Parser::new(5, 20, 0);
        // Mimic what curses apps (mc, vim) do on startup: switch to alt
        // screen, clear, then draw. Reading cells must reflect what's on
        // the alt screen, not the primary one.
        p.process(b"\x1b[?1049h\x1b[2J\x1b[Hhello world");
        let s = p.screen();
        let mut row0 = String::new();
        for col in 0..20 {
            let c = s.cell(0, col).unwrap();
            if c.contents().is_empty() {
                row0.push(' ');
            } else {
                row0.push_str(c.contents());
            }
        }
        assert!(
            row0.starts_with("hello world"),
            "expected alt-screen content visible, got {row0:?}"
        );
    }

    #[test]
    fn da_query_produces_pty_writeback() {
        let mut p = Parser::new(2, 10, 0);
        // Primary Device Attributes query.
        p.process(b"\x1b[c");
        let pending = p.take_pending_writes();
        assert!(
            !pending.is_empty(),
            "expected DA reply queued; got nothing — alacritty proxy not capturing PtyWrite"
        );
    }
}

/// The #30 attribute matrix, shared by serializer tests across modules.
#[cfg(test)]
pub(crate) fn attr_tests_matrix() -> &'static [u8] {
    attr_tests::MATRIX
}

#[cfg(test)]
mod attr_tests {
    use super::*;

    /// The #30 attribute matrix (minus the trailing `sleep`).
    pub(crate) const MATRIX: &[u8] = b"NORMAL  \x1b[2mDIM\x1b[0m  \x1b[1mBOLD\x1b[0m  \x1b[3mITALIC\x1b[0m  \x1b[4mUNDER\x1b[0m  \x1b[9mSTRIKE\x1b[0m  \x1b[8mHIDDEN\x1b[0m  \x1b[7mINVERSE\x1b[0m\r\n\
\x1b[38;5;75mBLUE\x1b[0m  \x1b[2;38;5;75mDIMBLUE\x1b[0m  \x1b[38;2;200;120;50mRGB\x1b[0m  \x1b[2;38;2;200;120;50mDIMRGB\x1b[0m\r\n\
\x1b[38;5;250;48;5;235m STATUS \x1b[2mdimtag\x1b[22m name \x1b[0m\r\n\
\x1b[1;2mBOLD+DIM\x1b[0m  \x1b[2;7mDIM+INV\x1b[0m  \x1b[31mRED\x1b[0m \x1b[1;31mBOLDRED\x1b[0m \x1b[91mBRIGHTRED\x1b[0m\r\n\
\x1b[4:3mCURLY\x1b[0m  \x1b[4;58;5;196mULCOLOR\x1b[0m  \x1b[21mDBLUNDER\x1b[0m  \x1b[4:4mDOTTED\x1b[0m  \x1b[4:5mDASHED\x1b[0m\r\n\
\x1b[1;2;3;4:3;7;9;38;2;1;2;3;48;5;17;58;2;9;8;7mCOMBO\x1b[0m \x1b[4:2;58;5;3mDBL\x1b[0m \x1b[8;4;9mHID\x1b[0m \x1b[93;104mBRIGHT\x1b[0m";

    fn parse(bytes: &[u8]) -> Parser {
        let mut p = Parser::new(8, 80, 0);
        p.process(bytes);
        p
    }

    fn attrs_at(p: &Parser, row: u16, col: u16) -> CellAttrs {
        p.screen().cell(row, col).unwrap().attrs()
    }

    fn style_grid(p: &Parser) -> Vec<(String, CellStyle)> {
        let s = p.screen();
        let (rows, cols) = s.size();
        let mut out = Vec::new();
        for r in 0..rows {
            for c in 0..cols {
                let cell = s.cell(r, c).unwrap();
                out.push((cell.contents().to_string(), cell.style()));
            }
        }
        out
    }

    fn sgr_cell(seq: &str) -> Cell {
        let p = parse(format!("{seq}X").as_bytes());
        p.screen().cell(0, 0).unwrap()
    }

    #[test]
    fn each_sgr_sets_exactly_its_attribute() {
        let only = |a: CellAttrs| a;
        let d = CellAttrs::default();
        assert_eq!(
            sgr_cell("\x1b[2m").attrs(),
            only(CellAttrs { dim: true, ..d })
        );
        assert_eq!(sgr_cell("\x1b[1m").attrs(), CellAttrs { bold: true, ..d });
        assert_eq!(sgr_cell("\x1b[3m").attrs(), CellAttrs { italic: true, ..d });
        assert_eq!(
            sgr_cell("\x1b[7m").attrs(),
            CellAttrs { inverse: true, ..d }
        );
        assert_eq!(sgr_cell("\x1b[8m").attrs(), CellAttrs { hidden: true, ..d });
        assert_eq!(
            sgr_cell("\x1b[9m").attrs(),
            CellAttrs {
                strikeout: true,
                ..d
            }
        );
        for (seq, style) in [
            ("\x1b[4m", UnderlineStyle::Single),
            ("\x1b[4:1m", UnderlineStyle::Single),
            ("\x1b[4:2m", UnderlineStyle::Double),
            ("\x1b[4:3m", UnderlineStyle::Curly),
            ("\x1b[4:4m", UnderlineStyle::Dotted),
            ("\x1b[4:5m", UnderlineStyle::Dashed),
        ] {
            let cell = sgr_cell(seq);
            assert_eq!(
                cell.attrs(),
                CellAttrs {
                    underline: style,
                    ..d
                },
                "{seq:?}"
            );
            assert_eq!(cell.underline_color(), None);
        }
        assert_eq!(
            sgr_cell("\x1b[4;58;5;196m").underline_color(),
            Some(Color::Idx(196))
        );
        assert_eq!(
            sgr_cell("\x1b[4;58;2;10;20;30m").underline_color(),
            Some(Color::Rgb(10, 20, 30))
        );
        assert_eq!(sgr_cell("\x1b[0m").attrs(), d);
        // alacritty's vte reads SGR 21 as "bold off" (Linux-console semantics),
        // not ECMA-48 double underline; double underline is `4:2`.
        assert_eq!(sgr_cell("\x1b[1;21m").attrs(), d);
    }

    #[test]
    fn cancel_sgrs_clear_their_attributes() {
        let d = CellAttrs::default();
        // 22 clears both bold and dim.
        assert_eq!(sgr_cell("\x1b[1;2;22m").attrs(), d);
        assert_eq!(sgr_cell("\x1b[4:3;24m").attrs(), d);
        assert_eq!(sgr_cell("\x1b[9;29m").attrs(), d);
        assert_eq!(sgr_cell("\x1b[8;28m").attrs(), d);
        // 59 resets the underline color.
        assert_eq!(sgr_cell("\x1b[4;58;5;1;59m").underline_color(), None);
    }

    #[test]
    fn matrix_cells_carry_expected_attributes() {
        let p = parse(MATRIX);
        assert!(attrs_at(&p, 0, 8).dim); // DIM
        assert!(!attrs_at(&p, 0, 0).dim); // NORMAL
        let dimblue = p.screen().cell(1, 6).unwrap();
        assert!(dimblue.attrs().dim);
        assert_eq!(dimblue.fgcolor(), Color::Idx(75));
        // " STATUS dimtag name ": dimtag dim, name not, both on colour235.
        let tag = p.screen().cell(2, 8).unwrap();
        assert!(tag.attrs().dim);
        assert_eq!(tag.fgcolor(), Color::Idx(250));
        assert_eq!(tag.bgcolor(), Color::Idx(235));
        assert!(!attrs_at(&p, 2, 15).dim);
        let combo = p.screen().cell(5, 0).unwrap();
        assert_eq!(
            combo.attrs(),
            CellAttrs {
                bold: true,
                dim: true,
                italic: true,
                underline: UnderlineStyle::Curly,
                inverse: true,
                hidden: false,
                strikeout: true,
            }
        );
        assert_eq!(combo.underline_color(), Some(Color::Rgb(9, 8, 7)));
        assert_eq!(combo.fgcolor(), Color::Rgb(1, 2, 3));
        assert_eq!(combo.bgcolor(), Color::Idx(17));
    }

    #[test]
    fn sgr_serializer_emits_every_attribute() {
        let style = parse(b"\x1b[1;2;3;4:3;7;8;9;38;5;75;48;2;1;2;3;58;5;196mX")
            .screen()
            .cell(0, 0)
            .unwrap()
            .style();
        assert_eq!(
            style.sgr(),
            "\x1b[0;1;2;3;4;7;8;9;38;5;75;48;2;1;2;3m\x1b[4:3;58:5:196m"
        );
        assert_eq!(CellStyle::default().sgr(), "\x1b[0m");
    }

    #[test]
    fn zero_width_mark_on_a_blank_cell_keeps_the_row_aligned() {
        // `ab ` + combining acute on the space, then red `XY`: after the
        // round trip `X` must still be in column 3 (it shifted to 2 when the
        // base space was dropped).
        for mark in ["\u{301}", "\u{200b}"] {
            let original = parse(format!("ab {mark}\x1b[41mXY\x1b[0m|").as_bytes());
            let blank = original.screen().cell(0, 2).unwrap();
            assert_eq!(blank.contents(), format!(" {mark}"));
            let mut reparsed = Parser::new(8, 80, 0);
            reparsed.process(&original.screen().contents_formatted());
            assert_eq!(style_grid(&original), style_grid(&reparsed), "{mark:?}");
            let x = reparsed.screen().cell(0, 3).unwrap();
            assert_eq!(x.contents(), "X");
            assert_eq!(x.bgcolor(), Color::Idx(1));
        }
    }

    #[test]
    fn contents_formatted_round_trips_every_style() {
        let original = parse(MATRIX);
        let bytes = original.screen().contents_formatted();
        let mut reparsed = Parser::new(8, 80, 0);
        reparsed.process(&bytes);
        assert_eq!(style_grid(&original), style_grid(&reparsed));
    }
}
#[cfg(test)]
mod min_size_tests {
    use super::Parser;

    /// The smallest size tu allows (2 columns) survives wide characters,
    /// directly and after shrinking from a wider grid. (1 column panics or
    /// hangs inside alacritty_terminal, which is why `TermSize::validate`
    /// rejects it.)
    #[test]
    fn two_columns_survive_wide_characters() {
        let min = crate::daemon::protocol::TermSize::MIN_COLS;
        let mut p = Parser::new(3, min, 0);
        p.process("中中a中🙂\r\n中".as_bytes());
        let mut p = Parser::new(3, 10, 0);
        p.process("中中中中中\r\n中".as_bytes());
        p.screen_mut().set_size(3, min);
        p.process("中x中".as_bytes());
        assert_eq!(p.screen().size(), (3, min));
    }
}

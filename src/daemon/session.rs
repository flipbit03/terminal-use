use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;

use anyhow::{Context, Result};
use nix::libc;
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::Pid;
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex;

use crate::daemon::protocol::{CursorPos, MouseButton, MouseLastEvent, SessionInfo, TermSize};
use crate::pty;

/// Tu's idea of the synthetic mouse state for a session: where the cursor was
/// left after the most recent emitted event, which buttons are still held
/// (down without a matching up), and a snapshot of the most recent event.
///
/// The inner application is under no obligation to render the mouse cursor,
/// so this is the only authoritative source for "where am I and what's held"
/// when an agent loses track between calls.
#[derive(Debug, Default)]
pub struct MouseTracker {
    pub cursor: Option<CursorPos>,
    pub buttons_held: Vec<MouseButton>,
    pub last_event: Option<MouseLastEvent>,
}

impl MouseTracker {
    pub fn record_position(&mut self, col: u16, row: u16) {
        self.cursor = Some(CursorPos { row, col });
    }

    pub fn press(&mut self, button: MouseButton) {
        if !self.buttons_held.contains(&button) {
            self.buttons_held.push(button);
        }
    }

    pub fn release(&mut self, button: MouseButton) {
        self.buttons_held.retain(|b| *b != button);
    }

    /// Clear the cursor if it is now outside the new size.
    pub fn clamp_to_size(&mut self, size: &TermSize) {
        if let Some(pos) = self.cursor {
            if pos.col >= size.cols || pos.row >= size.rows {
                self.cursor = None;
            }
        }
    }
}

/// A terminal session: a child process in a PTY with a vt100 screen buffer.
pub struct Session {
    pub name: String,
    pub master_fd: OwnedFd,
    pub pid: Pid,
    pub parser: Arc<Mutex<crate::emu::Parser>>,
    pub size: TermSize,
    pub alive: bool,
    pub exit_code: Option<i32>,
    pub mouse: MouseTracker,
}

impl Session {
    /// Spawn a new session.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        name: String,
        command: &str,
        args: &[String],
        size: TermSize,
        scrollback: usize,
        env: &[(String, String)],
        cwd: Option<&str>,
        term: &str,
        shell: bool,
    ) -> Result<Self> {
        let pty_proc = pty::spawn::spawn(command, args, &size, env, cwd, term, shell)?;
        let parser = crate::emu::Parser::new(size.rows, size.cols, scrollback);

        Ok(Self {
            name,
            master_fd: pty_proc.master_fd,
            pid: pty_proc.pid,
            parser: Arc::new(Mutex::new(parser)),
            size,
            alive: true,
            exit_code: None,
            mouse: MouseTracker::default(),
        })
    }

    /// Start a background task that reads PTY output and feeds it to the vt100 parser.
    pub fn start_reader(&self) -> Result<()> {
        let parser = self.parser.clone();

        // Two dup'd fds: one for the async reader, one for the writeback path
        // (parser-driven replies to terminal queries). They share the same
        // underlying open description, so writes are atomic even though the
        // tasks aren't synchronised at the fd level.
        let read_fd = nix::unistd::dup(&self.master_fd).context("dup master_fd (read)")?;
        let write_fd = nix::unistd::dup(&self.master_fd).context("dup master_fd (write)")?;

        tokio::spawn(async move {
            // Safety: we just dup'd the fd, so this is a valid owned fd.
            let std_file = unsafe { std::fs::File::from_raw_fd(read_fd.as_raw_fd()) };
            // Prevent the OwnedFd from closing separately — std_file now owns the underlying fd
            std::mem::forget(read_fd);

            let mut async_file = tokio::io::BufReader::new(tokio::fs::File::from_std(std_file));
            let mut buf = [0u8; 4096];

            loop {
                match async_file.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        let pending = {
                            let mut p = parser.lock().await;
                            p.process(&buf[..n]);
                            // The terminal may have queued replies (DA / cursor
                            // position reports / DCS terminfo queries / etc.)
                            // in response to queries from the inner app.
                            // Forward them back to the PTY so curses apps
                            // (vim, less, mc) don't hang waiting for them.
                            p.take_pending_writes()
                        };
                        if !pending.is_empty() {
                            let _ = crate::pty::input::write_to_pty(&write_fd, &pending);
                        }
                    }
                    Err(e) => {
                        if e.raw_os_error() == Some(libc::EIO) {
                            break;
                        }
                        eprintln!("PTY read error: {e}");
                        break;
                    }
                }
            }
        });

        Ok(())
    }

    /// Check if the child is still alive, updating status if it exited.
    pub fn poll_status(&mut self) {
        if !self.alive {
            return;
        }
        match waitpid(self.pid, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive) => {}
            Ok(WaitStatus::Exited(_, code)) => {
                self.alive = false;
                self.exit_code = Some(code);
            }
            Ok(WaitStatus::Signaled(_, sig, _)) => {
                self.alive = false;
                self.exit_code = Some(128 + sig as i32);
            }
            Ok(_) => {}
            Err(_) => {
                self.alive = false;
            }
        }
    }

    /// Get the current screen contents as plain text.
    pub async fn screenshot_text(&self) -> String {
        let parser = self.parser.lock().await;
        let mut lines: Vec<String> = parser
            .screen()
            .text_rows()
            .into_iter()
            .map(|line| {
                let mut sanitized = String::with_capacity(line.len());
                push_sanitized(&mut sanitized, &line);
                sanitized.trim_end().to_string()
            })
            .collect();
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        lines.join("\n")
    }

    /// Get the current screen contents with ANSI formatting (raw bytes).
    pub async fn screenshot_ansi(&self) -> Vec<u8> {
        let parser = self.parser.lock().await;
        let screen = parser.screen();
        screen.contents_formatted()
    }

    /// Get the screen as a vector of ANSI-rendered row strings.
    /// Each string contains SGR escape codes for colors/attributes, suitable for
    /// embedding inside a frame (no cursor positioning escapes).
    pub async fn screenshot_cells(&self) -> Vec<String> {
        let parser = self.parser.lock().await;
        formatted_rows(&parser.screen(), self.size.rows, self.size.cols)
    }

    /// Get the current cursor position.
    pub async fn cursor_pos(&self) -> CursorPos {
        let parser = self.parser.lock().await;
        let screen = parser.screen();
        CursorPos {
            row: screen.cursor_position().0,
            col: screen.cursor_position().1,
        }
    }

    /// Get scrollback contents.
    pub async fn scrollback(&self, lines: Option<usize>) -> String {
        let parser = self.parser.lock().await;
        let screen = parser.screen();
        let full = screen.contents();
        match lines {
            Some(n) => {
                let all_lines: Vec<&str> = full.lines().collect();
                let start = all_lines.len().saturating_sub(n);
                all_lines[start..].join("\n")
            }
            None => full,
        }
    }

    /// Get session info.
    pub fn info(&mut self) -> SessionInfo {
        self.poll_status();
        SessionInfo {
            name: self.name.clone(),
            pid: self.pid.as_raw() as u32,
            alive: self.alive,
            exit_code: self.exit_code,
            size: self.size.clone(),
        }
    }

    /// Write raw bytes to the PTY (keystrokes).
    pub fn write_bytes(&self, data: &[u8]) -> Result<()> {
        pty::input::write_to_pty(&self.master_fd, data)
    }

    /// Type text (write as-is).
    pub fn type_text(&self, text: &str) -> Result<()> {
        pty::input::write_to_pty(&self.master_fd, text.as_bytes())
    }

    /// Paste text using bracketed paste mode.
    pub fn paste_text(&self, text: &str) -> Result<()> {
        pty::input::bracketed_paste(&self.master_fd, text)
    }

    /// Resize the terminal.
    pub async fn resize(&mut self, size: TermSize) -> Result<()> {
        pty::resize::resize_pty(&self.master_fd, &size)?;
        let mut parser = self.parser.lock().await;
        parser.screen_mut().set_size(size.rows, size.cols);
        self.size = size.clone();
        self.mouse.clamp_to_size(&size);
        Ok(())
    }

    /// Kill the child process.
    pub fn kill(&mut self) {
        if self.alive {
            let _ = nix::sys::signal::kill(self.pid, nix::sys::signal::Signal::SIGTERM);
            std::thread::sleep(std::time::Duration::from_millis(100));
            self.poll_status();
            if self.alive {
                let _ = nix::sys::signal::kill(self.pid, nix::sys::signal::Signal::SIGKILL);
                let _ = waitpid(self.pid, None);
                self.alive = false;
                self.exit_code = Some(137);
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Append a cell's text content to `out`, replacing any control byte (< 0x20,
/// excluding tab) with a space. A misbehaving inner app — or a sequence the
/// vt100 parser doesn't recognise — can leave a stray ESC (0x1B) inside a
/// cell; if we forwarded that raw it would re-enter the user's terminal as
/// the start of an escape sequence and render as caret-notation (`^[`),
/// corrupting the row.
fn push_sanitized(out: &mut String, content: &str) {
    for c in content.chars() {
        if (c as u32) < 0x20 && c != '\t' {
            out.push(' ');
        } else {
            out.push(c);
        }
    }
}

/// Render each screen row as an SGR-formatted string for `tu monitor`.
/// Styles go through [`crate::emu::CellStyle::sgr`], the same serializer as
/// the PNG hand-off, so monitor carries every attribute the emulator tracks.
/// Each row starts from the default style and ends with a reset.
pub(crate) fn formatted_rows(screen: &crate::emu::Screen<'_>, rows: u16, cols: u16) -> Vec<String> {
    let mut out = Vec::with_capacity(rows as usize);
    for row in 0..rows {
        let mut line = String::new();
        let mut prev = crate::emu::CellStyle::default();

        for col in 0..cols {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            // Skip wide continuation cells
            if cell.is_wide_continuation() {
                continue;
            }
            let style = cell.style();
            if style != prev {
                line.push_str(&style.sgr());
                prev = style;
            }
            let ch = cell.contents();
            if ch.is_empty() {
                line.push(' ');
            } else {
                push_sanitized(&mut line, ch);
            }
        }

        // Reset at end of row
        line.push_str("\x1b[0m");
        out.push(line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::formatted_rows;
    use crate::emu::Parser;

    #[test]
    fn monitor_rows_round_trip_every_style() {
        let original_bytes = crate::emu::attr_tests_matrix();
        let mut original = Parser::new(8, 80, 0);
        original.process(original_bytes);
        let rows = formatted_rows(&original.screen(), 8, 80);
        let joined = rows.join("\r\n");
        // Every new attribute is now carried to the host terminal.
        assert!(joined.contains("\x1b[0;2m"), "dim");
        assert!(joined.contains("\x1b[0;3m"), "italic");
        assert!(joined.contains("\x1b[0;9m"), "strike");
        assert!(joined.contains(";4:3"), "curly underline");
        assert!(joined.contains(";58:5:196"), "underline color (colon form)");
        assert!(joined.contains(";58:2::9:8:7"), "truecolor underline color");

        let mut reparsed = Parser::new(8, 80, 0);
        reparsed.process(joined.as_bytes());
        for r in 0..8 {
            for c in 0..80 {
                let a = original.screen().cell(r, c).unwrap();
                let b = reparsed.screen().cell(r, c).unwrap();
                assert_eq!(a.contents(), b.contents(), "({r},{c})");
                assert_eq!(a.style(), b.style(), "({r},{c})");
            }
        }
    }
}

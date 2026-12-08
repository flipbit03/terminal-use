mod commands;
mod daemon;
mod emu;
mod keys;
mod mouse;
mod output;
mod paths;
mod pty;
mod render;
mod version_check;

use std::path::PathBuf;

use clap::{Parser, Subcommand};

use daemon::protocol::TermSize;
use output::resolve_format;

#[derive(Debug, Parser)]
#[command(
    name = "tu",
    version,
    about = "Headless virtual terminal for AI agents"
)]
struct Cli {
    /// Output as JSON (auto-detected when stdout is not a TTY).
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print a compact LLM-friendly command reference.
    Usage,

    /// Spawn a process in a new virtual terminal.
    Run {
        /// Command to run.
        command: String,

        /// Arguments to the command.
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,

        /// Session name (default: "default").
        #[arg(long)]
        name: Option<String>,

        /// Terminal size as COLSxROWS (default: 120x40).
        #[arg(long, default_value = "120x40", value_parser = parse_size)]
        size: TermSize,

        /// Scrollback buffer lines (default: 1000).
        #[arg(long, default_value = "1000")]
        scrollback: usize,

        /// Extra environment variables (KEY=VAL).
        #[arg(long = "env", value_parser = parse_env)]
        envs: Vec<(String, String)>,

        /// Working directory.
        #[arg(long)]
        cwd: Option<String>,

        /// TERM environment variable (default: xterm-256color).
        #[arg(long, default_value = "xterm-256color")]
        term: String,

        /// Wrap command in $SHELL -c "...".
        #[arg(long)]
        shell: bool,
    },

    /// Kill process and remove session.
    Kill {
        /// Session name.
        #[arg(long, default_value = "default")]
        name: String,
    },

    /// List active sessions.
    List,

    /// Session info: pid, alive/exited, exit code, size.
    Status {
        /// Session name.
        #[arg(long, default_value = "default")]
        name: String,
    },

    /// Capture the terminal screen (text by default, --png for image).
    Screenshot {
        /// Session name.
        #[arg(long, default_value = "default")]
        name: String,

        /// Render as a PNG image instead of text.
        #[arg(long)]
        png: bool,

        /// Output file path (used with --png).
        #[arg(long, short)]
        output: Option<PathBuf>,

        /// Write PNG bytes to stdout instead of a file (used with --png).
        #[arg(long)]
        stdout: bool,

        /// Regular font file (TTF/OTF, variable font, or .ttc collection) for
        /// rendering (used with --png). Replaces the embedded JetBrains Mono
        /// set. Each other style comes from its own flag, else from this file
        /// when it provides it (a variable font's weight/italic/slant axes, or
        /// a matching face in a collection), else is synthesized from it
        /// (bold = glyph drawn twice 1px apart; italic stays upright). If the
        /// face it supplies as Regular is italic, bold is its bold italic.
        /// Embedded faces are never mixed with a user --font.
        #[arg(long)]
        font: Option<String>,

        /// Bold font file (used with --png). Wins over every other bold source.
        /// Without it: bold from --font when it provides one, else embedded
        /// JetBrains Mono Bold (no --font), else synthetic bold of --font.
        #[arg(long)]
        font_bold: Option<String>,

        /// Italic font file (used with --png). Wins over every other italic
        /// source. Without it: italic from --font when it provides one, else
        /// embedded JetBrains Mono Italic (no --font), else --font drawn upright.
        #[arg(long)]
        font_italic: Option<String>,

        /// Bold-italic font file (used with --png). Wins over every other
        /// bold-italic source. Without it: from the --font, --font-italic or
        /// --font-bold file when one provides it (e.g. a variable italic file
        /// at weight 700), else embedded JetBrains Mono BoldItalic (no
        /// --font), else synthetic bold of the resolved italic face when that
        /// is a real italic, else the resolved bold face.
        #[arg(long)]
        font_bold_italic: Option<String>,

        /// Font size in pixels (used with --png).
        #[arg(long, default_value = "14", value_parser = parse_font_size)]
        font_size: f32,

        /// Suppress the synthetic mouse-cursor overlay (used with --png).
        #[arg(long)]
        no_cursor: bool,
    },

    /// Print cursor position as row,col.
    Cursor {
        /// Session name.
        #[arg(long, default_value = "default")]
        name: String,
    },

    /// Print scrollback buffer.
    Scrollback {
        /// Session name.
        #[arg(long, default_value = "default")]
        name: String,

        /// Number of lines (default: all).
        #[arg(long)]
        lines: Option<usize>,
    },

    /// Type literal text into the terminal.
    Type {
        /// Text to type.
        text: String,

        /// Session name.
        #[arg(long, default_value = "default")]
        name: String,
    },

    /// Send keystrokes to the terminal.
    Press {
        /// Key names (space-separated): Enter, Tab, F1, Ctrl+C, Up, etc.
        #[arg(required = true)]
        keys: Vec<String>,

        /// Session name.
        #[arg(long, default_value = "default")]
        name: String,
    },

    /// Paste text using bracketed paste mode.
    Paste {
        /// Text to paste.
        text: String,

        /// Session name.
        #[arg(long, default_value = "default")]
        name: String,
    },

    /// Resize the terminal.
    Resize {
        /// New size as COLSxROWS (e.g. 160x50).
        #[arg(value_parser = parse_size)]
        size: TermSize,

        /// Session name.
        #[arg(long, default_value = "default")]
        name: String,
    },

    /// Wait for a condition on the terminal screen.
    Wait {
        /// Session name.
        #[arg(long, default_value = "default")]
        name: String,

        /// Wait until screen is unchanged for N milliseconds.
        #[arg(long)]
        stable: Option<u64>,

        /// Wait until regex matches screen content.
        #[arg(long)]
        text: Option<String>,

        /// Maximum wait time in milliseconds (default: 5000).
        #[arg(long, default_value = "5000")]
        timeout: u64,
    },

    /// Mouse input: click, drag, move, scroll, state.
    Mouse {
        #[command(subcommand)]
        action: commands::mouse::MouseCmd,
    },

    /// Live read-only view of a session.
    Monitor {
        /// Session name (default: "default").
        #[arg(long, default_value = "default")]
        name: String,
    },

    /// Manage the background daemon.
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },

    /// Manage tu itself.
    #[command(name = "self")]
    Self_ {
        #[command(subcommand)]
        action: commands::self_cmd::SelfAction,
    },
}

#[derive(Debug, Subcommand)]
enum DaemonAction {
    /// Start the daemon (foreground).
    Start,
    /// Stop the daemon.
    Stop,
    /// Show daemon status.
    Status,
}

fn parse_size(s: &str) -> Result<TermSize, String> {
    let parts: Vec<&str> = s.split('x').collect();
    if parts.len() != 2 {
        return Err(format!(
            "Invalid size format: {s:?}. Expected COLSxROWS (e.g. 120x40)"
        ));
    }
    let cols = parts[0]
        .parse::<u16>()
        .map_err(|_| format!("Invalid columns: {:?}", parts[0]))?;
    let rows = parts[1]
        .parse::<u16>()
        .map_err(|_| format!("Invalid rows: {:?}", parts[1]))?;
    Ok(TermSize { cols, rows })
}

fn parse_env(s: &str) -> Result<(String, String), String> {
    let pos = s
        .find('=')
        .ok_or_else(|| format!("Invalid env format: {s:?}. Expected KEY=VALUE"))?;
    Ok((s[..pos].to_string(), s[pos + 1..].to_string()))
}

/// Largest accepted `--font-size`: far beyond any practical screenshot, and
/// small enough that a normal grid can't ask for a multi-gigabyte image.
const MAX_FONT_SIZE: f32 = 1000.0;

fn parse_font_size(s: &str) -> Result<f32, String> {
    let size = s
        .parse::<f32>()
        .map_err(|_| format!("Invalid font size: {s:?}"))?;

    if !size.is_finite() || size <= 0.0 {
        return Err(format!(
            "Invalid font size: {s:?}. Expected a finite number greater than 0"
        ));
    }
    if size > MAX_FONT_SIZE {
        return Err(format!(
            "Invalid font size: {s:?}. Maximum is {MAX_FONT_SIZE} px"
        ));
    }

    Ok(size)
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let format = resolve_format(cli.json);

    let result = match cli.command {
        // These commands don't need the daemon
        Command::Usage => {
            commands::usage::run().await;
            Ok(())
        }

        Command::Self_ { action } => commands::self_cmd::run(action).await,

        Command::Daemon { action } => match action {
            DaemonAction::Start => commands::daemon_cmd::start().await,
            DaemonAction::Stop => commands::daemon_cmd::stop().await,
            DaemonAction::Status => commands::daemon_cmd::status().await,
        },

        // All other commands talk to the daemon
        Command::Run {
            command,
            args,
            name,
            size,
            scrollback,
            envs,
            cwd,
            term,
            shell,
        } => {
            commands::run::run(
                command, args, name, size, scrollback, envs, cwd, term, shell, format,
            )
            .await
        }

        Command::Kill { name } => commands::kill::run(name).await,

        Command::List => commands::list::run(format).await,

        Command::Status { name } => commands::status::run(name, format).await,

        Command::Screenshot {
            name,
            png,
            output,
            stdout,
            font,
            font_bold,
            font_italic,
            font_bold_italic,
            font_size,
            no_cursor,
        } => {
            if png {
                let fonts = render::fonts::FontPaths {
                    regular: font,
                    bold: font_bold,
                    italic: font_italic,
                    bold_italic: font_bold_italic,
                };
                commands::screenshot::run_png(name, output, stdout, fonts, font_size, !no_cursor)
                    .await
            } else {
                commands::screenshot::run_text(name, format).await
            }
        }

        Command::Cursor { name } => commands::cursor::run(name, format).await,

        Command::Scrollback { name, lines } => commands::scrollback::run(name, lines, format).await,

        Command::Type { text, name } => commands::type_text::run(name, text).await,

        Command::Press { keys, name } => commands::press::run(name, keys).await,

        Command::Paste { text, name } => commands::paste::run(name, text).await,

        Command::Resize { size, name } => commands::resize::run(name, size).await,

        Command::Wait {
            name,
            stable,
            text,
            timeout,
        } => commands::wait::run(name, stable, text, timeout).await,

        Command::Monitor { name } => commands::monitor::run(name).await,

        Command::Mouse { action } => commands::mouse::run(action, format).await,
    };

    if let Err(e) = result {
        // {e:#} prints the whole context chain (e.g. the OS reason a
        // --font file couldn't be read), not just the outermost message.
        eprintln!("Error: {e:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::Cli;
    use clap::Parser;

    #[test]
    fn screenshot_text_mode_no_args() {
        let result = Cli::try_parse_from(["tu", "screenshot"]);
        assert!(result.is_ok());
    }

    #[test]
    fn screenshot_png_stdout() {
        let result = Cli::try_parse_from(["tu", "screenshot", "--png", "--stdout"]);
        assert!(result.is_ok());
    }

    #[test]
    fn screenshot_png_output() {
        let result = Cli::try_parse_from(["tu", "screenshot", "--png", "--output", "shot.png"]);
        assert!(result.is_ok());
    }

    #[test]
    fn screenshot_rejects_zero_font_size() {
        let result =
            Cli::try_parse_from(["tu", "screenshot", "--png", "--stdout", "--font-size", "0"]);
        assert!(result.is_err());
    }

    #[test]
    fn screenshot_rejects_huge_font_size() {
        let result = Cli::try_parse_from([
            "tu",
            "screenshot",
            "--png",
            "--stdout",
            "--font-size",
            "1e9",
        ]);
        assert!(result.is_err());
        let ok = Cli::try_parse_from([
            "tu",
            "screenshot",
            "--png",
            "--stdout",
            "--font-size",
            "1000",
        ]);
        assert!(ok.is_ok());
    }

    #[test]
    fn screenshot_rejects_negative_font_size() {
        let result =
            Cli::try_parse_from(["tu", "screenshot", "--png", "--stdout", "--font-size", "-1"]);
        assert!(result.is_err());
    }
}

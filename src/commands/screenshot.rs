use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context, Result};
use base64::Engine;

use crate::daemon::protocol::{Request, Response};
use crate::daemon::server::{ensure_daemon, send_request};
use crate::output::Format;
use crate::paths::auto_png_path;
use crate::render::fonts::{FontPaths, FontSet};
use crate::render::image::Screenshot;
use crate::render::screen::ScreenSnapshot;
use crate::render::text;

pub async fn run_text(name: String, format: Format) -> Result<()> {
    ensure_daemon().await?;

    match send_request(&Request::Screenshot { name }).await? {
        Response::Screenshot {
            content,
            rows,
            cols,
            cursor,
            mouse_cursor,
            mouse_held,
        } => {
            match format {
                Format::Human => {
                    println!(
                        "{}",
                        text::format_screenshot(
                            &content,
                            rows,
                            cols,
                            cursor.row,
                            cursor.col,
                            mouse_cursor,
                            mouse_held,
                        )
                    );
                }
                Format::Json => {
                    println!(
                        "{}",
                        text::format_screenshot_json(
                            &content,
                            rows,
                            cols,
                            cursor.row,
                            cursor.col,
                            mouse_cursor,
                            mouse_held,
                        )
                    );
                }
            }
            Ok(())
        }
        Response::Error { message } => anyhow::bail!("{message}"),
        other => anyhow::bail!("Unexpected response: {other:?}"),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_png(
    name: String,
    output: Option<PathBuf>,
    stdout: bool,
    font_paths: FontPaths,
    font_size: f32,
    show_cursor: bool,
) -> Result<()> {
    // Resolve fonts first: a bad --font* path fails before touching the daemon.
    let fonts = resolve_fonts(&font_paths, &mut std::io::stderr())?;

    ensure_daemon().await?;

    let response = send_request(&Request::ScreenshotAnsi { name: name.clone() }).await?;
    let (ansi_bytes, rows, cols, mouse_cursor, mouse_held) = match response {
        Response::ScreenshotAnsi {
            content_b64,
            rows,
            cols,
            mouse_cursor,
            mouse_held,
        } => (
            base64::engine::general_purpose::STANDARD
                .decode(content_b64)
                .context("invalid base64 ANSI snapshot")?,
            rows,
            cols,
            mouse_cursor,
            mouse_held,
        ),
        Response::Error { message } => anyhow::bail!("{message}"),
        other => anyhow::bail!("Unexpected response: {other:?}"),
    };

    let cursor_for_render = if show_cursor { mouse_cursor } else { None };
    let screenshot = build_screenshot(
        &ansi_bytes,
        rows,
        cols,
        fonts,
        font_size,
        cursor_for_render,
        mouse_held,
    )?;

    if stdout {
        let png = screenshot.to_png()?;
        std::io::stdout()
            .write_all(&png)
            .context("write PNG screenshot to stdout")?;
        return Ok(());
    }

    let path = output.unwrap_or_else(|| auto_png_path(&name));
    screenshot.save(&path)?;
    println!("{}", path.display());
    Ok(())
}

/// Resolve the `--font*` faces, writing one line per width-mismatch warning
/// to `warn_out` (stderr in production). Warnings never fail the render.
fn resolve_fonts(paths: &FontPaths, warn_out: &mut impl Write) -> Result<FontSet> {
    let (fonts, warnings) = FontSet::resolve(paths)?;
    for w in warnings {
        let _ = writeln!(warn_out, "{w}");
    }
    Ok(fonts)
}

fn build_screenshot(
    ansi_bytes: &[u8],
    rows: u16,
    cols: u16,
    fonts: FontSet,
    font_size: f32,
    mouse_cursor: Option<crate::daemon::protocol::CursorPos>,
    mouse_held: bool,
) -> Result<Screenshot> {
    let mut parser = crate::emu::Parser::new(rows, cols, 0);
    parser.process(ansi_bytes);

    let screen = ScreenSnapshot::from_vt100(parser.screen());
    let mut screenshot = Screenshot::new(screen).fonts(fonts).font_size(font_size);
    if let Some(pos) = mouse_cursor {
        screenshot = screenshot.mouse_cursor(pos.col, pos.row, mouse_held);
    }

    Ok(screenshot)
}

#[cfg(test)]
mod tests {
    use super::build_screenshot;
    use crate::render::fonts::FontSet;

    #[test]
    fn build_screenshot_generates_png_bytes() {
        let screenshot = build_screenshot(
            b"\x1b[31mhello\x1b[0m",
            4,
            20,
            FontSet::embedded(),
            14.0,
            None,
            false,
        )
        .unwrap();
        let png = screenshot.to_png().unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[test]
    fn build_screenshot_with_cursor_overlay_still_emits_png() {
        let cursor = Some(crate::daemon::protocol::CursorPos { col: 2, row: 1 });
        let screenshot = build_screenshot(
            b"\x1b[31mhello\x1b[0m",
            4,
            20,
            FontSet::embedded(),
            14.0,
            cursor,
            true,
        )
        .unwrap();
        let png = screenshot.to_png().unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[test]
    fn width_mismatch_warns_on_stderr_and_still_renders() {
        use super::resolve_fonts;
        use crate::render::fonts::tests::with_m_advance_scaled;
        use crate::render::fonts::FontPaths;

        let dir = std::env::temp_dir().join(format!("tu-font-warn-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fonts_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src/render/fonts");
        let bold = std::fs::read(format!("{fonts_dir}/JetBrainsMono-Bold.ttf")).unwrap();
        let wide = dir.join("wide-bold.ttf");
        std::fs::write(&wide, with_m_advance_scaled(&bold, 1.5)).unwrap();

        let paths = FontPaths {
            regular: Some(format!("{fonts_dir}/JetBrainsMono-Regular.ttf")),
            bold: Some(wide.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let mut stderr = Vec::new();
        let fonts = resolve_fonts(&paths, &mut stderr).unwrap();
        let stderr = String::from_utf8(stderr).unwrap();
        assert_eq!(stderr.lines().count(), 1, "{stderr}");
        assert!(stderr.starts_with("tu: warning: --font-bold advance width"));

        let png = build_screenshot(b"\x1b[1mBOLD\x1b[0m ok", 2, 20, fonts, 14.0, None, false)
            .unwrap()
            .to_png()
            .unwrap();
        assert!(png.starts_with(b"\x89PNG"));
        let _ = std::fs::remove_dir_all(dir);
    }
}

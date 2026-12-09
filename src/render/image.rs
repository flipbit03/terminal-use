//! Rasterized terminal screenshot renderer.
//!
//! Converts a [`ScreenSnapshot`] into a pixel image by drawing each cell's background
//! rectangle, glyph and decorations. Text attributes are honoured the way a real
//! terminal shows them:
//!
//! - **dim**: the foreground is multiplied by [`DIM_FACTOR`] (alacritty's 0.66),
//!   uniformly for default, indexed (0–255) and RGB colors;
//! - **inverse**: the (already dimmed) foreground and the background swap;
//! - **bold / italic**: drawn with the matching face from the [`FontSet`]
//!   (embedded JetBrains Mono Regular/Bold/Italic/BoldItalic, or `--font*`
//!   overrides); bold never changes the color (no bold-as-bright);
//! - **underline** (single, double, curly, dotted, dashed), in the SGR 58
//!   underline color when set, else the resolved foreground;
//! - **strikethrough**, in the resolved foreground;
//! - **hidden**: background only, no glyph and no decorations.
//!
//! The output is a standard RGBA image that can be saved as PNG.

use std::path::Path;

use ab_glyph::{Font, FontArc, GlyphId, PxScale, ScaleFont};
use anyhow::{anyhow, Context, Result};
use image::ImageEncoder;
use image::{ImageBuffer, Pixel, Rgba, RgbaImage};
use imageproc::drawing::{draw_filled_rect_mut, draw_text_mut};
use imageproc::rect::Rect;

use crate::render::boxdraw;
use crate::render::colors::color_to_rgba;
use crate::render::fonts::{FaceKind, FontSet, Pick, Shaped, Tier};
use crate::render::screen::{Cell, ScreenSnapshot, UnderlineStyle};

/// Largest image tu will allocate, in pixels: 128 Mpx = 512 MiB of RGBA. A
/// total (not per-side) bound, so tall-but-thin grids (e.g. 80x1000 at the
/// default size: 510x16801 px) still render.
const MAX_IMAGE_PIXELS: f64 = 128.0 * 1024.0 * 1024.0;

/// Foreground multiplier for dim/faint (SGR 2) cells — alacritty's `DIM_FACTOR`.
pub const DIM_FACTOR: f32 = 0.66;

/// Rendering parameters for a terminal screenshot.
///
/// All sizes are in CSS-style pixels. `line_height` is a multiplier on `font_size`
/// (1.2 = 120% line spacing).
#[derive(Debug, Clone)]
pub struct ScreenshotConfig {
    pub fonts: FontSet,
    pub font_size: f32,
    pub line_height: f32,
    /// If `Some((col, row))` (0-based), paint a magenta overlay on that cell to
    /// show tu's synthetic mouse cursor.
    pub mouse_cursor: Option<(u16, u16)>,
    /// When `mouse_cursor` is set: `true` paints a filled magenta block (a
    /// button is currently held), `false` paints just an outline (idle cursor).
    pub mouse_held: bool,
}

impl Default for ScreenshotConfig {
    fn default() -> Self {
        Self {
            fonts: FontSet::embedded(),
            font_size: 14.0,
            line_height: 1.2,
            mouse_cursor: None,
            mouse_held: false,
        }
    }
}

/// Builder for rendering a terminal screen to a raster image.
///
/// Construct with [`Screenshot::new`], optionally override font settings with the
/// builder methods, then call [`Screenshot::save`] or [`Screenshot::to_png`].
pub struct Screenshot {
    screen: ScreenSnapshot,
    config: ScreenshotConfig,
}

impl Screenshot {
    /// Create a screenshot renderer for the given screen snapshot with default config.
    pub fn new(screen: ScreenSnapshot) -> Self {
        Self {
            screen,
            config: ScreenshotConfig::default(),
        }
    }

    /// Use a resolved set of faces (see [`FontSet::resolve`]) instead of the
    /// embedded JetBrains Mono set.
    pub fn fonts(mut self, fonts: FontSet) -> Self {
        self.config.fonts = fonts;
        self
    }

    /// Override the font size in pixels (default: 14.0).
    pub fn font_size(mut self, size: f32) -> Self {
        self.config.font_size = size;
        self
    }

    /// Paint a magenta overlay on the given cell to show tu's synthetic mouse
    /// cursor. `held = true` draws a filled block (button held), `false` draws
    /// an outline (idle cursor).
    pub fn mouse_cursor(mut self, col: u16, row: u16, held: bool) -> Self {
        self.config.mouse_cursor = Some((col, row));
        self.config.mouse_held = held;
        self
    }

    /// Rasterize the screen to an in-memory RGBA image.
    ///
    /// # Errors
    ///
    /// Returns an error if the font size or line height is invalid.
    pub fn render(&self) -> Result<RgbaImage> {
        render_screen(&self.screen, &self.config)
    }

    /// Render and write to a PNG file.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        if ext.as_deref() != Some("png") {
            return Err(anyhow!(
                "screenshot output must be a .png file, got: {}",
                path.display()
            ));
        }
        let image = self.render()?;
        let bytes = encode_png(&image)?;
        std::fs::write(path, bytes)
            .with_context(|| format!("save screenshot to {}", path.display()))?;
        Ok(())
    }

    /// Render and encode as PNG bytes in memory, suitable for piping to stdout.
    pub fn to_png(&self) -> Result<Vec<u8>> {
        let image = self.render()?;
        encode_png(&image)
    }
}

fn encode_png(image: &RgbaImage) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(
            image.as_raw(),
            image.width(),
            image.height(),
            image::ColorType::Rgba8.into(),
        )
        .context("encode PNG screenshot")?;
    Ok(bytes)
}

/// `Err(reason)` when a `width x height` px image is too big to allocate.
fn check_image_size(width_px: f64, height_px: f64) -> Result<(), String> {
    if width_px > u32::MAX as f64 || height_px > u32::MAX as f64 {
        return Err("too large".into());
    }
    if width_px * height_px > MAX_IMAGE_PIXELS {
        return Err(format!(
            "limit {} megapixels",
            MAX_IMAGE_PIXELS / (1024.0 * 1024.0)
        ));
    }
    Ok(())
}

/// Largest scratch pixmap a color glyph is painted into (4096² px, 64 MiB);
/// a bigger one only happens at absurd font sizes, and is skipped.
const MAX_COLOR_GLYPH_PIXELS: i64 = 4096 * 4096;

/// Largest glyph drawn, in cells per side: a glyph whose outline spans more
/// (only from a hostile or broken font) is skipped, since rasterizing cost
/// grows with its pixel area (a glyph scaled ~100x took minutes).
const MAX_GLYPH_CELLS: f32 = 8.0;

/// Whether every glyph of a picked cell fits within [`MAX_GLYPH_CELLS`] cells.
fn glyphs_fit(pick: &Pick, scale: PxScale, geo: &Geometry) -> bool {
    text_fits(pick.font, &pick.text, scale, geo)
}

/// Whether glyph `id` of `font` fits within [`MAX_GLYPH_CELLS`] cells.
fn glyph_fits(font: &FontArc, id: GlyphId, scale: PxScale, geo: &Geometry) -> bool {
    let glyph = id.with_scale_and_position(scale, ab_glyph::point(0.0, geo.ascent));
    font.outline_glyph(glyph).is_none_or(|g| {
        let b = g.px_bounds();
        b.width() <= MAX_GLYPH_CELLS * geo.cell_w as f32
            && b.height() <= MAX_GLYPH_CELLS * geo.cell_h as f32
    })
}

/// Draw glyph `id` of `font` with its origin at `x` and its baseline at
/// `top + ascent`, blended the way imageproc's `draw_text_mut` blends (which
/// can only draw characters, not a shaped glyph).
fn draw_glyph(
    image: &mut RgbaImage,
    color: Rgba<u8>,
    x: i32,
    top: i32,
    scale: PxScale,
    font: &FontArc,
    id: GlyphId,
) {
    let ascent = font.as_scaled(scale).ascent();
    let glyph = id.with_scale_and_position(scale, ab_glyph::point(0.0, ascent));
    let Some(outlined) = font.outline_glyph(glyph) else {
        return;
    };
    let bounds = outlined.px_bounds();
    let (x0, y0) = (
        x + bounds.min.x.round() as i32,
        top + bounds.min.y.round() as i32,
    );
    let (w, h) = (image.width() as i32, image.height() as i32);
    outlined.draw(|gx, gy, coverage| {
        let (px, py) = (x0 + gx as i32, y0 + gy as i32);
        if (0..w).contains(&px) && (0..h).contains(&py) {
            let alpha = (color[3] as f32 * coverage.clamp(0.0, 1.0)) as u8;
            let pixel = image.get_pixel_mut(px as u32, py as u32);
            pixel.blend(&Rgba([color[0], color[1], color[2], alpha]));
        }
    });
}

/// A color (COLRv1) glyph to paint, fitted to `cells` cells.
struct ColorGlyph<'a> {
    tier: &'a Tier,
    face: &'a ttf_parser::Face<'static>,
    glyph: GlyphId,
    cells: usize,
}

/// Paint `color` with its origin at `x` and its baseline at `top + ascent`.
/// Color glyphs keep their own colors: `fg` only fills paints that ask for
/// the text color, and `faint` (SGR 2) darkens the glyph like dim text. No synthetic
/// bold or italic. Painted into a pixmap covering the glyph's cells plus
/// half a cell around them, so a glyph can't spill further.
#[allow(clippy::too_many_arguments)]
fn draw_color_glyph(
    image: &mut RgbaImage,
    color: &ColorGlyph,
    x: i32,
    top: i32,
    scale: PxScale,
    geo: &Geometry,
    fg: Rgba<u8>,
    faint: bool,
) {
    // The glyph's cells plus half a cell around them, clipped to the image
    // (in i64: absurd font sizes make huge cells), and skipped beyond
    // MAX_COLOR_GLYPH_PIXELS: the painter allocates the pixmap and a mask per
    // clip level at that size.
    let margin = (i64::from(geo.cell_w) + 1) / 2;
    let (x, top) = (i64::from(x), i64::from(top));
    let x0 = (x - margin).max(0);
    let y0 = (top - margin).max(0);
    let x1 = (x + color.cells as i64 * i64::from(geo.cell_w) + margin).min(image.width().into());
    let y1 = (top + i64::from(geo.cell_h) + margin).min(image.height().into());
    let (width, height) = (x1 - x0, y1 - y0);
    if width <= 0 || height <= 0 || width * height > MAX_COLOR_GLYPH_PIXELS {
        return;
    }
    let to_px = color
        .tier
        .glyph_transform(color.glyph, color.cells, scale)
        .post_translate((x - x0) as f32, top as f32 + geo.ascent - y0 as f32);
    let (x0, y0) = (x0 as i32, y0 as i32);
    let foreground = ttf_parser::RgbaColor::new(fg[0], fg[1], fg[2], fg[3]);
    let glyph = ttf_parser::GlyphId(color.glyph.0);
    let Some(pixmap) = crate::render::color::paint_glyph(
        color.face,
        glyph,
        to_px,
        width as u32,
        height as u32,
        foreground,
    ) else {
        return;
    };
    let (w, h) = (image.width() as i32, image.height() as i32);
    for (i, px) in pixmap.pixels().iter().enumerate() {
        if px.alpha() == 0 {
            continue;
        }
        let (ix, iy) = (
            x0 + (i as u32 % pixmap.width()) as i32,
            y0 + (i as u32 / pixmap.width()) as i32,
        );
        if !((0..w).contains(&ix) && (0..h).contains(&iy)) {
            continue;
        }
        let c = px.demultiply();
        let mut src = Rgba([c.red(), c.green(), c.blue(), c.alpha()]);
        if faint {
            src = dim(src);
        }
        image.get_pixel_mut(ix as u32, iy as u32).blend(&src);
    }
}

/// An emoji sequence drawn as one glyph over columns `start..end`.
struct Sequence<'a> {
    start: usize,
    end: usize,
    shaped: Shaped<'a>,
}

/// Emoji sequences in `row` that the fallback chain shapes into one glyph.
///
/// alacritty_terminal keeps no grapheme clusters, so a sequence is spread
/// over cells: a ZWJ ends the cell before the next emoji's, a skin tone and
/// each of a flag's regional indicators get a cell of their own. Keycaps and
/// tag flags fit in one cell (their extra characters are zero-width).
/// Regrouped here: cells joined by a trailing ZWJ or a leading skin tone, and
/// regional indicators in pairs, left to right.
fn combined_sequences<'a>(row: &[Cell], fonts: &'a FontSet) -> Vec<Sequence<'a>> {
    // (first column, column after it, text) of each character's cell.
    let units: Vec<(usize, usize, &str)> = row
        .iter()
        .enumerate()
        .filter(|(_, c)| !c.is_wide_continuation && !c.contents.is_empty())
        .map(|(col, c)| {
            let wide = row.get(col + 1).is_some_and(|n| n.is_wide_continuation);
            (col, col + 1 + usize::from(wide), c.contents.as_str())
        })
        .collect();
    let single = |s: &str, range: std::ops::RangeInclusive<char>| {
        let mut chars = s.chars();
        chars.next().is_some_and(|c| range.contains(&c)) && chars.next().is_none()
    };
    let regional = |s: &str| single(s, '\u{1F1E6}'..='\u{1F1FF}');
    let joins = |prev: &str, next: &str| {
        prev.ends_with('\u{200D}')
            || next
                .chars()
                .next()
                .is_some_and(|c| ('\u{1F3FB}'..='\u{1F3FF}').contains(&c))
    };
    let mut out = Vec::new();
    let mut i = 0;
    while i < units.len() {
        let adjacent = |j: usize| j < units.len() && units[j].0 == units[j - 1].1;
        let mut j = i + 1;
        if regional(units[i].2) {
            if adjacent(j) && regional(units[j].2) {
                j += 1;
            }
        } else {
            while adjacent(j) && joins(units[j - 1].2, units[j].2) {
                j += 1;
            }
        }
        if j - i > 1 || units[i].2.chars().nth(1).is_some() {
            let text: String = units[i..j].iter().map(|u| u.2).collect();
            if let Some(shaped) = fonts.shape_sequence(&text) {
                out.push(Sequence {
                    start: units[i].0,
                    end: units[j - 1].1,
                    shaped,
                });
            }
        }
        i = j;
    }
    out
}

/// Whether every glyph of `text` in `font` fits within [`MAX_GLYPH_CELLS`]
/// cells (used for cell contents and the mouse-cursor glyph alike).
fn text_fits(font: &impl Font, text: &str, scale: PxScale, geo: &Geometry) -> bool {
    let (max_w, max_h) = (
        MAX_GLYPH_CELLS * geo.cell_w as f32,
        MAX_GLYPH_CELLS * geo.cell_h as f32,
    );
    text.chars().all(|c| {
        let glyph = font
            .glyph_id(c)
            .with_scale_and_position(scale, ab_glyph::point(0.0, geo.ascent));
        font.outline_glyph(glyph).is_none_or(|g| {
            let b = g.px_bounds();
            b.width() <= max_w && b.height() <= max_h
        })
    })
}

/// Multiply each RGB channel by [`DIM_FACTOR`], rounding to nearest.
fn dim(c: Rgba<u8>) -> Rgba<u8> {
    let f = |v: u8| (v as f32 * DIM_FACTOR).round() as u8;
    Rgba([f(c[0]), f(c[1]), f(c[2]), c[3]])
}

/// Resolved `(foreground, background)` pixels for a cell: palette → dim → inverse.
fn cell_colors(cell: &Cell) -> (Rgba<u8>, Rgba<u8>) {
    let mut fg = color_to_rgba(cell.fg, true);
    let bg = color_to_rgba(cell.bg, false);
    if cell.attrs.dim {
        fg = dim(fg);
    }
    if cell.attrs.inverse {
        (bg, fg)
    } else {
        (fg, bg)
    }
}

/// Per-screen glyph/decoration geometry, in pixels. The grid is whole
/// pixels: every cell is `cell_w` x `cell_h`, cell `(col, row)` starts at
/// `(col * cell_w, row * cell_h)`. Only glyph drawing inside a cell is
/// fractional.
struct Geometry {
    cell_w: i32,
    cell_h: i32,
    /// Distance from the cell top to the baseline.
    ascent: f32,
    /// Decoration line thickness: `max(1, round(font_size / 14))`.
    thickness: i32,
    /// Light box-drawing line thickness: about 0.1 em, like JetBrains Mono's
    /// own line glyphs.
    box_light: i32,
}

/// `v` rounded to whole pixels, at least 1. Like a terminal, tu rounds the
/// font's metrics once; a line whose width and the cell's differ in parity
/// then sits half a pixel off centre, identically in every cell.
fn whole(v: f32) -> i32 {
    // Saturating cast: absurd sizes are caught by the image-size check.
    (v.round() as i32).max(1)
}

impl Geometry {
    fn col_x(&self, col: usize) -> i32 {
        col as i32 * self.cell_w
    }

    fn row_y(&self, row: usize) -> i32 {
        row as i32 * self.cell_h
    }
}

/// Paint `[x0, x1) × [y0, y1)` with `color`, clipped to the image.
fn fill(image: &mut RgbaImage, x0: i32, x1: i32, y0: i32, y1: i32, color: Rgba<u8>) {
    let (w, h) = (image.width() as i32, image.height() as i32);
    for y in y0.max(0)..y1.min(h) {
        for x in x0.max(0)..x1.min(w) {
            image.put_pixel(x as u32, y as u32, color);
        }
    }
}

/// Pixel bounds of one cell: columns `[x0, x1)`, rows `[top, bottom)`.
#[derive(Clone, Copy)]
struct CellBox {
    x0: i32,
    x1: i32,
    top: i32,
    bottom: i32,
}

/// Draw the underline of `style` inside `cell`. Dotted/dashed/curly patterns
/// are computed from the absolute x so they continue seamlessly across
/// adjacent cells.
fn draw_underline(
    image: &mut RgbaImage,
    geo: &Geometry,
    style: UnderlineStyle,
    cell: CellBox,
    color: Rgba<u8>,
) {
    let CellBox {
        x0,
        x1,
        top,
        bottom,
    } = cell;
    let t = geo.thickness;
    let cell_bottom = bottom;
    let baseline = top + geo.ascent.round() as i32;
    // Vertical extent of the pattern: single/dotted/dashed t, double and curly 3t.
    let extent = match style {
        UnderlineStyle::Double | UnderlineStyle::Curly => 3 * t,
        _ => t,
    };
    // One pixel below the baseline when it fits; otherwise raised just enough
    // to stay inside the cell (decorations never bleed into the next row).
    let y = (baseline + 1).min(cell_bottom - extent).max(top);
    // Rows only 1-2px tall can't fit a 3t pattern: clip to the row so
    // decorations never touch a neighbouring row.
    let clip = |image: &mut RgbaImage, xa: i32, xb: i32, ya: i32, yb: i32, c: Rgba<u8>| {
        fill(image, xa, xb, ya.max(top), yb.min(cell_bottom), c)
    };
    match style {
        UnderlineStyle::None => {}
        UnderlineStyle::Single => clip(image, x0, x1, y, y + t, color),
        UnderlineStyle::Double => {
            clip(image, x0, x1, y, y + t, color);
            clip(image, x0, x1, y + 2 * t, y + 3 * t, color);
        }
        UnderlineStyle::Curly => {
            // Triangle wave, amplitude 2t, period 8t, line thickness t.
            let amp = 2 * t;
            let period = 4 * amp;
            for x in x0..x1 {
                let p = x.rem_euclid(period);
                let off = if p < 2 * amp { p / 2 } else { (period - p) / 2 };
                let off = off.min(amp);
                clip(image, x, x + 1, y + off, y + off + t, color);
            }
        }
        UnderlineStyle::Dotted => {
            for x in x0..x1 {
                if (x / t).rem_euclid(2) == 0 {
                    clip(image, x, x + 1, y, y + t, color);
                }
            }
        }
        UnderlineStyle::Dashed => {
            for x in x0..x1 {
                if x.rem_euclid(5 * t) < 3 * t {
                    clip(image, x, x + 1, y, y + t, color);
                }
            }
        }
    }
}

/// Core rasterizer: allocates an image sized to the terminal grid, paints each cell's
/// background, then draws glyphs and decorations on top. Character width is derived
/// from the regular face's 'M' advance so the grid is monospaced regardless of which
/// font is used.
fn render_screen(screen: &ScreenSnapshot, config: &ScreenshotConfig) -> Result<RgbaImage> {
    if !config.font_size.is_finite() || config.font_size <= 0.0 {
        return Err(anyhow!("font size must be a finite number greater than 0"));
    }
    if !config.line_height.is_finite() || config.line_height <= 0.0 {
        return Err(anyhow!(
            "line height must be a finite number greater than 0"
        ));
    }

    let fonts = &config.fonts;
    let regular = &fonts.regular().font;
    let scale = PxScale::from(config.font_size);
    let scaled_regular = regular.as_scaled(scale);
    // Cells are whole pixels, as in a real terminal: every cell has the same
    // pixel size, so lines and blocks sit at the same offset in every column
    // and row, and text spacing is even. (A fractional cell width made cells
    // alternate between, say, 9 and 10 px.)
    let advance = scaled_regular.h_advance(regular.glyph_id('M'));
    let line = config.font_size * config.line_height;
    if !(advance.is_finite() && line.is_finite() && scaled_regular.ascent().is_finite()) {
        return Err(anyhow!(
            "font size {} px is out of range for a {}x{} screen",
            config.font_size,
            screen.cols(),
            screen.rows()
        ));
    }
    let geo = Geometry {
        // Saturating casts: absurd sizes are caught by the image-size check.
        cell_w: whole(advance),
        cell_h: whole(line),
        ascent: scaled_regular.ascent(),
        thickness: ((config.font_size / 14.0).round() as i32).max(1),
        box_light: {
            let em = config.font_size * regular.units_per_em().unwrap_or(1000.0)
                / regular.height_unscaled();
            whole(em * 0.1)
        },
    };

    // Fonts are validated when resolved, so a degenerate cell here means the
    // font size itself is out of range for this grid. Whole-pixel cells make
    // these exact; f64 for the limit checks below.
    let width_px = screen.cols() as f64 * geo.cell_w as f64;
    let height_px = screen.rows() as f64 * geo.cell_h as f64;
    check_image_size(width_px, height_px).map_err(|limit| {
        anyhow!(
            "a {}x{} screen at font size {} px would make a {width_px}x{height_px} px image ({limit})",
            screen.cols(),
            screen.rows(),
            config.font_size
        )
    })?;

    let width = width_px as u32;
    let height = height_px as u32;
    let mut image: RgbaImage = ImageBuffer::new(width, height);
    let full_rect = Rect::at(0, 0).of_size(width, height);
    draw_filled_rect_mut(&mut image, full_rect, Rgba([0, 0, 0, 255]));

    let col_x = |col: usize| geo.col_x(col);

    // Pass 1: backgrounds.
    for (row_idx, row) in screen.cells().iter().enumerate() {
        for (col_idx, cell) in row.iter().enumerate() {
            let (_, bg) = cell_colors(cell);
            let rect = Rect::at(geo.col_x(col_idx), geo.row_y(row_idx))
                .of_size(geo.cell_w as u32, geo.cell_h as u32);
            draw_filled_rect_mut(&mut image, rect, bg);
        }
    }

    // Pass 2: glyphs and decorations.
    for (row_idx, row) in screen.cells().iter().enumerate() {
        let (top, bottom) = (geo.row_y(row_idx), geo.row_y(row_idx + 1));

        // Emoji sequences spread over several cells: one glyph across them.
        let mut in_sequence = vec![false; row.len()];
        for seq in combined_sequences(row, fonts) {
            in_sequence[seq.start..seq.end].fill(true);
            let lead = &row[seq.start];
            if lead.attrs.hidden {
                continue;
            }
            let (fg, _) = cell_colors(lead);
            // Centred over the columns the terminal gave the sequence, fitted
            // to one cell or two.
            let cols = seq.end - seq.start;
            let tier = seq.shaped.tier;
            let font = &tier.fonts[usize::from(cols >= 2)];
            let fitted_cols = cols.min(2);
            let x = geo.col_x(seq.start) + (cols - fitted_cols) as i32 * geo.cell_w / 2;
            let glyph = seq.shaped.glyph;
            if let Some(face) = tier.color_face(glyph) {
                let color = ColorGlyph {
                    tier,
                    face,
                    glyph,
                    cells: fitted_cols,
                };
                draw_color_glyph(&mut image, &color, x, top, scale, &geo, fg, lead.attrs.dim);
            } else if glyph_fits(font, glyph, scale, &geo) {
                draw_glyph(&mut image, fg, x, top, scale, font, glyph);
                if lead.attrs.bold {
                    // Fallback fonts have no bold face: synthetic bold.
                    draw_glyph(&mut image, fg, x + 1, top, scale, font, glyph);
                }
            }
        }

        for (col_idx, cell) in row.iter().enumerate() {
            // A wide character's trailing column takes its decorations from the
            // leading cell, so underline/strike span both columns.
            let lead = if cell.is_wide_continuation && col_idx > 0 {
                &row[col_idx - 1]
            } else {
                cell
            };
            if lead.attrs.hidden {
                continue;
            }
            let (fg, _) = cell_colors(lead);
            let x0 = col_x(col_idx);
            let x1 = col_x(col_idx + 1);

            let mut chars = cell.contents.chars();
            let box_char = chars
                .next()
                .filter(|&c| boxdraw::handles(c) && chars.next().is_none());
            if let Some(c) = box_char.filter(|_| !cell.is_wide_continuation) {
                let rect = boxdraw::CellRect {
                    x0,
                    x1,
                    top,
                    bottom,
                };
                boxdraw::draw(&mut image, c, rect, fg, geo.box_light);
            } else if !cell.is_wide_continuation
                && !in_sequence[col_idx]
                && !cell.contents.is_empty()
                && cell.contents != " "
            {
                let wide = row
                    .get(col_idx + 1)
                    .is_some_and(|next| next.is_wide_continuation);
                let kind = FaceKind::for_attrs(cell.attrs.bold, cell.attrs.italic);
                let pick = fonts.pick(kind, &cell.contents, wide);
                let color = pick.tier.and_then(|tier| {
                    let glyph = pick.font.glyph_id(pick.text.chars().next()?);
                    Some(ColorGlyph {
                        tier,
                        face: tier.color_face(glyph)?,
                        glyph,
                        cells: if wide { 2 } else { 1 },
                    })
                });
                if let Some(color) = color {
                    let faint = cell.attrs.dim;
                    draw_color_glyph(&mut image, &color, x0, top, scale, &geo, fg, faint);
                } else if glyphs_fit(&pick, scale, &geo) {
                    draw_text_mut(&mut image, fg, x0, top, scale, pick.font, &pick.text);
                    if pick.synthetic_bold {
                        draw_text_mut(&mut image, fg, x0 + 1, top, scale, pick.font, &pick.text);
                    }
                }
            }

            if lead.attrs.underline != UnderlineStyle::None {
                // SGR 58 color, dimmed on dim cells like the fg (as alacritty
                // does); otherwise the resolved fg (already dimmed/inverted).
                let ul = lead
                    .underline_color
                    .map(|c| {
                        let c = color_to_rgba(c, true);
                        if lead.attrs.dim {
                            dim(c)
                        } else {
                            c
                        }
                    })
                    .unwrap_or(fg);
                draw_underline(
                    &mut image,
                    &geo,
                    lead.attrs.underline,
                    CellBox {
                        x0,
                        x1,
                        top,
                        bottom,
                    },
                    ul,
                );
            }
            if lead.attrs.strikeout {
                let baseline = top as f32 + geo.ascent;
                let center = (baseline - 0.3 * geo.ascent).round() as i32;
                // Kept inside the row; `.max(top)` last so a row thinner than
                // the line (sub-pixel font sizes) can't invert the bounds.
                let y0 = (center - geo.thickness / 2)
                    .min(bottom - geo.thickness)
                    .max(top);
                fill(&mut image, x0, x1, y0, (y0 + geo.thickness).min(bottom), fg);
            }
        }
    }

    if let Some((cur_col, cur_row)) = config.mouse_cursor {
        if cur_col < screen.cols() && cur_row < screen.rows() {
            paint_mouse_cursor(
                &mut image,
                cur_col,
                cur_row,
                &geo,
                scale,
                // From the fallback chain too: a --font may lack △.
                fonts.pick(FaceKind::Regular, "△", false).font,
                config.mouse_held,
            );
        }
    }

    Ok(image)
}

/// tu's signature mouse-cursor magenta. Bright enough to spot at a glance,
/// uncommon enough to avoid colliding with typical TUI palettes.
const MOUSE_CURSOR_RGBA: Rgba<u8> = Rgba([255, 0, 200, 255]);
const MOUSE_CURSOR_HELD_FG: Rgba<u8> = Rgba([255, 255, 255, 255]);

/// Paint the synthetic mouse cursor at the given cell as a triangle glyph
/// (`△`). Idle = magenta `△` on the existing background; held =
/// bright-white `△` on a filled magenta cell, so a held button is unmistakable.
fn paint_mouse_cursor(
    image: &mut RgbaImage,
    cur_col: u16,
    cur_row: u16,
    geo: &Geometry,
    scale: PxScale,
    font: &impl Font,
    held: bool,
) {
    let (x, y) = (geo.col_x(cur_col as usize), geo.row_y(cur_row as usize));
    let (w, h) = (geo.cell_w as u32, geo.cell_h as u32);

    let glyph_color = if held {
        // Magenta cell behind a bright-white glyph.
        draw_filled_rect_mut(image, Rect::at(x, y).of_size(w, h), MOUSE_CURSOR_RGBA);
        MOUSE_CURSOR_HELD_FG
    } else {
        // Glyph on top of whatever the inner app drew.
        MOUSE_CURSOR_RGBA
    };

    // The cursor glyph gets the same size guard as cell glyphs.
    if text_fits(font, "△", scale, geo) {
        draw_text_mut(image, glyph_color, x, y, scale, font, "△");
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::Screenshot;
    use crate::render::screen::ScreenSnapshot;

    /// Feed `bytes` to a fresh emulator and wrap the screen in a renderer.
    fn shot(rows: u16, cols: u16, bytes: &[u8]) -> Screenshot {
        let mut parser = crate::emu::Parser::new(rows, cols, 0);
        parser.process(bytes);
        Screenshot::new(ScreenSnapshot::from_vt100(parser.screen()))
    }

    #[test]
    fn saves_png() {
        let screenshot = shot(4, 20, b"\x1b[32mhello\x1b[0m");

        let base = std::env::temp_dir().join(format!(
            "tu-screenshot-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let png = base.with_extension("png");
        let gif = base.with_extension("gif");

        screenshot.save(&png).unwrap();
        assert!(screenshot.save(&gif).is_err());

        let _ = std::fs::remove_file(png);
    }

    #[test]
    fn truecolor_background_renders_exact_rgb() {
        let image = shot(2, 10, b"\x1b[48;2;38;35;53m   \x1b[0m")
            .render()
            .unwrap();
        // Cell (0,0) is a space with a 24-bit background — no glyph drawn on
        // top, so a pixel inside it must be exactly the requested RGB.
        assert_eq!(image.get_pixel(2, 2).0, [38, 35, 53, 255]);
    }

    #[test]
    fn rejects_invalid_font_size() {
        let screenshot = shot(2, 4, b"hi").font_size(0.0);
        assert!(screenshot.render().is_err());
    }

    // --- #30: text attributes -------------------------------------------

    use crate::render::fonts::{FaceKind, FontPaths, FontSet};
    use image::RgbaImage;

    const SIZE: f32 = 28.0;

    fn render(cols: u16, bytes: &[u8]) -> RgbaImage {
        shot(1, cols, bytes).font_size(SIZE).render().unwrap()
    }

    /// Pixel bounds `[x0, x1) × [y0, y1)` of cell `col` in row 0 at [`SIZE`].
    fn cell_rect(col: u32) -> (u32, u32, u32, u32) {
        let fonts = FontSet::embedded();
        let f = &fonts.regular().font;
        use ab_glyph::{Font, ScaleFont};
        let cw = super::whole(f.as_scaled(SIZE).h_advance(f.glyph_id('M'))) as f32;
        let lh = super::whole(SIZE * 1.2) as f32;
        let x0 = (col as f32 * cw).round() as u32;
        let x1 = ((col + 1) as f32 * cw).round() as u32;
        (x0, x1, 0, lh.round() as u32)
    }

    fn center(img: &RgbaImage, col: u32) -> [u8; 4] {
        let (x0, x1, y0, y1) = cell_rect(col);
        img.get_pixel((x0 + x1) / 2, (y0 + y1) / 2).0
    }

    /// Pixels in cell `col`, rows `[ya, yb)`, that differ from `bg`.
    fn ink_in(img: &RgbaImage, col: u32, ya: u32, yb: u32, bg: [u8; 4]) -> usize {
        let (x0, x1, _, _) = cell_rect(col);
        let mut n = 0;
        for y in ya..yb.min(img.height()) {
            for x in x0..x1.min(img.width()) {
                if img.get_pixel(x, y).0 != bg {
                    n += 1;
                }
            }
        }
        n
    }

    fn cell_ink(img: &RgbaImage, col: u32, bg: [u8; 4]) -> usize {
        let (_, _, y0, y1) = cell_rect(col);
        ink_in(img, col, y0, y1, bg)
    }

    const BLACK: [u8; 4] = [0, 0, 0, 255];

    #[test]
    fn dim_scales_truecolor_fg_by_0_66() {
        let img = render(2, "\x1b[2;38;2;200;200;200m█".as_bytes());
        assert_eq!(center(&img, 0), [132, 132, 132, 255]);
        let img = render(2, "\x1b[38;2;200;200;200m█".as_bytes());
        assert_eq!(center(&img, 0), [200, 200, 200, 255]);
    }

    #[test]
    fn dim_scales_default_fg() {
        let img = render(2, "\x1b[2m█".as_bytes());
        assert_eq!(center(&img, 0), [168, 168, 168, 255]);
    }

    #[test]
    fn dim_applies_to_high_palette_indices_too() {
        // alacritty skips dim for indices >= 16; tu dims uniformly.
        let img = render(2, "\x1b[2;38;5;250m█".as_bytes());
        assert_eq!(center(&img, 0), [124, 124, 124, 255]);
    }

    #[test]
    fn dim_then_inverse_puts_dimmed_fg_in_background() {
        // Space with dim+inverse: the cell background is the dimmed default fg.
        let img = render(2, b"\x1b[2;7m \x1b[0m");
        assert_eq!(center(&img, 0), [168, 168, 168, 255]);
    }

    #[test]
    fn bold_has_more_ink_than_regular() {
        let regular = cell_ink(&render(2, b"M"), 0, BLACK);
        let bold = cell_ink(&render(2, b"\x1b[1mM"), 0, BLACK);
        assert!(bold > regular, "bold {bold} <= regular {regular}");
    }

    #[test]
    fn bold_does_not_brighten_color() {
        let a = render(2, "\x1b[31m█".as_bytes());
        let b = render(2, "\x1b[1;31m█".as_bytes());
        assert_eq!(center(&a, 0), center(&b, 0));
    }

    #[test]
    fn italic_changes_the_glyph() {
        let a = render(2, b"M");
        let b = render(2, b"\x1b[3mM");
        assert_ne!(a.as_raw(), b.as_raw());
    }

    #[test]
    fn hidden_draws_background_only() {
        let img = render(2, b"\x1b[8;4;9;41mX\x1b[0m");
        let bg = center(&img, 0);
        assert_eq!(bg, [128, 0, 0, 255]);
        assert_eq!(cell_ink(&img, 0, bg), 0);
    }

    #[test]
    fn underline_sits_in_the_bottom_of_the_cell() {
        let img = render(2, b"\x1b[4m \x1b[0m");
        let (_, _, y0, y1) = cell_rect(0);
        let mid = (y0 + y1) / 2;
        assert_eq!(
            ink_in(&img, 0, y0, mid, BLACK),
            0,
            "nothing in the top half"
        );
        assert!(
            ink_in(&img, 0, mid, y1, BLACK) > 0,
            "line in the bottom half"
        );
        // Drawn in the fg (white by default).
        let mut found = false;
        for y in mid..y1 {
            found |= img.get_pixel(cell_rect(0).0 + 1, y).0 == [255, 255, 255, 255];
        }
        assert!(found);
    }

    #[test]
    fn underline_uses_sgr58_color_when_set() {
        let img = render(2, b"\x1b[4;58;2;10;200;30m \x1b[0m");
        let (x0, _, y0, y1) = cell_rect(0);
        let colored = (y0..y1).any(|y| img.get_pixel(x0 + 1, y).0 == [10, 200, 30, 255]);
        assert!(colored);
        let white = (y0..y1).any(|y| img.get_pixel(x0 + 1, y).0 == [255, 255, 255, 255]);
        assert!(!white);
    }

    #[test]
    fn out_of_range_font_sizes_are_errors_not_panics() {
        // Cells are at least 1 px: a vanishing size renders 1 px cells
        // (blank) instead of a zero-sized image.
        let img = shot(2, 4, b"hi").font_size(1e-45).render().unwrap();
        assert_eq!((img.width(), img.height()), (4, 2));
        let err = shot(40, 120, b"hi").font_size(1000.0).render().unwrap_err();
        assert!(err.to_string().contains("120x40 screen"), "{err}");
        assert!(err.to_string().contains("megapixels"), "{err}");
        // Absurd sizes (no parser cap any more) hit the image limit cleanly.
        let err = shot(2, 4, b"hi").font_size(1e9).render().unwrap_err();
        assert!(err.to_string().contains("image"), "{err}");
        // A big-but-sane size still renders.
        assert!(shot(2, 4, b"hi").font_size(200.0).render().is_ok());
    }

    #[test]
    fn cells_are_whole_pixels() {
        // 120x40 at 18 px: an 8.18 x 21.6 px cell becomes 8 x 22, so the
        // image is exactly cols x rows cells, every cell the same size.
        let img = shot(40, 120, b"x").font_size(18.0).render().unwrap();
        assert_eq!((img.width(), img.height()), (120 * 8, 40 * 22));
        // Tiny sizes still get 1 px cells rather than none.
        let img = shot(2, 4, b"hi").font_size(0.5).render().unwrap();
        assert_eq!((img.width(), img.height()), (4, 2));
    }

    #[test]
    fn tall_thin_screens_are_within_the_image_limit() {
        // 80x1000 at the default 14 px is 480x17000 px (~8.2 Mpx): allowed.
        // Checked without allocating.
        assert!(super::check_image_size(480.0, 17000.0).is_ok());
        assert!(super::check_image_size(36364.0, 48000.0).is_err());
        assert!(super::check_image_size(1.0, 5e9).is_err());
    }

    #[test]
    fn oversized_glyphs_are_skipped() {
        use crate::render::screen::Cell;
        let fonts = FontSet::embedded();
        let cell = Cell {
            contents: "M".into(),
            ..Cell::default()
        };
        let scale = ab_glyph::PxScale::from(14.0);
        let geo = |cw: i32, lh: i32| super::Geometry {
            cell_w: cw,
            cell_h: lh,
            ascent: 14.0,
            thickness: 1,
            box_light: 1,
        };
        // A normal 14 px cell fits; a glyph >8 cells across (here: a 100 px
        // glyph in 1 px cells) is skipped.
        let pick = fonts.pick(FaceKind::Regular, &cell.contents, false);
        assert!(super::glyphs_fit(&pick, scale, &geo(8, 17)));
        let huge = ab_glyph::PxScale::from(100.0);
        assert!(!super::glyphs_fit(&pick, huge, &geo(1, 1)));
    }

    #[test]
    fn hostile_kern_font_renders_instead_of_panicking() {
        let font = crate::render::fonts::tests::hostile_kern_font();
        let (fonts, _) = FontSet::resolve_bytes([Some(font), None, None, None]).unwrap();
        let mut parser = crate::emu::Parser::new(1, 8, 0);
        parser.process("e\u{301} cafe\u{301}".as_bytes());
        let img = Screenshot::new(ScreenSnapshot::from_vt100(parser.screen()))
            .fonts(fonts)
            .render()
            .unwrap();
        assert!(img.pixels().any(|p| p.0 != BLACK));
    }

    /// JetBrains Mono shrunk so it passes every resolve-time check (M is
    /// 0.5x the font size, line height 0.25 em) yet its outlines, still in
    /// 1000-unit ems, render ~60x too big.
    fn huge_glyph_font() -> Vec<u8> {
        let font = crate::render::fonts::EMBEDDED_FOR_TESTS;
        let mut out = font.to_vec();
        let n = u16::from_be_bytes([font[4], font[5]]) as usize;
        let off = |tag: &[u8; 4]| {
            (0..n)
                .map(|t| 12 + 16 * t)
                .find(|&r| &font[r..r + 4] == tag)
                .map(|r| u32::from_be_bytes(font[r + 8..r + 12].try_into().unwrap()) as usize)
                .unwrap()
        };
        let (head, hhea, os2, hmtx) = (off(b"head"), off(b"hhea"), off(b"OS/2"), off(b"hmtx"));
        out[head + 18..head + 20].copy_from_slice(&16u16.to_be_bytes()); // unitsPerEm
        out[hhea + 4..hhea + 10].fill(0);
        out[hhea + 4..hhea + 6].copy_from_slice(&4i16.to_be_bytes()); // ascender
        out[os2 + 68..os2 + 78].fill(0);
        out[os2 + 68..os2 + 70].copy_from_slice(&4i16.to_be_bytes()); // typo ascender
        out[os2 + 74..os2 + 76].copy_from_slice(&4u16.to_be_bytes()); // win ascent
        let long = u16::from_be_bytes([font[hhea + 34], font[hhea + 35]]) as usize;
        for i in 0..long {
            out[hmtx + 4 * i..hmtx + 4 * i + 2].copy_from_slice(&2u16.to_be_bytes());
        }
        out
    }

    #[test]
    fn oversized_glyphs_and_cursor_are_skipped_when_rendering() {
        let (fonts, _) =
            FontSet::resolve_bytes([Some(huge_glyph_font()), None, None, None]).unwrap();
        // Glyphs and cursor on the bottom row of a big grid: the huge outlines
        // (side bearings ~250 px; the cursor's sits ~200 px above its
        // baseline) grow up and right from there across the image, so
        // drawing either would show.
        let mut parser = crate::emu::Parser::new(16, 60, 0);
        parser.process(format!("{}MM", "\r\n".repeat(15)).as_bytes());
        let started = std::time::Instant::now();
        let img = Screenshot::new(ScreenSnapshot::from_vt100(parser.screen()))
            .fonts(fonts)
            .mouse_cursor(3, 15, false)
            .render()
            .unwrap();
        // Neither the cell glyphs nor the cursor glyph were drawn.
        assert!(img.pixels().all(|p| p.0 == BLACK));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn sgr58_color_is_dimmed_on_dim_cells() {
        let img = render(2, b"\x1b[2;4;58;2;200;200;200m \x1b[0m");
        let (x0, _, y0, y1) = cell_rect(0);
        assert!((y0..y1).any(|y| img.get_pixel(x0 + 1, y).0 == [132, 132, 132, 255]));
    }

    #[test]
    fn strikethrough_sits_in_the_middle_band() {
        let img = render(2, b"\x1b[9;38;2;10;200;30m \x1b[0m");
        let (x0, _, y0, y1) = cell_rect(0);
        let h = y1 - y0;
        assert!(
            (y0..y1).any(|y| img.get_pixel(x0 + 1, y).0 == [10, 200, 30, 255]),
            "strike drawn in the fg color"
        );
        assert!(ink_in(&img, 0, y0 + h / 4, y0 + 3 * h / 4, BLACK) > 0);
        assert_eq!(ink_in(&img, 0, y0, y0 + h / 4, BLACK), 0);
        assert_eq!(ink_in(&img, 0, y0 + 3 * h / 4, y1, BLACK), 0);
    }

    #[test]
    fn underline_styles_are_pairwise_distinct() {
        let styles = ["4", "4:2", "4:3", "4:4", "4:5"];
        let imgs: Vec<Vec<u8>> = styles
            .iter()
            .map(|s| {
                render(6, format!("\x1b[{s}m    \x1b[0m").as_bytes())
                    .as_raw()
                    .clone()
            })
            .collect();
        for i in 0..imgs.len() {
            assert!(
                imgs[i].chunks(4).any(|px| px != BLACK),
                "{} draws",
                styles[i]
            );
            for j in i + 1..imgs.len() {
                assert_ne!(imgs[i], imgs[j], "{} vs {}", styles[i], styles[j]);
            }
        }
    }

    #[test]
    fn decorations_never_bleed_into_neighbouring_rows() {
        // Decorate the middle row of three and require rows 0 and 2 to stay
        // pure background, across font sizes. Includes 1-2px rows (no
        // panic, no bleed).
        let mut size = 0.5f32;
        while size <= 40.0 {
            for s in ["4", "4:2", "4:3", "4:4", "4:5", "9"] {
                let mut parser = crate::emu::Parser::new(3, 4, 0);
                parser.process(format!("\r\n\x1b[{s}m    \x1b[0m").as_bytes());
                let img = Screenshot::new(ScreenSnapshot::from_vt100(parser.screen()))
                    .font_size(size)
                    .render()
                    .unwrap();
                let lh = super::whole(size * 1.2) as u32;
                let (row1, row2) = (lh, 2 * lh);
                for y in (0..row1).chain(row2..img.height()) {
                    for x in 0..img.width() {
                        assert_eq!(
                            img.get_pixel(x, y).0,
                            BLACK,
                            "SGR {s} at {size}px bleeds into ({x},{y})"
                        );
                    }
                }
            }
            size += 0.5;
        }
    }

    #[test]
    fn wide_char_decorations_span_both_columns() {
        // Compare with and without the underline, so the check holds whether
        // or not a glyph is drawn for the wide character (#19 fallback).
        let plain = render(4, "中".as_bytes());
        let underlined = render(4, "\x1b[4m中\x1b[0m".as_bytes());
        let (_, _, y0, y1) = cell_rect(1);
        assert!(
            ink_in(&underlined, 1, y0, y1, BLACK) > ink_in(&plain, 1, y0, y1, BLACK),
            "continuation column underlined"
        );
    }

    #[test]
    fn synthetic_bold_from_user_font_has_more_ink() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/render/fonts/JetBrainsMono-Regular.ttf"
        );
        let (fonts, _) = FontSet::resolve(&FontPaths {
            regular: Some(path.into()),
            ..Default::default()
        })
        .unwrap();
        assert!(fonts.face(FaceKind::Bold).synthetic_bold);
        let draw = |bytes: &[u8]| {
            let mut parser = crate::emu::Parser::new(1, 2, 0);
            parser.process(bytes);
            Screenshot::new(ScreenSnapshot::from_vt100(parser.screen()))
                .fonts(fonts.clone())
                .font_size(SIZE)
                .render()
                .unwrap()
        };
        let regular = cell_ink(&draw(b"M"), 0, BLACK);
        let bold = cell_ink(&draw(b"\x1b[1mM"), 0, BLACK);
        assert!(bold > regular, "synthetic bold {bold} <= regular {regular}");
        // Italic from a lone --font stays upright: identical to regular.
        assert_eq!(draw(b"M").as_raw(), draw(b"\x1b[3mM").as_raw());
    }

    /// Cell `col`'s pixels, row by row (cells of equal width compare).
    fn cell_pixels(img: &RgbaImage, col: u32) -> Vec<[u8; 4]> {
        let (x0, x1, _, _) = cell_rect(col);
        let w = cell_rect(0).1 - cell_rect(0).0;
        (0..img.height())
            .flat_map(|y| (x0..(x0 + w).min(x1)).map(move |x| (x, y)))
            .map(|(x, y)| img.get_pixel(x, y).0)
            .collect()
    }

    /// Rows `[y0, y1)` of cell `col` that hold any ink.
    fn ink_rows(img: &RgbaImage, col: u32) -> (u32, u32) {
        let (x0, x1, _, _) = cell_rect(col);
        let rows: Vec<u32> = (0..img.height())
            .filter(|&y| (x0..x1).any(|x| img.get_pixel(x, y).0 != BLACK))
            .collect();
        (rows[0], rows[rows.len() - 1] + 1)
    }

    #[test]
    fn fallback_glyphs_draw_in_their_cell_on_the_shared_baseline() {
        // ◐ (fallback) and ● (JetBrains Mono): both drawn, inside their
        // own cells, on the same vertical band.
        // (Two spaces between: JetBrains Mono's ● itself bleeds a pixel left.)
        let img = render(5, "◐  ●".as_bytes());
        assert!(cell_ink(&img, 0, BLACK) > 0);
        assert_eq!(cell_ink(&img, 1, BLACK), 0, "◐ spills into the next cell");
        let (fb_top, fb_bottom) = ink_rows(&img, 0);
        let (top, bottom) = ink_rows(&img, 3);
        assert!(fb_top.abs_diff(top) <= 2 && fb_bottom.abs_diff(bottom) <= 2);
        // Not the .notdef box a character nothing covers gets.
        let tofu = render(4, "\u{10FFFD}".as_bytes());
        assert!(cell_ink(&tofu, 0, BLACK) > 0);
        assert_ne!(cell_pixels(&img, 0), cell_pixels(&tofu, 0));
    }

    #[test]
    fn braille_spinner_frames_differ() {
        // Every frame is drawn, and they are not all the same box.
        let img = render(4, "⠋⠙".as_bytes());
        assert!(cell_ink(&img, 0, BLACK) > 0 && cell_ink(&img, 1, BLACK) > 0);
        assert_ne!(cell_pixels(&img, 0), cell_pixels(&img, 1));
    }

    #[test]
    fn missing_variation_selector_draws_no_box_in_the_next_cell() {
        let img = render(4, "✓\u{FE0F}".as_bytes());
        assert!(cell_ink(&img, 0, BLACK) > 0);
        assert_eq!(cell_ink(&img, 1, BLACK), 0);
    }

    #[test]
    fn emoji_sequences_are_regrouped_across_cells() {
        let fonts = FontSet::embedded();
        let mut parser = crate::emu::Parser::new(1, 30, 0);
        parser.process("👨\u{200D}👩\u{200D}👧🇧🇷🇺🇸👍🏽1\u{FE0F}\u{20E3}ab🇧".as_bytes());
        let snap = ScreenSnapshot::from_vt100(parser.screen());
        let spans: Vec<(usize, usize)> = super::combined_sequences(&snap.cells()[0], &fonts)
            .iter()
            .map(|s| (s.start, s.end))
            .collect();
        // family (3 wide emoji), two flags (2 narrow indicators each), thumb
        // + tone (2 wide), keycap (1 cell); not "ab" nor the lone indicator.
        assert_eq!(spans, [(0, 6), (6, 8), (8, 10), (10, 14), (14, 15)]);
    }

    /// Columns of `img` holding ink.
    fn ink_columns(img: &RgbaImage) -> (u32, u32) {
        let cols: Vec<u32> = (0..img.width())
            .filter(|&x| (0..img.height()).any(|y| img.get_pixel(x, y).0 != BLACK))
            .collect();
        (cols[0], cols[cols.len() - 1] + 1)
    }

    #[test]
    fn combined_emoji_is_one_glyph_centred_over_its_columns() {
        // A family spans 6 columns; drawn uncombined it would fill them, as
        // three faces. Combined: one glyph, two cells wide, in the middle.
        let img = render(8, "👨\u{200D}👩\u{200D}👧".as_bytes());
        let (x0, x1) = ink_columns(&img);
        let (start, end) = (cell_rect(0).0, cell_rect(5).1);
        let two_cells = cell_rect(1).1 - cell_rect(0).0;
        assert!(
            x1 - x0 <= two_cells + 2,
            "ink {x0}..{x1} wider than 2 cells"
        );
        let mid = (x0 + x1) as i32 / 2 - (start + end) as i32 / 2;
        assert!(
            mid.abs() <= 2,
            "ink {x0}..{x1} not centred in {start}..{end}"
        );
        // A flag is one glyph across its two (narrow) columns: wider than
        // one cell, and inside the two.
        let img = render(4, "🇧🇷".as_bytes());
        let (x0, x1) = ink_columns(&img);
        let one_cell = cell_rect(0).1 - cell_rect(0).0;
        assert!(x1 - x0 > one_cell && x1 <= cell_rect(1).1 + 1, "{x0}..{x1}");
    }

    /// Pixels of `img` that are clearly colored (not grey), and the
    /// brightest channel seen.
    fn colorful(img: &RgbaImage) -> (usize, u8) {
        let mut n = 0;
        let mut max = 0;
        for p in img.pixels() {
            let [r, g, b, _] = p.0;
            max = max.max(r).max(g).max(b);
            if r.max(g).max(b) - r.min(g).min(b) > 60 {
                n += 1;
            }
        }
        (n, max)
    }

    #[test]
    fn emoji_are_painted_in_color() {
        let plain = render(4, "😀".as_bytes());
        let (n, _) = colorful(&plain);
        assert!(n > 20, "😀 has {n} colored pixels");
        // SGR colors don't tint a color glyph...
        let red = render(4, "\x1b[31m😀".as_bytes());
        assert_eq!(plain.as_raw(), red.as_raw());
        // ...but dim darkens it.
        let (_, bright) = colorful(&plain);
        let (_, dimmed) = colorful(&render(4, "\x1b[2m😀".as_bytes()));
        assert!(dimmed < bright, "dim {dimmed} >= {bright}");
        // A flag combined from two cells: Brazil's green and yellow.
        let flag = render(4, "🇧🇷".as_bytes());
        let green = flag
            .pixels()
            .filter(|p| p[1] > 120 && p[0] < 100 && p[2] < 100)
            .count();
        let yellow = flag
            .pixels()
            .filter(|p| p[0] > 180 && p[1] > 180 && p[2] < 90)
            .count();
        assert!(green > 10 && yellow > 5, "green {green}, yellow {yellow}");
    }

    #[test]
    fn progress_bars_and_borders_have_no_seams() {
        // A █ bar and a │ border at a fractional cell width (#19 review):
        // every pixel of the bar's cells is lit, and the border is unbroken
        // from row to row.
        for size in [14.0, 20.0, 23.3] {
            let mut parser = crate::emu::Parser::new(3, 20, 0);
            parser.process("│████████████████\r\n│\r\n│".as_bytes());
            let img = Screenshot::new(ScreenSnapshot::from_vt100(parser.screen()))
                .font_size(size)
                .render()
                .unwrap();
            let fonts = FontSet::embedded();
            let f = &fonts.regular().font;
            use ab_glyph::{Font, ScaleFont};
            let cw = super::whole(f.as_scaled(size).h_advance(f.glyph_id('M'))) as f32;
            let (x0, x1) = (cw as u32, (17.0 * cw) as u32);
            let bottom = super::whole(size * 1.2) as u32;
            for y in 0..bottom {
                for x in x0..x1 {
                    assert_ne!(
                        img.get_pixel(x, y).0,
                        BLACK,
                        "seam at ({x},{y}) size {size}"
                    );
                }
            }
            let border = (0..x0).find(|&x| img.get_pixel(x, 0).0 != BLACK).unwrap();
            let rows = 3 * super::whole(size * 1.2) as u32;
            assert!(
                (0..rows).all(|y| img.get_pixel(border, y).0 != BLACK),
                "size {size}"
            );
        }
    }

    #[test]
    fn box_lines_sit_at_the_same_offset_in_every_cell() {
        // Every cell is the same whole-pixel size, so each kind of line is
        // drawn at the same offset in every column and every row, at every
        // font size (#19 review: lines used to shift by a pixel between
        // columns of a fractional grid).
        let fonts = FontSet::embedded();
        let f = &fonts.regular().font;
        use ab_glyph::{Font, ScaleFont};
        for size in 8..=40 {
            let size = size as f32;
            let mut parser = crate::emu::Parser::new(6, 7, 0);
            parser.process("│║┃│║┃│\r\n──═══━━\r\n──═══━━\r\n│║┃│║┃│".as_bytes());
            let img = Screenshot::new(ScreenSnapshot::from_vt100(parser.screen()))
                .font_size(size)
                .render()
                .unwrap();
            let cw = super::whole(f.as_scaled(size).h_advance(f.glyph_id('M'))) as u32;
            let lh = super::whole(size * 1.2) as u32;
            // Lit x offsets of the vertical line in (col, row).
            let across = |col: u32, row: u32| -> Vec<u32> {
                (0..cw)
                    .filter(|&x| img.get_pixel(col * cw + x, row * lh + lh / 2).0 != BLACK)
                    .collect()
            };
            // Lit y offsets of the horizontal line in (col, row).
            let down = |col: u32, row: u32| -> Vec<u32> {
                (0..lh)
                    .filter(|&y| img.get_pixel(col * cw + cw / 2, row * lh + y).0 != BLACK)
                    .collect()
            };
            for (a, b) in [(0, 3), (1, 4), (2, 5), (0, 6)] {
                assert!(
                    !across(a, 0).is_empty(),
                    "nothing drawn, col {a} at {size}px"
                );
                assert_eq!(across(a, 0), across(b, 0), "cols {a}/{b} at {size}px");
                assert_eq!(across(a, 0), across(a, 3), "rows 0/3, col {a} at {size}px");
            }
            for (a, b) in [(0, 1), (2, 4), (5, 6)] {
                assert!(!down(a, 1).is_empty(), "nothing drawn, col {a} at {size}px");
                assert_eq!(down(a, 1), down(b, 1), "cols {a}/{b} at {size}px");
                assert_eq!(down(a, 1), down(a, 2), "rows 1/2, col {a} at {size}px");
            }
        }
    }

    #[test]
    fn stacked_braille_has_no_stripes() {
        // A braille graph is ⣿ cells stacked: through the whole renderer the
        // dot rows must be evenly spaced across cell edges (a font's braille
        // left a wider black gap every 4 dot rows).
        for size in [14.0, 20.0, 28.0] {
            let mut parser = crate::emu::Parser::new(3, 2, 0);
            parser.process("⣿\r\n⣿\r\n⣿".as_bytes());
            let img = Screenshot::new(ScreenSnapshot::from_vt100(parser.screen()))
                .font_size(size)
                .render()
                .unwrap();
            let fonts = FontSet::embedded();
            let f = &fonts.regular().font;
            use ab_glyph::{Font, ScaleFont};
            let cw = super::whole(f.as_scaled(size).h_advance(f.glyph_id('M'))) as u32;
            let lh = super::whole(size * 1.2) as f32;
            let x = cw / 4; // centre of the left dot column
            let mut centres = Vec::new();
            let mut start = None;
            for y in 0..=img.height() {
                let lit = y < img.height() && img.get_pixel(x, y).0[0] > 100;
                match (lit, start) {
                    (true, None) => start = Some(y),
                    (false, Some(s)) => {
                        centres.push((s + y - 1) as f32 / 2.0);
                        start = None;
                    }
                    _ => {}
                }
            }
            assert_eq!(centres.len(), 12, "{size}px: {centres:?}");
            let gaps: Vec<f32> = centres.windows(2).map(|p| p[1] - p[0]).collect();
            for g in &gaps {
                assert!(
                    (g - lh / 4.0).abs() <= 1.0,
                    "{size}px: uneven dot rows {gaps:?}"
                );
            }
        }
    }
}

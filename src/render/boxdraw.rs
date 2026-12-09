//! Box drawing (U+2500–U+257F), block elements (U+2580–U+259F) and Braille
//! patterns (U+2800–U+28FF) drawn as shapes on the exact cell rectangle, the
//! way terminals (Alacritty, kitty, WezTerm, foot) do, instead of with font
//! glyphs. Font glyphs for these stop short of a cell: JetBrains Mono's █ is
//! one font size tall in a row of 1.2× that, and its │ falls a pixel short,
//! so bars, borders and shading would show seams; a font's Braille dots sit
//! inside its em box, so stacked Braille cells (graphs) would show a wider
//! gap every four dot rows.
//!
//! Lines and Braille dots are snapped to the pixel grid so they line up across
//! cells; arcs, diagonals and large Braille dots are antialiased with
//! tiny-skia.

use image::{Pixel, Rgba, RgbaImage};
use tiny_skia::{FillRule, LineCap, Paint, PathBuilder, Pixmap, Stroke, Transform};

/// Pixel bounds of one cell: columns `[x0, x1)`, rows `[top, bottom)`.
#[derive(Clone, Copy, Debug)]
pub struct CellRect {
    pub x0: i32,
    pub x1: i32,
    pub top: i32,
    pub bottom: i32,
}

/// Largest pixmap an antialiased arc, diagonal or set of Braille dots is
/// drawn into (one cell).
const MAX_STROKE_PIXELS: u64 = 4096 * 4096;

/// Line weights, per arm.
const NONE: u8 = 0;
const LIGHT: u8 = 1;
const HEAVY: u8 = 2;
const DOUBLE: u8 = 3;

/// The arms of U+2500..=U+257F: `up | right << 2 | down << 4 | left << 6`,
/// each a weight (0 none, 1 light, 2 heavy, 3 double). Derived from the
/// characters' Unicode names ("BOX DRAWINGS DOWN LIGHT AND RIGHT HEAVY": down
/// light, right heavy). 0 marks the dashes, arcs and diagonals, drawn
/// separately.
#[rustfmt::skip]
const ARMS: [u8; 128] = [
    0x44, 0x88, 0x11, 0x22, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x14, 0x18, 0x24, 0x28,
    0x50, 0x90, 0x60, 0xA0, 0x05, 0x09, 0x06, 0x0A,
    0x41, 0x81, 0x42, 0x82, 0x15, 0x19, 0x16, 0x25,
    0x26, 0x1A, 0x29, 0x2A, 0x51, 0x91, 0x52, 0x61,
    0x62, 0x92, 0xA1, 0xA2, 0x54, 0x94, 0x58, 0x98,
    0x64, 0xA4, 0x68, 0xA8, 0x45, 0x85, 0x49, 0x89,
    0x46, 0x86, 0x4A, 0x8A, 0x55, 0x95, 0x59, 0x99,
    0x56, 0x65, 0x66, 0x96, 0x5A, 0xA5, 0x69, 0x9A,
    0xA9, 0xA6, 0x6A, 0xAA, 0x00, 0x00, 0x00, 0x00,
    0xCC, 0x33, 0x1C, 0x34, 0x3C, 0xD0, 0x70, 0xF0,
    0x0D, 0x07, 0x0F, 0xC1, 0x43, 0xC3, 0x1D, 0x37,
    0x3F, 0xD1, 0x73, 0xF3, 0xDC, 0x74, 0xFC, 0xCD,
    0x47, 0xCF, 0xDD, 0x77, 0xFF, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x40, 0x01, 0x04, 0x10,
    0x80, 0x02, 0x08, 0x20, 0x48, 0x21, 0x84, 0x12,
];

/// Whether `c` is drawn here rather than from a font.
pub fn handles(c: char) -> bool {
    ('\u{2500}'..='\u{259F}').contains(&c) || ('\u{2800}'..='\u{28FF}').contains(&c)
}

/// Draw `c` (see [`handles`]) filling `cell` in `fg`. `light` is the light
/// line thickness in pixels; heavy lines are twice that, and double lines
/// are two light strokes a light thickness apart.
pub fn draw(image: &mut RgbaImage, c: char, cell: CellRect, fg: Rgba<u8>, light: i32) {
    let cp = c as u32;
    let light = light.max(1);
    if (0x2800..=0x28FF).contains(&cp) {
        braille(image, cp, cell, fg);
        return;
    }
    if (0x2580..=0x259F).contains(&cp) {
        block(image, cp, cell, fg);
        return;
    }
    let arms = ARMS[(cp - 0x2500) as usize];
    if arms != 0 {
        lines(image, arms, cell, fg, light);
        return;
    }
    match cp {
        // Dashes: (dash count, weight, horizontal).
        0x2504 => dashes(image, cell, fg, light, 3, LIGHT, true),
        0x2505 => dashes(image, cell, fg, light, 3, HEAVY, true),
        0x2506 => dashes(image, cell, fg, light, 3, LIGHT, false),
        0x2507 => dashes(image, cell, fg, light, 3, HEAVY, false),
        0x2508 => dashes(image, cell, fg, light, 4, LIGHT, true),
        0x2509 => dashes(image, cell, fg, light, 4, HEAVY, true),
        0x250A => dashes(image, cell, fg, light, 4, LIGHT, false),
        0x250B => dashes(image, cell, fg, light, 4, HEAVY, false),
        0x254C => dashes(image, cell, fg, light, 2, LIGHT, true),
        0x254D => dashes(image, cell, fg, light, 2, HEAVY, true),
        0x254E => dashes(image, cell, fg, light, 2, LIGHT, false),
        0x254F => dashes(image, cell, fg, light, 2, HEAVY, false),
        0x256D..=0x2570 => arc(image, cp, cell, fg, light),
        0x2571..=0x2573 => diagonal(image, cp, cell, fg, light),
        _ => {}
    }
}

/// Blend `color` over `[x0, x1) x [y0, y1)`, clipped to `cell` (a cell
/// narrower than a double line must not paint its neighbours) and the image.
#[allow(clippy::too_many_arguments)]
fn fill(
    image: &mut RgbaImage,
    cell: CellRect,
    x0: i32,
    x1: i32,
    y0: i32,
    y1: i32,
    color: Rgba<u8>,
) {
    let (w, h) = (image.width() as i32, image.height() as i32);
    for y in y0.max(cell.top).max(0)..y1.min(cell.bottom).min(h) {
        for x in x0.max(cell.x0).max(0)..x1.min(cell.x1).min(w) {
            image.get_pixel_mut(x as u32, y as u32).blend(&color);
        }
    }
}

fn thickness(weight: u8, light: i32) -> i32 {
    match weight {
        HEAVY => 2 * light,
        NONE => 0,
        _ => light,
    }
}

/// Straight lines and junctions: each axis (left/right arms, then up/down
/// arms) is drawn with the other axis's arms as its perpendicular.
fn lines(image: &mut RgbaImage, arms: u8, cell: CellRect, fg: Rgba<u8>, light: i32) {
    let [up, right, down, left] = [0, 2, 4, 6].map(|s| (arms >> s) & 3);
    let horizontal = |a0, a1, b0, b1, image: &mut RgbaImage| fill(image, cell, a0, a1, b0, b1, fg);
    let vertical = |a0, a1, b0, b1, image: &mut RgbaImage| fill(image, cell, b0, b1, a0, a1, fg);
    let (x, y) = ((cell.x0, cell.x1), (cell.top, cell.bottom));
    axis(image, &horizontal, x, y, [left, right], [up, down], light);
    axis(image, &vertical, y, x, [up, down], [left, right], light);
}

/// The arms `[neg, pos]` along one axis (`along` = `[a0, a1)`), with
/// `perp = [neg, pos]` the arms across it (`across` = `[b0, b1)`).
/// `fill(a0, a1, b0, b1)` paints a rectangle in axis coordinates.
fn axis(
    image: &mut RgbaImage,
    fill: &dyn Fn(i32, i32, i32, i32, &mut RgbaImage),
    (a0, a1): (i32, i32),
    (b0, b1): (i32, i32),
    [neg, pos]: [u8; 2],
    [pn, pp]: [u8; 2],
    l: i32,
) {
    let th = |w: u8| thickness(w, l);
    // Near edge of a stroke of thickness t centred along / across the cell.
    let along = |t: i32| a0 + (a1 - a0 - t) / 2;
    let across = |t: i32| b0 + (b1 - b0 - t) / 2;
    // A double perpendicular's two strokes start here (along this axis).
    let (pa, pb) = (along(l) - l, along(l) + l);
    let perp_t = th(pn).max(th(pp));
    for (weight, positive) in [(neg, false), (pos, true)] {
        if weight == NONE {
            continue;
        }
        let other = if positive { neg } else { pos };
        let strokes: Vec<(i32, i32, u8, u8)> = if weight == DOUBLE {
            // Two light strokes, on the negative and the positive side.
            vec![(across(l) - l, l, pn, pp), (across(l) + l, l, pp, pn)]
        } else {
            vec![(across(th(weight)), th(weight), NONE, NONE)]
        };
        for (b, t, same, opp) in strokes {
            // Where the stroke reaches the centre: (start for a positive arm,
            // end for a negative one).
            let (lo, hi) = if weight == DOUBLE {
                if same == DOUBLE {
                    (pb, pa + l) // inner corner: stop at the near stroke
                } else if same != NONE {
                    (along(th(same)), along(th(same)) + th(same))
                } else if other != NONE {
                    (along(l), along(l) + l) // runs on through the centre
                } else if opp == DOUBLE {
                    (pa, pb + l) // outer corner: reach the far stroke
                } else if opp != NONE {
                    (along(th(opp)), along(th(opp)) + th(opp))
                } else {
                    (along(l), along(l) + l)
                }
            } else if pn == DOUBLE || pp == DOUBLE {
                if pn == DOUBLE && pp == DOUBLE && other == NONE {
                    (pb, pa + l) // ends on a double line passing by (╤ ╥)
                } else {
                    // Crosses a double line (╪ ╫), or closes a corner/tee of
                    // one (╒ ╞): run through both of its strokes.
                    (pa, pb + l)
                }
            } else if perp_t > 0 {
                (along(perp_t), along(perp_t) + perp_t)
            } else {
                (along(t), along(t) + t)
            };
            if positive {
                fill(lo, a1, b, b + t, image);
            } else {
                fill(a0, hi, b, b + t, image);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn dashes(
    image: &mut RgbaImage,
    cell: CellRect,
    fg: Rgba<u8>,
    light: i32,
    count: i32,
    weight: u8,
    horizontal: bool,
) {
    let t = thickness(weight, light);
    let (a0, a1, b0, b1) = if horizontal {
        (cell.x0, cell.x1, cell.top, cell.bottom)
    } else {
        (cell.top, cell.bottom, cell.x0, cell.x1)
    };
    let b = b0 + (b1 - b0 - t) / 2;
    let len = a1 - a0;
    for i in 0..count {
        let (s, e) = (a0 + len * i / count, a0 + len * (i + 1) / count);
        let gap = ((e - s) / 3).max(1);
        let (s, e) = (s + gap / 2, e - (gap - gap / 2));
        if horizontal {
            fill(image, cell, s, e, b, b + t, fg);
        } else {
            fill(image, cell, b, b + t, s, e, fg);
        }
    }
}

/// How [`paint_path`] paints its path.
enum Ink {
    /// Stroked at this width, butt caps.
    Stroke(f32),
    Fill,
}

/// Stroke a path (cell-local pixel coordinates) antialiased, and blend it in.
fn stroke(
    image: &mut RgbaImage,
    cell: CellRect,
    fg: Rgba<u8>,
    width: f32,
    build: impl FnOnce(&mut PathBuilder),
) {
    paint_path(image, cell, fg, Ink::Stroke(width), build);
}

/// Paint a path (cell-local pixel coordinates) antialiased into a pixmap the
/// size of the cell, and blend that in.
fn paint_path(
    image: &mut RgbaImage,
    cell: CellRect,
    fg: Rgba<u8>,
    ink: Ink,
    build: impl FnOnce(&mut PathBuilder),
) {
    let (w, h) = (cell.x1 - cell.x0, cell.bottom - cell.top);
    let (Ok(pw), Ok(ph)) = (u32::try_from(w), u32::try_from(h)) else {
        return;
    };
    // A cell this big only comes from an absurd font size: skip the curve
    // rather than allocate a huge pixmap for it.
    if u64::from(pw) * u64::from(ph) > MAX_STROKE_PIXELS {
        return;
    }
    let Some(mut pixmap) = Pixmap::new(pw, ph) else {
        return;
    };
    let mut pb = PathBuilder::new();
    build(&mut pb);
    let Some(path) = pb.finish() else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color_rgba8(fg[0], fg[1], fg[2], fg[3]);
    match ink {
        Ink::Stroke(width) => {
            let stroke = Stroke {
                width,
                line_cap: LineCap::Butt,
                ..Stroke::default()
            };
            pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
        Ink::Fill => {
            pixmap.fill_path(
                &path,
                &paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }
    blend_pixmap(image, &pixmap, cell.x0, cell.top);
}

/// Blend a premultiplied pixmap onto `image` with its top-left at `(x0, y0)`.
pub fn blend_pixmap(image: &mut RgbaImage, pixmap: &Pixmap, x0: i32, y0: i32) {
    let (w, h) = (image.width() as i32, image.height() as i32);
    for (i, px) in pixmap.pixels().iter().enumerate() {
        if px.alpha() == 0 {
            continue;
        }
        let (x, y) = (
            x0 + (i as u32 % pixmap.width()) as i32,
            y0 + (i as u32 / pixmap.width()) as i32,
        );
        if (0..w).contains(&x) && (0..h).contains(&y) {
            let c = px.demultiply();
            let src = Rgba([c.red(), c.green(), c.blue(), c.alpha()]);
            image.get_pixel_mut(x as u32, y as u32).blend(&src);
        }
    }
}

/// ╭╮╯╰: a quarter circle joining the centres of two edges, with straight
/// runs to the edges, centred on the same pixel-snapped lines as ─ and │.
fn arc(image: &mut RgbaImage, cp: u32, cell: CellRect, fg: Rgba<u8>, light: i32) {
    let (w, h) = ((cell.x1 - cell.x0) as f32, (cell.bottom - cell.top) as f32);
    let l = light as f32;
    let cx = ((w as i32 - light) / 2) as f32 + l / 2.0;
    let cy = ((h as i32 - light) / 2) as f32 + l / 2.0;
    let r = cx.min(w - cx).min(cy).min(h - cy).max(1.0);
    // (vertical edge y, horizontal edge x, which way each runs).
    let (down, right) = match cp {
        0x256D => (true, true),   // ╭ down and right
        0x256E => (true, false),  // ╮ down and left
        0x256F => (false, false), // ╯ up and left
        _ => (false, true),       // ╰ up and right
    };
    let (ey, sy) = if down { (h, 1.0) } else { (0.0, -1.0) };
    let (ex, sx) = if right { (w, 1.0) } else { (0.0, -1.0) };
    stroke(image, cell, fg, l, |pb| {
        pb.move_to(cx, ey);
        pb.line_to(cx, cy + sy * r);
        // Quarter circle: cubic with the usual 0.5523 handle length.
        let k = 0.5523 * r;
        pb.cubic_to(
            cx,
            cy + sy * (r - k),
            cx + sx * (r - k),
            cy,
            cx + sx * r,
            cy,
        );
        pb.line_to(ex, cy);
    });
}

/// ╱╲╳: corner to corner, so diagonals join across cells.
fn diagonal(image: &mut RgbaImage, cp: u32, cell: CellRect, fg: Rgba<u8>, light: i32) {
    let (w, h) = ((cell.x1 - cell.x0) as f32, (cell.bottom - cell.top) as f32);
    stroke(image, cell, fg, light as f32, |pb| {
        if cp != 0x2572 {
            pb.move_to(w, 0.0); // ╱ upper right to lower left
            pb.line_to(0.0, h);
        }
        if cp != 0x2571 {
            pb.move_to(0.0, 0.0); // ╲ upper left to lower right
            pb.line_to(w, h);
        }
    });
}

/// Braille patterns: dots on an even 2x4 grid over the whole cell. Dot
/// column `c` is centred at (2c+1)/4 of the width and dot row `r` at
/// (2r+1)/8 of the height, so dots are spaced alike inside a cell and across
/// cell edges, and a graph of stacked cells has no stripes. Each dot is about
/// 60% of the dot pitch, snapped to whole pixels, so neighbours never merge
/// (at the default 14 px a cell is 6 px wide: 2 px dots, 1 px gaps). Small
/// dots are solid squares (crisp); from 4 px on, antialiased circles.
fn braille(image: &mut RgbaImage, cp: u32, cell: CellRect, fg: Rgba<u8>) {
    let bits = cp - 0x2800;
    if bits == 0 {
        return;
    }
    let (w, h) = ((cell.x1 - cell.x0) as f32, (cell.bottom - cell.top) as f32);
    let pitch = (w / 2.0).min(h / 4.0);
    // Always leave at least a pixel between neighbours (a 5 px cell has a
    // 2.5 px pitch: 2 px dots would touch across the cell edge).
    let size = ((pitch * 0.6).round() as i32)
        .min(pitch.floor() as i32 - 1)
        .max(1);
    // Top-left of each dot, cell-local, snapped to whole pixels.
    let dots = BRAILLE_DOTS
        .iter()
        .enumerate()
        .filter(|(bit, _)| bits & (1 << bit) != 0)
        .map(|(_, &(col, row))| {
            let cx = w * (2 * col + 1) as f32 / 4.0;
            let cy = h * (2 * row + 1) as f32 / 8.0;
            let half = size as f32 / 2.0;
            ((cx - half).round() as i32, (cy - half).round() as i32)
        });
    if size <= 3 {
        for (x, y) in dots {
            let (x, y) = (cell.x0 + x, cell.top + y);
            fill(image, cell, x, x + size, y, y + size, fg);
        }
        return;
    }
    let dots: Vec<(i32, i32)> = dots.collect();
    paint_path(image, cell, fg, Ink::Fill, |pb| {
        let r = size as f32 / 2.0;
        for (x, y) in dots {
            pb.push_circle(x as f32 + r, y as f32 + r, r);
        }
    });
}

/// Braille dot `n+1` (bit `n`): its (column, row) in the 2x4 grid. Dots 1-3
/// and 7 are the left column, dots 4-6 and 8 the right.
const BRAILLE_DOTS: [(u32, u32); 8] = [
    (0, 0),
    (0, 1),
    (0, 2),
    (1, 0),
    (1, 1),
    (1, 2),
    (0, 3),
    (1, 3),
];

/// Block elements, on the exact cell rectangle. ░▒▓ are 25/50/75% fills.
fn block(image: &mut RgbaImage, cp: u32, cell: CellRect, fg: Rgba<u8>) {
    let CellRect {
        x0,
        x1,
        top,
        bottom,
    } = cell;
    let (w, h) = (x1 - x0, bottom - top);
    let (xm, ym) = (x0 + w / 2, top + h / 2);
    let from_bottom = |eighths: i32| bottom - (h * eighths + 4) / 8;
    let from_left = |eighths: i32| x0 + (w * eighths + 4) / 8;
    let mut rect = |a: i32, b: i32, c: i32, d: i32| fill(image, cell, a, b, c, d, fg);
    match cp {
        0x2580 => rect(x0, x1, top, ym), // ▀
        0x2581..=0x2588 => rect(x0, x1, from_bottom(cp as i32 - 0x2580), bottom), // ▁..█
        0x2589..=0x258F => rect(x0, from_left(0x2590 - cp as i32), top, bottom), // ▉..▏
        0x2590 => rect(xm, x1, top, bottom), // ▐
        0x2591..=0x2593 => {
            // ░▒▓
            let alpha = [64u32, 128, 191][(cp - 0x2591) as usize];
            let shade = Rgba([fg[0], fg[1], fg[2], (fg[3] as u32 * alpha / 255) as u8]);
            fill(image, cell, x0, x1, top, bottom, shade);
        }
        0x2594 => rect(x0, x1, top, top + (h + 4) / 8), // ▔
        0x2595 => rect(x1 - (w + 4) / 8, x1, top, bottom), // ▕
        _ => {
            // Quadrants ▖▗▘▙▚▛▜▝▞▟: upper-left, upper-right, lower-left,
            // lower-right bits.
            let quads: u8 = match cp {
                0x2596 => 0b0100,
                0x2597 => 0b1000,
                0x2598 => 0b0001,
                0x2599 => 0b1101,
                0x259A => 0b1001,
                0x259B => 0b0111,
                0x259C => 0b1011,
                0x259D => 0b0010,
                0x259E => 0b0110,
                _ => 0b1110, // ▟
            };
            if quads & 1 != 0 {
                rect(x0, xm, top, ym);
            }
            if quads & 2 != 0 {
                rect(xm, x1, top, ym);
            }
            if quads & 4 != 0 {
                rect(x0, xm, ym, bottom);
            }
            if quads & 8 != 0 {
                rect(xm, x1, ym, bottom);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WHITE: Rgba<u8> = Rgba([255, 255, 255, 255]);

    fn canvas(w: u32, h: u32) -> RgbaImage {
        RgbaImage::from_pixel(w, h, Rgba([0, 0, 0, 255]))
    }

    #[test]
    fn arms_follow_the_unicode_names() {
        let arms = |c: char| ARMS[c as usize - 0x2500];
        let pack = |up: u8, right: u8, down: u8, left: u8| up | right << 2 | down << 4 | left << 6;
        assert_eq!(arms('─'), pack(0, LIGHT, 0, LIGHT));
        assert_eq!(arms('┃'), pack(HEAVY, 0, HEAVY, 0));
        assert_eq!(arms('┼'), pack(LIGHT, LIGHT, LIGHT, LIGHT));
        // BOX DRAWINGS DOWN LIGHT AND RIGHT HEAVY
        assert_eq!(arms('┍'), pack(0, HEAVY, LIGHT, 0));
        // BOX DRAWINGS RIGHT DOWN HEAVY AND LEFT UP LIGHT
        assert_eq!(arms('╆'), pack(LIGHT, HEAVY, HEAVY, LIGHT));
        assert_eq!(arms('╬'), pack(DOUBLE, DOUBLE, DOUBLE, DOUBLE));
        // BOX DRAWINGS DOWN SINGLE AND RIGHT DOUBLE
        assert_eq!(arms('╒'), pack(0, DOUBLE, LIGHT, 0));
        assert_eq!(arms('╼'), pack(0, HEAVY, 0, LIGHT));
        for c in ['┄', '╌', '╭', '╱'] {
            assert_eq!(arms(c), 0, "{c} is drawn separately");
        }
    }

    /// Draw `rows` of `cols` copies of `c` on a grid of fractional cells.
    fn grid(c: char, cols: i32, rows: i32, cw: f32, lh: f32) -> RgbaImage {
        let mut img = canvas(
            (cols as f32 * cw).ceil() as u32,
            (rows as f32 * lh).ceil() as u32,
        );
        for row in 0..rows {
            for col in 0..cols {
                let cell = CellRect {
                    x0: (col as f32 * cw).round() as i32,
                    x1: ((col + 1) as f32 * cw).round() as i32,
                    top: (row as f32 * lh).round() as i32,
                    bottom: ((row + 1) as f32 * lh).round() as i32,
                };
                draw(&mut img, c, cell, WHITE, 1);
            }
        }
        img
    }

    #[test]
    fn full_blocks_tile_without_seams() {
        // Fractional cells (font sizes 14, 15.5, 20, 23.3 in JetBrains Mono).
        for (cw, lh) in [(6.36, 16.8), (7.05, 18.6), (9.09, 24.0), (10.59, 27.96)] {
            let img = grid('█', 12, 3, cw, lh);
            let (w, h) = ((12.0 * cw).round() as u32, (3.0 * lh).round() as u32);
            for y in 0..h {
                for x in 0..w {
                    assert_eq!(
                        img.get_pixel(x, y),
                        &WHITE,
                        "seam at ({x},{y}), cell {cw}x{lh}"
                    );
                }
            }
        }
    }

    #[test]
    fn lines_join_across_cells() {
        let (cw, lh) = (9.09, 24.0);
        let img = grid('─', 12, 1, cw, lh);
        let y = (0..img.height())
            .find(|&y| img.get_pixel(0, y) == &WHITE)
            .unwrap();
        assert!((0..(12.0 * cw).round() as u32).all(|x| img.get_pixel(x, y) == &WHITE));
        let img = grid('│', 1, 5, cw, lh);
        let x = (0..img.width())
            .find(|&x| img.get_pixel(x, 0) == &WHITE)
            .unwrap();
        assert!((0..(5.0 * lh).round() as u32).all(|y| img.get_pixel(x, y) == &WHITE));
    }

    #[test]
    fn double_corner_is_closed_and_shades_are_partial() {
        // ╔: the outer strokes meet, the inner ones meet, nothing pokes past.
        let mut img = canvas(10, 24);
        let cell = CellRect {
            x0: 0,
            x1: 10,
            top: 0,
            bottom: 24,
        };
        draw(&mut img, '╔', cell, WHITE, 1);
        let lit = |x: u32, y: u32| img.get_pixel(x, y) == &WHITE;
        // Light 1px strokes: outer at along(1) - 1, inner at along(1) + 1.
        let (ox, ix) = ((10 - 1) / 2 - 1, (10 - 1) / 2 + 1);
        let (oy, iy) = ((24 - 1) / 2 - 1, (24 - 1) / 2 + 1);
        assert!(lit(ox as u32, oy as u32) && lit(ix as u32, iy as u32));
        assert!(!lit(ox as u32 - 1, oy as u32) && !lit(ox as u32, oy as u32 - 1));
        // ░ is a quarter of the foreground over black.
        let mut img = canvas(10, 24);
        draw(&mut img, '░', cell, WHITE, 1);
        let v = img.get_pixel(5, 12)[0];
        assert!((60..=68).contains(&v), "░ = {v}");
    }

    #[test]
    fn single_lines_cross_double_lines_without_a_gap() {
        // ╪ ╫: the single line runs straight through both strokes of the
        // double one (#34 review: it stopped at each stroke).
        let cell = CellRect {
            x0: 0,
            x1: 9,
            top: 0,
            bottom: 24,
        };
        let mut img = canvas(9, 24);
        draw(&mut img, '╪', cell, WHITE, 1);
        let x = (0..9).find(|&x| img.get_pixel(x, 0) == &WHITE).unwrap();
        assert!(
            (0..24).all(|y| img.get_pixel(x, y) == &WHITE),
            "╪ vertical broken"
        );
        let mut img = canvas(9, 24);
        draw(&mut img, '╫', cell, WHITE, 1);
        let y = (0..24).find(|&y| img.get_pixel(0, y) == &WHITE).unwrap();
        assert!(
            (0..9).all(|x| img.get_pixel(x, y) == &WHITE),
            "╫ horizontal broken"
        );
        // ╤ still stops at the double line it hangs from: the gap between
        // the two strokes stays dark on its vertical.
        let mut img = canvas(9, 24);
        draw(&mut img, '╤', cell, WHITE, 1);
        let x = (0..9).find(|&x| img.get_pixel(x, 23) == &WHITE).unwrap();
        assert_eq!(img.get_pixel(x, (24 - 1) / 2), &Rgba([0, 0, 0, 255]));
    }

    #[test]
    fn lines_stay_inside_tiny_cells() {
        // A double line wider than its cell is clipped to the cell.
        let mut img = canvas(6, 4);
        let cell = CellRect {
            x0: 2,
            x1: 4,
            top: 0,
            bottom: 4,
        };
        draw(&mut img, '║', cell, WHITE, 1);
        for y in 0..4 {
            for x in [0, 1, 4, 5] {
                assert_ne!(img.get_pixel(x, y), &WHITE, "spill at ({x},{y})");
            }
        }
    }

    /// Rows (y) of `img` with ink in column x, grouped into runs: the
    /// centre of each run.
    fn run_centres(img: &RgbaImage, x: u32) -> Vec<f32> {
        let mut out = Vec::new();
        let mut start = None;
        for y in 0..=img.height() {
            let lit = y < img.height() && img.get_pixel(x, y)[0] > 100;
            match (lit, start) {
                (true, None) => start = Some(y),
                (false, Some(s)) => {
                    out.push((s + y - 1) as f32 / 2.0);
                    start = None;
                }
                _ => {}
            }
        }
        out
    }

    #[test]
    fn braille_dots_are_evenly_spaced_across_stacked_cells() {
        // Two ⣿ cells stacked (a braille graph): the 8 dot rows are spaced
        // alike inside each cell and across the cell edge (#34 videos: a
        // font's braille left a wider gap every 4 dot rows: stripes).
        let (w, h) = (9, 24);
        let mut img = canvas(w as u32, 2 * h as u32);
        for row in 0..2 {
            let cell = CellRect {
                x0: 0,
                x1: w,
                top: row * h,
                bottom: (row + 1) * h,
            };
            draw(&mut img, '⣿', cell, WHITE, 1);
        }
        let centres = run_centres(&img, (w / 4) as u32);
        assert_eq!(centres.len(), 8, "{centres:?}");
        let gaps: Vec<f32> = centres.windows(2).map(|p| p[1] - p[0]).collect();
        let expected = h as f32 / 4.0;
        for g in &gaps {
            assert!((g - expected).abs() <= 1.0, "uneven dot rows {gaps:?}");
        }
    }

    #[test]
    fn braille_dots_map_to_their_positions() {
        // Each of the 8 dots alone: its ink is in its own (column, row) slot
        // of the 2x4 grid, nowhere else.
        let (w, h) = (10, 24);
        let cell = CellRect {
            x0: 0,
            x1: w,
            top: 0,
            bottom: h,
        };
        for (bit, &(col, row)) in BRAILLE_DOTS.iter().enumerate() {
            let c = char::from_u32(0x2800 + (1 << bit)).unwrap();
            let mut img = canvas(w as u32, h as u32);
            draw(&mut img, c, cell, WHITE, 1);
            let lit: Vec<(u32, u32)> = img
                .enumerate_pixels()
                .filter(|(_, _, p)| p[0] > 0)
                .map(|(x, y, _)| (x, y))
                .collect();
            assert!(!lit.is_empty(), "{c} draws nothing");
            for (x, y) in lit {
                let (slot_x, slot_y) = (x * 2 / w as u32, y * 4 / h as u32);
                assert_eq!((slot_x, slot_y), (col, row), "{c}: ink at ({x},{y})");
            }
        }
        // The blank pattern draws nothing.
        let mut img = canvas(w as u32, h as u32);
        draw(&mut img, '\u{2800}', cell, WHITE, 1);
        assert!(img.pixels().all(|p| p[0] == 0));
    }

    #[test]
    fn braille_dots_stay_apart_in_small_cells() {
        // At the default 14 px a cell is 6x17, at 10-12 px 5x13: dots in a
        // row must not merge into a bar (#35 review), within a cell or across
        // its edge. Two ⣿ side by side: along a dot row, a dark pixel
        // separates every pair of neighbouring dots.
        for (w, h) in [(6, 17), (5, 13), (9, 24)] {
            let mut img = canvas(2 * w as u32, h as u32);
            for k in 0..2 {
                let cell = CellRect {
                    x0: k * w,
                    x1: (k + 1) * w,
                    top: 0,
                    bottom: h,
                };
                draw(&mut img, '⣿', cell, WHITE, 1);
            }
            let y = (0..h as u32).find(|&y| img.get_pixel(1, y)[0] > 0).unwrap();
            let row: Vec<bool> = (0..2 * w as u32)
                .map(|x| img.get_pixel(x, y)[0] > 0)
                .collect();
            let runs = row.windows(2).filter(|p| !p[0] && p[1]).count() + usize::from(row[0]);
            assert_eq!(runs, 4, "{w}x{h}: dots merged along a row: {row:?}");
        }
    }
}

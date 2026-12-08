//! Color glyphs (COLRv1) for the PNG renderer: the embedded Noto Color Emoji
//! draws each emoji as a graph of paints (glyph outlines used as clips, solid
//! fills, linear and radial gradients, transforms, blended layers), which
//! ttf-parser walks and this module rasterizes with tiny-skia.

use tiny_skia::{
    BlendMode, Color, FillRule, GradientStop, LinearGradient, Mask, Paint as SkPaint, Path,
    PathBuilder, Pixmap, PixmapPaint, Point, RadialGradient, Rect, Shader, SpreadMode, Transform,
};
use ttf_parser::colr::{
    ClipBox, ColorStop, CompositeMode, GradientExtend, Paint, Painter, RadialGradient as Radial,
};
use ttf_parser::{GlyphId, RgbaColor};

/// Paint color glyph `id` of `face` into a new `width` x `height` pixmap
/// (premultiplied RGBA), mapping font units to pixels with `to_px`.
/// `foreground` is the color for paints that ask for the text color. `None`
/// when the glyph has no color paint or the pixmap would be empty.
pub fn paint_glyph(
    face: &ttf_parser::Face<'_>,
    id: GlyphId,
    to_px: Transform,
    width: u32,
    height: u32,
    foreground: RgbaColor,
) -> Option<Pixmap> {
    let mut painter = SkiaPainter {
        face,
        transforms: vec![to_px],
        outline: None,
        outline_unclipped: false,
        clips: vec![None],
        layers: vec![(Pixmap::new(width, height)?, BlendMode::SourceOver)],
    };
    face.paint_color_glyph(id, 0, foreground, &mut painter)?;
    // Unbalanced pushes would mean a malformed paint graph: keep the root.
    painter.layers.truncate(1);
    painter.layers.pop().map(|(pixmap, _)| pixmap)
}

struct SkiaPainter<'f> {
    face: &'f ttf_parser::Face<'f>,
    /// Font units to pixmap pixels, innermost transform last.
    transforms: Vec<Transform>,
    /// The last outlined glyph, in font units.
    outline: Option<Path>,
    /// Whether `outline` has not been pushed as a clip: COLRv0 layers are
    /// "outline, then paint" with no clip, and paint only that outline.
    outline_unclipped: bool,
    /// The clip in force, innermost last. Only the root entry is `None` (no
    /// clip); a pushed clip is always a mask, empty when nothing gets through.
    clips: Vec<Option<Mask>>,
    /// The layer being painted is the last; each is composited onto the one
    /// below it with its blend mode when popped.
    layers: Vec<(Pixmap, BlendMode)>,
}

impl SkiaPainter<'_> {
    fn transform(&self) -> Transform {
        *self.transforms.last().expect("root transform")
    }

    fn size(&self) -> (u32, u32) {
        let pixmap = &self.layers.last().expect("root layer").0;
        (pixmap.width(), pixmap.height())
    }

    /// Narrow the clip to `path` (font units) under the current transform.
    fn push_clip_path(&mut self, path: Option<&Path>) {
        let current = self.clips.last().cloned().flatten();
        let transform = self.transform();
        let (w, h) = self.size();
        let clip = match path {
            // Nothing to clip with: nothing gets through.
            None => Mask::new(w, h),
            Some(path) => match current {
                Some(mut mask) => {
                    mask.intersect_path(path, FillRule::Winding, true, transform);
                    Some(mask)
                }
                None => Mask::new(w, h).map(|mut mask| {
                    mask.fill_path(path, FillRule::Winding, true, transform);
                    mask
                }),
            },
        };
        self.clips.push(clip);
    }

    /// The shader for `paint`, in font units under the current transform.
    fn shader(&self, paint: &Paint<'_>) -> Option<Shader<'static>> {
        let transform = self.transform();
        match paint {
            Paint::Solid(color) => Some(Shader::SolidColor(color_of(*color))),
            Paint::LinearGradient(g) => {
                let (stops, lo, hi) = normalized_stops(g.stops(0, &[]))?;
                // COLRv1 gives p0, p1 and a rotation point p2: the gradient
                // runs from p0 to p1 projected onto the normal of p0->p2.
                let (p0, p1, p2) = ((g.x0, g.y0), (g.x1, g.y1), (g.x2, g.y2));
                let normal = (p2.1 - p0.1, p0.0 - p2.0);
                let len2 = normal.0 * normal.0 + normal.1 * normal.1;
                let end = if len2 > 0.0 {
                    let t = ((p1.0 - p0.0) * normal.0 + (p1.1 - p0.1) * normal.1) / len2;
                    (p0.0 + normal.0 * t, p0.1 + normal.1 * t)
                } else {
                    p1
                };
                let at =
                    |t: f32| Point::from_xy(p0.0 + (end.0 - p0.0) * t, p0.1 + (end.1 - p0.1) * t);
                LinearGradient::new(at(lo), at(hi), stops, spread(g.extend), transform)
            }
            Paint::RadialGradient(g) => radial(g, transform),
            // Unused by Noto Color Emoji, and tiny-skia has no sweep
            // gradient: approximate with its first color.
            Paint::SweepGradient(g) => g
                .stops(0, &[])
                .next()
                .map(|s| Shader::SolidColor(color_of(s.color))),
        }
    }
}

fn radial(g: &Radial<'_>, transform: Transform) -> Option<Shader<'static>> {
    let (stops, lo, hi) = normalized_stops(g.stops(0, &[]))?;
    let lerp = |a: f32, b: f32, t: f32| a + (b - a) * t;
    let circle = |t: f32| {
        (
            Point::from_xy(lerp(g.x0, g.x1, t), lerp(g.y0, g.y1, t)),
            lerp(g.r0, g.r1, t).max(0.0),
        )
    };
    let ((c0, r0), (c1, r1)) = (circle(lo), circle(hi));
    RadialGradient::new(c0, r0, c1, r1, stops, spread(g.extend), transform)
}

/// The color line's stops sorted, plus the offset range they span: tiny-skia
/// wants offsets in 0..=1, so stops outside it are rescaled and the gradient
/// geometry is stretched to match (`lo`/`hi` in the original's units).
fn normalized_stops(
    stops: impl Iterator<Item = ColorStop>,
) -> Option<(Vec<GradientStop>, f32, f32)> {
    let mut stops: Vec<ColorStop> = stops.collect();
    stops.sort_by(|a, b| a.stop_offset.total_cmp(&b.stop_offset));
    let (lo, hi) = (
        stops.first()?.stop_offset.min(0.0),
        stops.last()?.stop_offset.max(1.0),
    );
    let span = hi - lo;
    let out = stops
        .iter()
        .map(|s| GradientStop::new((s.stop_offset - lo) / span, color_of(s.color)))
        .collect();
    Some((out, lo, hi))
}

fn spread(extend: GradientExtend) -> SpreadMode {
    match extend {
        GradientExtend::Pad => SpreadMode::Pad,
        GradientExtend::Repeat => SpreadMode::Repeat,
        GradientExtend::Reflect => SpreadMode::Reflect,
    }
}

fn color_of(c: RgbaColor) -> Color {
    Color::from_rgba8(c.red, c.green, c.blue, c.alpha)
}

fn blend_mode(mode: CompositeMode) -> BlendMode {
    use CompositeMode as C;
    match mode {
        C::Clear => BlendMode::Clear,
        C::Source => BlendMode::Source,
        C::Destination => BlendMode::Destination,
        C::SourceOver => BlendMode::SourceOver,
        C::DestinationOver => BlendMode::DestinationOver,
        C::SourceIn => BlendMode::SourceIn,
        C::DestinationIn => BlendMode::DestinationIn,
        C::SourceOut => BlendMode::SourceOut,
        C::DestinationOut => BlendMode::DestinationOut,
        C::SourceAtop => BlendMode::SourceAtop,
        C::DestinationAtop => BlendMode::DestinationAtop,
        C::Xor => BlendMode::Xor,
        C::Plus => BlendMode::Plus,
        C::Screen => BlendMode::Screen,
        C::Overlay => BlendMode::Overlay,
        C::Darken => BlendMode::Darken,
        C::Lighten => BlendMode::Lighten,
        C::ColorDodge => BlendMode::ColorDodge,
        C::ColorBurn => BlendMode::ColorBurn,
        C::HardLight => BlendMode::HardLight,
        C::SoftLight => BlendMode::SoftLight,
        C::Difference => BlendMode::Difference,
        C::Exclusion => BlendMode::Exclusion,
        C::Multiply => BlendMode::Multiply,
        C::Hue => BlendMode::Hue,
        C::Saturation => BlendMode::Saturation,
        C::Color => BlendMode::Color,
        C::Luminosity => BlendMode::Luminosity,
    }
}

/// Glyph outlines as tiny-skia paths, in font units.
struct PathSink(PathBuilder);

impl ttf_parser::OutlineBuilder for PathSink {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0.move_to(x, y);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.0.line_to(x, y);
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.0.quad_to(x1, y1, x, y);
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.0.cubic_to(x1, y1, x2, y2, x, y);
    }
    fn close(&mut self) {
        self.0.close();
    }
}

impl<'a> Painter<'a> for SkiaPainter<'_> {
    fn outline_glyph(&mut self, glyph_id: GlyphId) {
        let mut sink = PathSink(PathBuilder::new());
        self.outline = self
            .face
            .outline_glyph(glyph_id, &mut sink)
            .and_then(|_| sink.0.finish());
        self.outline_unclipped = true;
    }

    fn paint(&mut self, paint: Paint<'a>) {
        let Some(shader) = self.shader(&paint) else {
            return;
        };
        let (w, h) = self.size();
        let Some(rect) = Rect::from_xywh(0.0, 0.0, w as f32, h as f32) else {
            return;
        };
        let transform = self.transform();
        let clip = self.clips.last().and_then(|c| c.as_ref());
        let target = &mut self.layers.last_mut().expect("root layer").0;
        if self.outline_unclipped {
            // COLRv0 layer: fill just the outline.
            if let Some(path) = &self.outline {
                let sk = SkPaint {
                    shader,
                    anti_alias: true,
                    ..SkPaint::default()
                };
                target.fill_path(path, &sk, FillRule::Winding, transform, clip);
            }
            return;
        }
        let sk = SkPaint {
            shader,
            anti_alias: false,
            ..SkPaint::default()
        };
        target.fill_rect(rect, &sk, Transform::identity(), clip);
    }

    fn push_clip(&mut self) {
        self.outline_unclipped = false;
        let outline = self.outline.clone();
        self.push_clip_path(outline.as_ref());
    }

    fn push_clip_box(&mut self, clipbox: ClipBox) {
        let rect = Rect::from_ltrb(clipbox.x_min, clipbox.y_min, clipbox.x_max, clipbox.y_max)
            .map(PathBuilder::from_rect);
        self.push_clip_path(rect.as_ref());
    }

    fn pop_clip(&mut self) {
        if self.clips.len() > 1 {
            self.clips.pop();
        }
    }

    fn push_layer(&mut self, mode: CompositeMode) {
        let (w, h) = self.size();
        if let Some(pixmap) = Pixmap::new(w, h) {
            self.layers.push((pixmap, blend_mode(mode)));
        }
    }

    fn pop_layer(&mut self) {
        if self.layers.len() < 2 {
            return;
        }
        let (layer, mode) = self.layers.pop().expect("checked");
        let paint = PixmapPaint {
            blend_mode: mode,
            ..PixmapPaint::default()
        };
        let target = &mut self.layers.last_mut().expect("root layer").0;
        target.draw_pixmap(0, 0, layer.as_ref(), &paint, Transform::identity(), None);
    }

    fn push_transform(&mut self, t: ttf_parser::Transform) {
        let current = self.transform();
        self.transforms
            .push(current.pre_concat(Transform::from_row(t.a, t.b, t.c, t.d, t.e, t.f)));
    }

    fn pop_transform(&mut self) {
        if self.transforms.len() > 1 {
            self.transforms.pop();
        }
    }
}

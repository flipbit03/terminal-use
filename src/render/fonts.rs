//! Font faces for the PNG renderer: the embedded JetBrains Mono set and the
//! resolution rules for user-supplied `--font*` overrides.
//!
//! A terminal cell is drawn with one of four faces, chosen by its bold/italic
//! attributes. [`FontSet::resolve`] produces all four, most specific source
//! first:
//!
//! 1. the explicit flag for that face (`--font-bold`, …);
//! 2. that style taken from the `--font` file itself, when the file *provides*
//!    it (a collection with a matching face, or a variable font whose axes can
//!    produce it); for BoldItalic also from the `--font-italic` / `--font-bold`
//!    files (a variable `Italic[wght]` file at weight 700), with or without
//!    `--font`;
//!    When the face `--font` supplies as Regular is itself italic (an
//!    `X-Italic[wght]` file), the set has an italic baseline and Bold is that
//!    file's bold italic;
//! 3. with no `--font`, the embedded JetBrains Mono face;
//! 4. otherwise a stand-in built from the closest resolved face: synthetic bold
//!    (glyph drawn twice, 1px apart) and upright "italic".
//!
//! Embedded JetBrains Mono faces never stand in for a user `--font`'s faces:
//! different advance widths and baselines would break the cell grid. (As a
//! fallback for characters the font lacks it is fitted to the cell, below.)
//!
//! Behind the four faces sits a fallback chain (#19) for characters the face
//! lacks, used with the embedded faces and with user `--font*` files alike:
//! DejaVu Sans Mono and DejaVu Sans subsets, then Noto Color Emoji (vector
//! color glyphs, painted by `render::color`); the three come from
//! `scripts/update-fallback-fonts.py`. Behind a user font file, embedded
//! JetBrains Mono Regular comes first (the subsets only hold what it lacks).
//! Each is [`Fitted`] to the regular face's cell, so fallback glyphs keep the
//! grid and share its baseline. [`FontSet::pick`] chooses, per cell, the font
//! its text is drawn with (emoji presentation first);
//! [`FontSet::shape_sequence`] combines emoji sequences spread over several
//! cells.

use std::borrow::Cow;
use std::path::Path;

use ab_glyph::{Font, FontArc, FontRef, VariableFont};
use anyhow::{anyhow, bail, Context, Result};

static EMBEDDED_REGULAR: &[u8] = include_bytes!("fonts/JetBrainsMono-Regular.ttf");
static EMBEDDED_BOLD: &[u8] = include_bytes!("fonts/JetBrainsMono-Bold.ttf");
static EMBEDDED_ITALIC: &[u8] = include_bytes!("fonts/JetBrainsMono-Italic.ttf");
static EMBEDDED_BOLD_ITALIC: &[u8] = include_bytes!("fonts/JetBrainsMono-BoldItalic.ttf");

/// The fallback chain, in order: DejaVu Sans Mono subset (geometric shapes,
/// arrows, dingbats, …) and DejaVu Sans subset (Braille, ⟳, …), each holding
/// only what the fonts before it lack (`scripts/update-fallback-fonts.py`),
/// then Noto Color Emoji (COLRv1 vector color glyphs), embedded unmodified.
static FALLBACKS: [&[u8]; 3] = [
    include_bytes!("fonts/DejaVuSansMono-Fallback.ttf"),
    include_bytes!("fonts/DejaVuSans-Fallback.ttf"),
    EMOJI,
];

/// Noto Color Emoji, COLRv1 (`2D/fonts/Noto-COLRv1.ttf` of googlefonts/noto-emoji
/// release `v2026-09-24-unicode18_0`).
static EMOJI: &[u8] = include_bytes!("fonts/NotoColorEmoji-COLRv1.ttf");

/// U+FE0E / U+FE0F: request text / emoji presentation of the character before.
const TEXT_STYLE: char = '\u{FE0E}';
const EMOJI_STYLE: char = '\u{FE0F}';

/// The embedded Regular face, for other modules' tests.
#[cfg(test)]
pub(crate) static EMBEDDED_FOR_TESTS: &[u8] = EMBEDDED_REGULAR;

/// Bounds on a face's rendered `M` advance per px of font size (see the
/// usability check in [`FontSet::resolve`]).
const MIN_M_ADVANCE: f32 = 0.05;
const MAX_M_ADVANCE: f32 = 5.0;
/// Bounds on a face's line height (ascent - descent) in ems.
const MIN_HEIGHT_EM: f32 = 0.2;
const MAX_HEIGHT_EM: f32 = 5.0;

/// Relative difference in `M` advance beyond which an override face gets a
/// stderr warning (it will overflow or underfill the cell grid).
const ADVANCE_WARN_RATIO: f32 = 0.05;

/// A font with kerning disabled. A terminal cell never kerns: its contents
/// are one base character plus combining marks, each placed by advance. It
/// also keeps imageproc 0.27 from panicking (`assert!(w >= 0.0)`) when a
/// font's kern table has a large negative value between a base and a mark.
#[derive(Clone)]
pub struct NoKern<F>(pub F);

impl<F: Font> Font for NoKern<F> {
    fn units_per_em(&self) -> Option<f32> {
        self.0.units_per_em()
    }
    fn ascent_unscaled(&self) -> f32 {
        self.0.ascent_unscaled()
    }
    fn descent_unscaled(&self) -> f32 {
        self.0.descent_unscaled()
    }
    fn line_gap_unscaled(&self) -> f32 {
        self.0.line_gap_unscaled()
    }
    fn italic_angle(&self) -> f32 {
        self.0.italic_angle()
    }
    fn glyph_id(&self, c: char) -> ab_glyph::GlyphId {
        self.0.glyph_id(c)
    }
    fn h_advance_unscaled(&self, id: ab_glyph::GlyphId) -> f32 {
        self.0.h_advance_unscaled(id)
    }
    fn h_side_bearing_unscaled(&self, id: ab_glyph::GlyphId) -> f32 {
        self.0.h_side_bearing_unscaled(id)
    }
    fn v_advance_unscaled(&self, id: ab_glyph::GlyphId) -> f32 {
        self.0.v_advance_unscaled(id)
    }
    fn v_side_bearing_unscaled(&self, id: ab_glyph::GlyphId) -> f32 {
        self.0.v_side_bearing_unscaled(id)
    }
    fn kern_unscaled(&self, _first: ab_glyph::GlyphId, _second: ab_glyph::GlyphId) -> f32 {
        0.0
    }
    fn outline(&self, id: ab_glyph::GlyphId) -> Option<ab_glyph::Outline> {
        self.0.outline(id)
    }
    fn glyph_count(&self) -> usize {
        self.0.glyph_count()
    }
    fn codepoint_ids(&self) -> ab_glyph::CodepointIdIter<'_> {
        self.0.codepoint_ids()
    }
    fn glyph_raster_image2(
        &self,
        id: ab_glyph::GlyphId,
        pixel_size: u16,
    ) -> Option<ab_glyph::v2::GlyphImage<'_>> {
        self.0.glyph_raster_image2(id, pixel_size)
    }
    fn glyph_svg_image(&self, id: ab_glyph::GlyphId) -> Option<ab_glyph::GlyphSvg<'_>> {
        self.0.glyph_svg_image(id)
    }
    fn font_data(&self) -> &[u8] {
        self.0.font_data()
    }
}

/// A fallback font fitted to the regular face's cell.
///
/// ab_glyph sizes a font by `px / (ascent - descent)` and imageproc puts the
/// baseline at `ascent`, so reporting the regular face's vertical metrics
/// (converted to this font's units) gives fallback glyphs the same em size and
/// baseline as the face they stand in for. Horizontally, every glyph with an
/// advance is centred in the cell, and one wider than the cell is shrunk
/// (both axes, about the line's centre) to fit. Kerning is off, as in
/// [`NoKern`].
#[derive(Clone)]
struct Fitted {
    inner: FontRef<'static>,
    /// The regular face's vertical metrics, in this font's units.
    ascent: f32,
    descent: f32,
    line_gap: f32,
    /// The advance every glyph is fitted to (one or two cells), in this
    /// font's units.
    advance: f32,
}

impl Fitted {
    /// `(scale, dx)` for glyph `id`: points map to `x * scale + dx` and
    /// `cy + (y - cy) * scale`. Zero-advance glyphs (combining marks) are
    /// left alone, since they are placed relative to the preceding glyph.
    fn fit(&self, id: ab_glyph::GlyphId) -> (f32, f32) {
        let adv = self.inner.h_advance_unscaled(id);
        if adv <= 0.0 {
            (1.0, 0.0)
        } else if adv > self.advance {
            (self.advance / adv, 0.0)
        } else {
            (1.0, (self.advance - adv) / 2.0)
        }
    }

    fn center_y(&self) -> f32 {
        (self.ascent + self.descent) / 2.0
    }
}

impl Font for Fitted {
    fn units_per_em(&self) -> Option<f32> {
        self.inner.units_per_em()
    }
    fn ascent_unscaled(&self) -> f32 {
        self.ascent
    }
    fn descent_unscaled(&self) -> f32 {
        self.descent
    }
    fn line_gap_unscaled(&self) -> f32 {
        self.line_gap
    }
    fn italic_angle(&self) -> f32 {
        self.inner.italic_angle()
    }
    fn glyph_id(&self, c: char) -> ab_glyph::GlyphId {
        self.inner.glyph_id(c)
    }
    fn h_advance_unscaled(&self, id: ab_glyph::GlyphId) -> f32 {
        match self.inner.h_advance_unscaled(id) {
            adv if adv <= 0.0 => adv,
            _ => self.advance,
        }
    }
    fn h_side_bearing_unscaled(&self, id: ab_glyph::GlyphId) -> f32 {
        let (scale, dx) = self.fit(id);
        self.inner.h_side_bearing_unscaled(id) * scale + dx
    }
    fn v_advance_unscaled(&self, id: ab_glyph::GlyphId) -> f32 {
        self.inner.v_advance_unscaled(id)
    }
    fn v_side_bearing_unscaled(&self, id: ab_glyph::GlyphId) -> f32 {
        self.inner.v_side_bearing_unscaled(id)
    }
    fn kern_unscaled(&self, _first: ab_glyph::GlyphId, _second: ab_glyph::GlyphId) -> f32 {
        0.0
    }
    fn outline(&self, id: ab_glyph::GlyphId) -> Option<ab_glyph::Outline> {
        use ab_glyph::OutlineCurve::{Cubic, Line, Quad};
        let mut outline = self.inner.outline(id)?;
        let (scale, dx) = self.fit(id);
        if scale == 1.0 && dx == 0.0 {
            return Some(outline);
        }
        let cy = self.center_y();
        let map = |p: ab_glyph::Point| ab_glyph::point(p.x * scale + dx, cy + (p.y - cy) * scale);
        outline.bounds.min = map(outline.bounds.min);
        outline.bounds.max = map(outline.bounds.max);
        for curve in &mut outline.curves {
            *curve = match *curve {
                Line(a, b) => Line(map(a), map(b)),
                Quad(a, b, c) => Quad(map(a), map(b), map(c)),
                Cubic(a, b, c, d) => Cubic(map(a), map(b), map(c), map(d)),
            };
        }
        Some(outline)
    }
    fn glyph_count(&self) -> usize {
        self.inner.glyph_count()
    }
    fn codepoint_ids(&self) -> ab_glyph::CodepointIdIter<'_> {
        self.inner.codepoint_ids()
    }
    fn glyph_raster_image2(
        &self,
        _id: ab_glyph::GlyphId,
        _pixel_size: u16,
    ) -> Option<ab_glyph::v2::GlyphImage<'_>> {
        // Bitmaps can't be fitted; the embedded fallbacks have none anyway.
        None
    }
    fn glyph_svg_image(&self, _id: ab_glyph::GlyphId) -> Option<ab_glyph::GlyphSvg<'_>> {
        None
    }
    fn font_data(&self) -> &[u8] {
        self.inner.font_data()
    }
}

/// One fallback font fitted to the regular face's cell.
#[derive(Clone)]
pub struct Tier {
    /// Fitted to one cell and to two (wide characters).
    pub fonts: [FontArc; 2],
    fitted: [Fitted; 2],
    /// Fonts with a GSUB table shape emoji sequences ([`FontSet::shape_sequence`]).
    shaper: Option<rustybuzz::Face<'static>>,
    /// Color (COLR) fonts paint color glyphs (`render::color`).
    color: Option<ttf_parser::Face<'static>>,
}

impl Tier {
    /// The color face, when glyph `id` is a color glyph of this font.
    pub fn color_face(&self, id: ab_glyph::GlyphId) -> Option<&ttf_parser::Face<'static>> {
        self.color
            .as_ref()
            .filter(|f| f.is_color_glyph(ttf_parser::GlyphId(id.0)))
    }

    /// Font units of glyph `id` to pixels relative to the glyph origin (the
    /// baseline at x = 0), fitted to `cells` (1 or 2) cells at `scale`, as
    /// [`Fitted`] fits outlines.
    pub fn glyph_transform(
        &self,
        id: ab_glyph::GlyphId,
        cells: usize,
        scale: ab_glyph::PxScale,
    ) -> tiny_skia::Transform {
        let fitted = &self.fitted[usize::from(cells >= 2)];
        let px = scale.y / fitted.height_unscaled();
        let (k, dx) = fitted.fit(id);
        let cy = fitted.center_y();
        tiny_skia::Transform::from_row(px * k, 0.0, 0.0, -px * k, dx * px, -px * cy * (1.0 - k))
    }
}

/// The fallback chain fitted to a regular face.
#[derive(Clone)]
struct Fallbacks {
    tiers: Vec<Tier>,
}

impl std::fmt::Debug for Fallbacks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Fallbacks({})", self.tiers.len())
    }
}

impl Fallbacks {
    /// [`FALLBACKS`] fitted to `regular`'s cell. Behind any user font file
    /// (`user_font`), embedded JetBrains Mono Regular comes first: the DejaVu
    /// subsets only hold what JetBrains Mono lacks, so without it Cyrillic,
    /// Greek, `✓` and the like would be missing whenever the user's font
    /// lacks them. Empty when `regular` reports no units-per-em to convert
    /// its metrics with.
    fn fitted_to(regular: &FontArc, user_font: bool) -> Result<Self> {
        let Some(upem) = regular.units_per_em().filter(|u| *u > 0.0) else {
            return Ok(Self { tiers: Vec::new() });
        };
        let cell = regular.h_advance_unscaled(regular.glyph_id('M'));
        let mut tiers = Vec::with_capacity(FALLBACKS.len() + 1);
        let primary = user_font.then_some(EMBEDDED_REGULAR);
        for bytes in primary.into_iter().chain(FALLBACKS) {
            let inner = FontRef::try_from_slice(bytes)
                .map_err(|e| anyhow!("parse embedded fallback font: {e}"))?;
            let to_fb = inner.units_per_em().unwrap_or(upem) / upem;
            let fitted = |cells: f32| Fitted {
                inner: inner.clone(),
                ascent: regular.ascent_unscaled() * to_fb,
                descent: regular.descent_unscaled() * to_fb,
                line_gap: regular.line_gap_unscaled() * to_fb,
                advance: cell * cells * to_fb,
            };
            let fitted = [fitted(1.0), fitted(2.0)];
            let color = ttf_parser::Face::parse(bytes, 0)
                .ok()
                .filter(|f| f.tables().colr.is_some());
            tiers.push(Tier {
                fonts: fitted.clone().map(FontArc::new),
                fitted,
                // Only the emoji font shapes (sequences), never JetBrains
                // Mono's code ligatures.
                shaper: color
                    .as_ref()
                    .and_then(|_| rustybuzz::Face::from_slice(bytes, 0))
                    .filter(|f| f.tables().gsub.is_some()),
                color,
            });
        }
        Ok(Self { tiers })
    }
}

/// An emoji sequence shaped into one glyph (see [`FontSet::shape_sequence`]).
pub struct Shaped<'a> {
    pub tier: &'a Tier,
    pub glyph: ab_glyph::GlyphId,
}

/// What a cell's text is drawn with (see [`FontSet::pick`]).
pub struct Pick<'a> {
    pub font: &'a FontArc,
    /// The fallback tier `font` belongs to (`None`: the cell's own face).
    pub tier: Option<&'a Tier>,
    /// Draw every glyph a second time, offset +1px on x.
    pub synthetic_bold: bool,
    /// The cell's text, less any character `font` has no glyph for (so a
    /// missing variation selector or combining mark is skipped instead of
    /// drawn as a box) — unless that would leave nothing. A mark the face
    /// lacks on a base it has is dropped, not taken from a fallback: the
    /// subsets never hold the base, so no fallback can draw the pair.
    pub text: Cow<'a, str>,
}

fn has_glyph(font: &FontArc, c: char) -> bool {
    font.glyph_id(c).0 != 0
}

/// One of the four faces a cell can be drawn with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaceKind {
    Regular,
    Bold,
    Italic,
    BoldItalic,
}

impl FaceKind {
    pub const ALL: [FaceKind; 4] = [
        FaceKind::Regular,
        FaceKind::Bold,
        FaceKind::Italic,
        FaceKind::BoldItalic,
    ];

    /// The face a cell with these attributes is drawn with.
    pub fn for_attrs(bold: bool, italic: bool) -> Self {
        match (bold, italic) {
            (false, false) => FaceKind::Regular,
            (true, false) => FaceKind::Bold,
            (false, true) => FaceKind::Italic,
            (true, true) => FaceKind::BoldItalic,
        }
    }

    pub fn is_bold(self) -> bool {
        matches!(self, FaceKind::Bold | FaceKind::BoldItalic)
    }

    pub fn is_italic(self) -> bool {
        matches!(self, FaceKind::Italic | FaceKind::BoldItalic)
    }

    /// The same weight, italic.
    pub fn with_italic(self) -> Self {
        FaceKind::for_attrs(self.is_bold(), true)
    }

    /// The CLI flag that overrides this face.
    pub fn flag(self) -> &'static str {
        match self {
            FaceKind::Regular => "--font",
            FaceKind::Bold => "--font-bold",
            FaceKind::Italic => "--font-italic",
            FaceKind::BoldItalic => "--font-bold-italic",
        }
    }

    fn index(self) -> usize {
        self as usize
    }

    fn embedded_bytes(self) -> &'static [u8] {
        match self {
            FaceKind::Regular => EMBEDDED_REGULAR,
            FaceKind::Bold => EMBEDDED_BOLD,
            FaceKind::Italic => EMBEDDED_ITALIC,
            FaceKind::BoldItalic => EMBEDDED_BOLD_ITALIC,
        }
    }
}

/// User-supplied font paths, one optional path per face (`--font*` flags).
#[derive(Debug, Clone, Default)]
pub struct FontPaths {
    pub regular: Option<String>,
    pub bold: Option<String>,
    pub italic: Option<String>,
    pub bold_italic: Option<String>,
}

impl FontPaths {
    fn get(&self, kind: FaceKind) -> Option<&str> {
        match kind {
            FaceKind::Regular => self.regular.as_deref(),
            FaceKind::Bold => self.bold.as_deref(),
            FaceKind::Italic => self.italic.as_deref(),
            FaceKind::BoldItalic => self.bold_italic.as_deref(),
        }
    }
}

/// Where a resolved face came from (resolution steps 1–4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaceSource {
    /// Step 1: the face's own flag.
    Flag,
    /// Step 2: derived from the `--font` file (collection face / variable axes).
    FromRegularFile,
    /// Step 2, BoldItalic only: derived from another face's file (e.g. the
    /// `--font-italic` variable file at weight 700).
    FromOtherFlag(FaceKind),
    /// Step 3: the embedded JetBrains Mono face.
    Embedded,
    /// Step 4: a stand-in built from another resolved face.
    StandIn(FaceKind),
}

/// A resolved face, ready to draw with.
#[derive(Clone)]
pub struct Face {
    pub font: FontArc,
    /// Draw every glyph a second time, offset +1px on x.
    pub synthetic_bold: bool,
    pub source: FaceSource,
    /// Variation coordinates applied when loading (variable fonts only).
    pub variation: Vec<([u8; 4], f32)>,
    /// Index of the face used within a font collection (0 for plain files).
    pub collection_index: u32,
}

impl std::fmt::Debug for Face {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Face")
            .field("synthetic_bold", &self.synthetic_bold)
            .field("source", &self.source)
            .field("variation", &self.variation)
            .field("collection_index", &self.collection_index)
            .finish_non_exhaustive()
    }
}

/// The four faces a screen is rendered with, plus the fallback chain behind
/// them.
#[derive(Debug, Clone)]
pub struct FontSet {
    faces: [Face; 4],
    fallbacks: Fallbacks,
}

impl FontSet {
    /// All four embedded JetBrains Mono faces.
    pub fn embedded() -> Self {
        Self::resolve(&FontPaths::default())
            .expect("embedded fonts parse")
            .0
    }

    pub fn face(&self, kind: FaceKind) -> &Face {
        &self.faces[kind.index()]
    }

    pub fn regular(&self) -> &Face {
        self.face(FaceKind::Regular)
    }

    /// `text`, an emoji sequence of several characters (a ZWJ family 👨‍👩‍👧, a
    /// flag's two regional indicators 🇧🇷, an emoji and its skin tone 👍🏽, a
    /// keycap 1️⃣, a tag flag), as the one glyph a fallback font's GSUB makes
    /// of it. `None` when no fallback combines all of it into a single glyph:
    /// the result may hold invisible leftovers (a variation selector) but no
    /// `.notdef` and only one glyph with ink.
    pub fn shape_sequence(&self, text: &str) -> Option<Shaped<'_>> {
        // Variation selectors only pick a presentation; emoji fonts build
        // their sequences without them (Noto Color Emoji has no glyph for
        // U+FE0F, so it would come out as .notdef).
        let text: String = text.chars().filter(|&c| c != EMOJI_STYLE).collect();
        // Two characters at least.
        text.chars().nth(1)?;
        for tier in &self.fallbacks.tiers {
            let Some(shaper) = &tier.shaper else {
                continue;
            };
            let mut buffer = rustybuzz::UnicodeBuffer::new();
            buffer.push_str(&text);
            buffer.guess_segment_properties();
            let shaped = rustybuzz::shape(shaper, &[], buffer);
            let ids: Vec<u16> = shaped
                .glyph_infos()
                .iter()
                .filter_map(|g| u16::try_from(g.glyph_id).ok())
                .collect();
            if ids.len() != shaped.len() || ids.contains(&0) {
                continue;
            }
            let mut inked = ids
                .iter()
                .map(|&id| ab_glyph::GlyphId(id))
                .filter(|&id| tier.color_face(id).is_some() || tier.fonts[0].outline(id).is_some());
            if let (Some(glyph), None) = (inked.next(), inked.next()) {
                return Some(Shaped { tier, glyph });
            }
        }
        None
    }

    /// The font `text` (one cell's contents) is drawn with in a `kind` cell:
    /// the `kind` face when it has every character; else the first fallback
    /// that has every character, or failing that the first one that has the
    /// base (first) character if the face lacks it; else the face, whose
    /// `.notdef` box marks the gap. `wide` fits fallback glyphs to two cells.
    /// Fallbacks have no bold or italic: bold cells get synthetic bold (not
    /// color glyphs).
    ///
    /// Emoji presentation comes first, as in terminals with color emoji: a
    /// wide character (emoji such as ⚡ ✅ 😀 are wide; CJK falls through, no
    /// emoji font has it) or one followed by U+FE0F (❤️) is drawn from the
    /// color emoji font when it has it, unless U+FE0E asks for text style.
    pub fn pick<'a>(&'a self, kind: FaceKind, text: &'a str, wide: bool) -> Pick<'a> {
        let face = self.face(kind);
        let w = usize::from(wide);
        let emoji_style = (wide || text.contains(EMOJI_STYLE)) && !text.contains(TEXT_STYLE);
        if emoji_style {
            let emoji = self.fallbacks.tiers.iter().find(|t| {
                t.color.is_some()
                    && text
                        .chars()
                        .filter(|&c| c != EMOJI_STYLE)
                        .all(|c| has_glyph(&t.fonts[w], c))
            });
            if let Some(tier) = emoji {
                let kept: String = text.chars().filter(|&c| c != EMOJI_STYLE).collect();
                return Pick {
                    font: &tier.fonts[w],
                    tier: Some(tier),
                    synthetic_bold: false,
                    text: Cow::Owned(kept),
                };
            }
        }
        let covers = |font: &FontArc| text.chars().all(|c| has_glyph(font, c));
        let chain = || self.fallbacks.tiers.iter().map(|t| (&t.fonts[w], t));
        let fallback = if covers(&face.font) {
            None
        } else {
            chain().find(|(f, _)| covers(f)).or_else(|| {
                let base = text.chars().next()?;
                if has_glyph(&face.font, base) {
                    return None;
                }
                chain().find(|(f, _)| has_glyph(f, base))
            })
        };
        let (font, tier, synthetic_bold) = match fallback {
            Some((f, t)) => (
                f,
                Some(t),
                (face.synthetic_bold || kind.is_bold()) && t.color.is_none(),
            ),
            None => (&face.font, None, face.synthetic_bold),
        };
        let text = if text.chars().all(|c| has_glyph(font, c)) {
            Cow::Borrowed(text)
        } else {
            let kept: String = text.chars().filter(|&c| has_glyph(font, c)).collect();
            if kept.is_empty() {
                Cow::Borrowed(text)
            } else {
                Cow::Owned(kept)
            }
        };
        Pick {
            font,
            tier,
            synthetic_bold,
            text,
        }
    }

    /// Resolve all four faces from the user's `--font*` paths. Returns the set
    /// plus any warnings (one line per face whose `M` advance differs from the
    /// regular face's by more than 5%), for the caller to print to stderr.
    ///
    /// The font files are leaked (kept for the life of the process) so every
    /// face can borrow them: call this once per process (as `tu screenshot`
    /// does), never per request in a long-lived process like the daemon.
    pub fn resolve(paths: &FontPaths) -> Result<(Self, Vec<String>)> {
        // Each distinct path is read once and kept for the life of the
        // process; every face from it borrows those bytes (`tu screenshot`
        // resolves fonts once, then exits). The same path under several flags
        // shares one buffer.
        let mut read: Vec<(std::path::PathBuf, &'static [u8])> = Vec::new();
        let mut files: [Option<&'static [u8]>; 4] = Default::default();
        for kind in FaceKind::ALL {
            if let Some(path) = paths.get(kind) {
                // Compare canonical paths, so `./a.ttf` and `a.ttf` share too.
                let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.into());
                let bytes = match read.iter().find(|(p, _)| *p == key) {
                    Some((_, b)) => *b,
                    None => {
                        let b: &'static [u8] =
                            Box::leak(read_font_file(kind.flag(), path)?.into_boxed_slice());
                        read.push((key, b));
                        b
                    }
                };
                files[kind.index()] = Some(bytes);
            }
        }
        Self::resolve_static(files)
    }

    /// [`FontSet::resolve`] over in-memory font files (indexed like
    /// [`FaceKind::ALL`]), for tests. Errors name the flag whose file failed
    /// to parse. The bytes are leaked, like [`FontSet::resolve`]'s.
    #[cfg(test)]
    pub fn resolve_bytes(files: [Option<Vec<u8>>; 4]) -> Result<(Self, Vec<String>)> {
        Self::resolve_static(files.map(|f| f.map(|v| &*Box::leak(v.into_boxed_slice()))))
    }

    fn resolve_static(files: [Option<&'static [u8]>; 4]) -> Result<(Self, Vec<String>)> {
        let regular_file = files[FaceKind::Regular.index()];
        let mut slots: [Option<Face>; 4] = Default::default();

        for kind in FaceKind::ALL {
            let face = if let Some(bytes) = files[kind.index()] {
                // Step 1: explicit flag (for Regular: `--font` itself).
                let flag = kind.flag();
                let plan = plan_for_style(bytes, kind).map_err(|e| anyhow!("{flag}: {e}"))?;
                Some(
                    plan.build(bytes, FaceSource::Flag)
                        .map_err(|e| anyhow!("{flag}: {e}"))?,
                )
            } else if let Some(face) = Self::from_other_file(&files, kind)? {
                // Step 2: the style from another given file that provides it.
                Some(face)
            } else if regular_file.is_some() {
                // --font is set but nothing provides this style: step 4.
                None
            } else {
                // Step 3: no --font at all → embedded JetBrains Mono.
                Some(Face {
                    font: FontArc::new(NoKern(
                        FontRef::try_from_slice(kind.embedded_bytes())
                            .map_err(|e| anyhow!("parse embedded font: {e}"))?,
                    )),
                    synthetic_bold: false,
                    source: FaceSource::Embedded,
                    variation: Vec::new(),
                    collection_index: 0,
                })
            };
            slots[kind.index()] = face;
        }

        // Step 4: stand-ins (only reachable when --font is set).
        let regular = slots[FaceKind::Regular.index()]
            .clone()
            .expect("regular face always resolves");
        if slots[FaceKind::Bold.index()].is_none() {
            slots[FaceKind::Bold.index()] = Some(stand_in(&regular, FaceKind::Regular, true));
        }
        if slots[FaceKind::Italic.index()].is_none() {
            slots[FaceKind::Italic.index()] = Some(stand_in(&regular, FaceKind::Regular, false));
        }
        if slots[FaceKind::BoldItalic.index()].is_none() {
            let italic = slots[FaceKind::Italic.index()].as_ref().unwrap();
            let bold = slots[FaceKind::Bold.index()].as_ref().unwrap();
            let face = if matches!(
                italic.source,
                FaceSource::Flag | FaceSource::FromRegularFile | FaceSource::FromOtherFlag(_)
            ) {
                stand_in(italic, FaceKind::Italic, true)
            } else {
                // The resolved Bold face (itself possibly a synthetic stand-in).
                stand_in(bold, FaceKind::Bold, bold.synthetic_bold)
            };
            slots[FaceKind::BoldItalic.index()] = Some(face);
        }

        let faces = slots.map(|f| f.expect("every face resolved"));
        // Any face from a user file (`--font-bold` alone too) may lack what
        // JetBrains Mono has, so it then leads the fallback chain.
        let user_font = files.iter().any(Option::is_some);
        let fallbacks = Fallbacks::fitted_to(&faces[FaceKind::Regular.index()].font, user_font)?;
        let set = FontSet { faces, fallbacks };
        // Every real face must have a usable `M` advance and line height:
        // the regular face sizes the cell grid (0/NaN would make every cell
        // 0 px wide), and any face with zero vertical metrics scales glyphs
        // to infinity (blank cells, or a panic in imageproc).
        for kind in FaceKind::ALL {
            let face = set.face(kind);
            if matches!(face.source, FaceSource::StandIn(_)) {
                continue;
            }
            // `adv` is the rendered `M` width per px of font size: ~0.5-0.6 for
            // real monospace fonts. Outside [0.05, 5] the vertical metrics are
            // degenerate (e.g. a 1-unit line height scales glyphs ~1000x:
            // minutes of rasterizing and hundreds of MB for one screenshot).
            // And the line height must be a sane fraction of the em (real
            // fonts: ~1.0-1.5): glyph outlines are drawn in em units, so
            // shrinking the line height *and* every advance together passes
            // the advance check yet still scales glyphs ~100x.
            let adv = m_advance_em(&face.font);
            let height = face.font.height_unscaled();
            let height_em = height / face.font.units_per_em().unwrap_or(f32::NAN);
            let sane = (MIN_M_ADVANCE..=MAX_M_ADVANCE).contains(&adv)
                && (MIN_HEIGHT_EM..=MAX_HEIGHT_EM).contains(&height_em);
            if !(sane && height.is_finite() && height > 0.0) {
                let label = match face.source {
                    FaceSource::Embedded => "embedded font".to_string(),
                    FaceSource::FromRegularFile => format!("--font ({kind:?} style)"),
                    FaceSource::FromOtherFlag(from) => format!("{} ({kind:?} style)", from.flag()),
                    _ => kind.flag().to_string(),
                };
                bail!(
                    "{label}: font has no usable advance width or line height to size cells with"
                );
            }
        }
        let warnings = set.advance_warnings(regular_file.is_some());
        Ok((set, warnings))
    }

    /// Step 2: `kind` taken from another given file that *provides* it: the
    /// `--font` file, and for BoldItalic also the `--font-italic` and
    /// `--font-bold` files (variable families ship italics as a separate
    /// `Italic[wght]` file). Consulted whether or not `--font` is set, so
    /// `--font-italic X[wght]` alone also yields X's real bold-italic.
    fn from_other_file(files: &[Option<&'static [u8]>; 4], kind: FaceKind) -> Result<Option<Face>> {
        let mut candidates = vec![FaceKind::Regular];
        if kind == FaceKind::BoldItalic {
            candidates.extend([FaceKind::Italic, FaceKind::Bold]);
        }
        for from in candidates {
            let Some(bytes) = files[from.index()] else {
                continue;
            };
            let flag = from.flag();
            let mut plan = plan_for_style(bytes, kind).map_err(|e| anyhow!("{flag}: {e}"))?;
            if !plan.provides
                && from == FaceKind::Regular
                && !kind.is_italic()
                && regular_face_is_italic(bytes)
            {
                // The face --font supplies as Regular is itself italic (e.g.
                // `X-Italic[wght]`), so the whole set has an italic baseline:
                // bold is that file's bold italic, not a synthetic bold.
                plan = plan_for_style(bytes, kind.with_italic())
                    .map_err(|e| anyhow!("{flag}: {e}"))?;
            }
            if plan.provides {
                let source = if from == FaceKind::Regular {
                    FaceSource::FromRegularFile
                } else {
                    FaceSource::FromOtherFlag(from)
                };
                return Ok(Some(
                    plan.build(bytes, source)
                        .map_err(|e| anyhow!("{flag}: {e}"))?,
                ));
            }
        }
        Ok(None)
    }

    /// One warning per non-synthetic face whose `M` advance differs from the
    /// regular face's by more than [`ADVANCE_WARN_RATIO`].
    fn advance_warnings(&self, user_regular: bool) -> Vec<String> {
        let base = m_advance_em(&self.regular().font);
        let base_label = if user_regular {
            "--font"
        } else {
            "the embedded regular face"
        };
        let mut out = Vec::new();
        for kind in [FaceKind::Bold, FaceKind::Italic, FaceKind::BoldItalic] {
            let face = self.face(kind);
            if matches!(face.source, FaceSource::StandIn(_)) {
                continue;
            }
            let adv = m_advance_em(&face.font);
            if base <= 0.0 {
                continue;
            }
            let diff = (adv - base).abs() / base;
            if diff > ADVANCE_WARN_RATIO {
                let label = match face.source {
                    FaceSource::FromRegularFile => format!("--font ({kind:?} style)"),
                    FaceSource::FromOtherFlag(from) => format!("{} ({kind:?} style)", from.flag()),
                    _ => kind.flag().to_string(),
                };
                out.push(format!(
                    "tu: warning: {label} advance width differs from {base_label} by {}%; glyphs may overflow or underfill cells",
                    format_pct(diff * 100.0)
                ));
            }
        }
        out
    }
}

/// A percentage with one decimal, or more when fewer would hide that it's
/// over the 5% threshold (5.02 → "5.02", not "5.0").
fn format_pct(pct: f32) -> String {
    // Enough decimals that a value over the threshold never prints as the
    // threshold itself (5.004 -> "5.004", not "5.00").
    let limit = ADVANCE_WARN_RATIO * 100.0;
    for decimals in 1..=4 {
        let text = format!("{pct:.decimals$}");
        if pct <= limit || text.parse::<f32>().is_ok_and(|v| v > limit) {
            return text;
        }
    }
    format!("{pct}")
}

fn stand_in(from: &Face, from_kind: FaceKind, synthetic_bold: bool) -> Face {
    Face {
        font: from.font.clone(),
        synthetic_bold,
        source: FaceSource::StandIn(from_kind),
        variation: from.variation.clone(),
        collection_index: from.collection_index,
    }
}

/// Rendered `M` advance per pixel of font size, measured the way the renderer
/// draws: ab_glyph scales by `px / (ascent - descent)`, not by unitsPerEm, so
/// comparing em-relative advances would miss (or invent) real mismatches.
fn m_advance_em(font: &FontArc) -> f32 {
    use ab_glyph::ScaleFont;
    const PX: f32 = 100.0;
    font.as_scaled(PX).h_advance(font.glyph_id('M')) / PX
}

/// Largest font file tu reads (the biggest real CJK collections are ~120 MB);
/// keeps `--font /dev/zero` and the like from reading forever.
const MAX_FONT_FILE: u64 = 512 * 1024 * 1024;

fn read_font_file(flag: &str, path: &str) -> Result<Vec<u8>> {
    use std::io::Read;
    let file = std::fs::File::open(Path::new(path))
        .with_context(|| format!("{flag}: read font file {path:?}"))?;
    // Regular files: refuse an oversized one before reading a byte. (Devices
    // and pipes report no useful length; the capped read below covers them.)
    if let Ok(meta) = file.metadata() {
        if meta.is_file() && meta.len() > MAX_FONT_FILE {
            bail!(
                "{flag}: font file {path:?} is larger than {} MiB",
                MAX_FONT_FILE / (1024 * 1024)
            );
        }
    }
    let mut bytes = Vec::new();
    file.take(MAX_FONT_FILE + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("{flag}: read font file {path:?}"))?;
    if bytes.len() as u64 > MAX_FONT_FILE {
        bail!(
            "{flag}: font file {path:?} is larger than {} MiB",
            MAX_FONT_FILE / (1024 * 1024)
        );
    }
    Ok(bytes)
}

/// How to load a font file for one target style, decided by probing the file
/// with ttf-parser only (no copy of the font data).
struct Plan {
    /// Whether the file genuinely provides the requested style (a matching
    /// collection face, or a variable font that can produce it).
    provides: bool,
    variation: Vec<([u8; 4], f32)>,
    collection_index: u32,
}

impl Plan {
    /// Build the face over the file's shared bytes (no copy: every face
    /// from one file borrows the same buffer).
    fn build(self, bytes: &'static [u8], source: FaceSource) -> Result<Face> {
        let mut font = FontRef::try_from_slice_and_index(bytes, self.collection_index)
            .map_err(|e| anyhow!("parse font data: {e}"))?;
        for (tag, value) in &self.variation {
            font.set_variation(tag, *value);
        }
        Ok(Face {
            font: FontArc::new(NoKern(font)),
            synthetic_bold: false,
            source,
            variation: self.variation,
            collection_index: self.collection_index,
        })
    }
}

/// One variation axis of a font, as needed to choose coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Axis {
    pub tag: [u8; 4],
    pub min: f32,
    pub default: f32,
    pub max: f32,
}

/// Coordinates to apply to a variable font for `kind`, and whether the axes
/// genuinely provide that style. Pure function so the axis logic is testable
/// without font fixtures.
///
/// - `wght` = 700 for bold styles, 400 otherwise (set explicitly: the default
///   instance isn't necessarily 400), clamped to the axis range. Bold is only
///   *provided* when the axis max is ≥ 600.
/// - Italic styles: `ital` = 1 if that axis can exceed 0, else `slnt` = its
///   minimum when that is negative (the most slanted). Italic is provided only
///   when one of those applies; otherwise the neutral values below are used.
/// - Non-italic styles: `ital` = 0 / `slnt` = 0, clamped.
/// - `face_italic` (the file's own OS/2 italic/oblique bit, as in a separate
///   `Italic[wght]` file): italic styles are provided by the file itself and
///   upright ones are not; only the weight axis is set.
pub fn variation_coords(
    axes: &[Axis],
    kind: FaceKind,
    face_italic: bool,
) -> (Vec<([u8; 4], f32)>, bool) {
    let find = |tag: &[u8; 4]| axes.iter().find(|a| &a.tag == tag);
    let clamp = |a: &Axis, v: f32| v.clamp(a.min, a.max);
    let mut coords = Vec::new();
    let mut provides = true;

    if let Some(w) = find(b"wght") {
        let target = if kind.is_bold() { 700.0 } else { 400.0 };
        coords.push((*b"wght", clamp(w, target)));
        if kind.is_bold() && w.max < 600.0 {
            provides = false;
        }
    } else if kind.is_bold() {
        provides = false;
    }

    let ital = find(b"ital");
    let slnt = find(b"slnt");
    // Only axes that can actually slant count: an `ital` axis reaching 1 (any
    // max > 0), or a `slnt` axis with a negative (clockwise, italic-like) min.
    let ital_italic = ital.filter(|a| a.max > 0.0);
    let slnt_italic = slnt.filter(|a| a.min < 0.0);
    // An italic-flagged file with a usable ital/slnt axis is driven by that
    // axis like any variable font; only without one is it italic by design.
    let face_italic = face_italic && ital_italic.is_none() && slnt_italic.is_none();
    if kind.is_italic() && face_italic {
        // An italic variable file (e.g. `JetBrainsMono-Italic[wght].ttf`) is
        // italic by design: only its weight axis needs setting.
    } else if kind.is_italic() && (ital_italic.is_some() || slnt_italic.is_some()) {
        if let Some(a) = ital_italic {
            coords.push((*b"ital", clamp(a, 1.0)));
        } else if let Some(a) = slnt_italic {
            coords.push((*b"slnt", a.min));
        }
    } else {
        // Upright styles, or an italic style this file can't produce. An
        // italic-flagged file never provides an upright style, but its
        // ital/slnt axes are still set neutral (#30: non-italic → 0).
        if kind.is_italic() || face_italic {
            provides = false;
        }
        if let Some(a) = ital {
            coords.push((*b"ital", clamp(a, 0.0)));
        }
        if let Some(a) = slnt {
            coords.push((*b"slnt", clamp(a, 0.0)));
        }
    }

    (coords, provides)
}

fn is_variable(axes: &[Axis]) -> bool {
    axes.iter()
        .any(|a| matches!(&a.tag, b"wght" | b"ital" | b"slnt"))
}

/// Plan loading `bytes` for target style `kind`:
/// - collection → within the family of the face chosen for Regular: the face
///   whose OS/2 bold and italic-or-oblique bits match `kind` exactly, else a
///   variable face whose axes can produce it; else (not provided) the best
///   fallback face. Within each tier: monospace first, then closest weight
///   class. The chosen face is then planned like a single file;
/// - variable font → axes set per [`variation_coords`];
/// - plain file → as is.
fn plan_for_style(bytes: &'static [u8], kind: FaceKind) -> Result<Plan> {
    if let Some(n) = ttf_parser::fonts_in_collection(bytes) {
        // Never trust the header's face count: each face needs a 4-byte
        // offset after the 12-byte header. A count the file can't hold (e.g.
        // u32::MAX) is rejected up front, and so is an absurd one (real
        // collections have tens of faces; a hostile file listing millions of
        // entries for one face would take seconds to minutes to probe).
        let room = bytes.len().saturating_sub(12) / 4;
        if n == 0 || n as usize > room {
            bail!("parse font data: font collection header claims {n} faces but the file holds at most {room}");
        }
        if n > MAX_COLLECTION_FACES {
            bail!("parse font data: font collection lists {n} faces; at most {MAX_COLLECTION_FACES} are supported");
        }
        // Parse every face once per file (cached across the ~8 plans one
        // resolve makes); both ranking passes below reuse them.
        let faces = collection_faces(bytes, n);
        let faces = faces.as_slice();
        // Other styles stay in the family of the face chosen for Regular:
        // in a collection mixing families (Sans + Sans Mono, or Noto CJK's
        // proportional and Mono families), a bold from another family would
        // break the cell grid; a stand-in from the same family is better.
        let family = if kind == FaceKind::Regular {
            None
        } else {
            rank_faces(faces, FaceKind::Regular, None).and_then(|(_, i)| {
                faces
                    .iter()
                    .find(|(j, _)| *j == i)
                    .and_then(|(_, f)| family_name(f))
            })
        };
        let best = rank_faces(faces, kind, family.as_deref());
        let Some(((tier, ..), index)) = best else {
            bail!("parse font data: no face in the collection parses");
        };
        let face = ttf_parser::Face::parse(bytes, index)
            .map_err(|e| anyhow!("parse font data (collection face {index}): {e}"))?;
        let mut plan = plan_face(&face, index, kind);
        // An exact OS/2 match provides the style even without axes; the
        // tier-2 fallback never does.
        plan.provides = tier < 2;
        return Ok(plan);
    }

    let face = ttf_parser::Face::parse(bytes, 0).map_err(|e| anyhow!("parse font data: {e}"))?;
    let mut plan = plan_face(&face, 0, kind);
    if plan.variation.is_empty() {
        // A plain single-face file never provides another style on its own;
        // under its own flag it is used regardless (step 1).
        plan.provides = kind == FaceKind::Regular;
    }
    Ok(plan)
}

/// Monospace by the `post` table's isFixedPitch, or by `i` and `M` sharing
/// one advance (CJK monospace fonts often leave isFixedPitch clear because
/// their ideographs are double width).
fn is_monospace(face: &ttf_parser::Face<'_>) -> bool {
    if face.is_monospaced() {
        return true;
    }
    let adv = |c| face.glyph_index(c).and_then(|g| face.glyph_hor_advance(g));
    matches!((adv('i'), adv('M')), (Some(a), Some(b)) if a == b && a > 0)
}

/// Most faces in a collection tu will probe (real ones have tens).
const MAX_COLLECTION_FACES: u32 = 4096;

/// Most name records scanned per face when looking up its family.
const MAX_NAME_RECORDS: usize = 1024;

/// The face's family: the typographic family (name ID 16) when present,
/// else the legacy family (name ID 1).
fn family_name(face: &ttf_parser::Face<'_>) -> Option<String> {
    // Real name tables have tens to a few hundred records; a hostile one can
    // have 65535 per face, so scan a bounded prefix.
    let names = face.names();
    let find = |id: u16| {
        names
            .into_iter()
            .take(MAX_NAME_RECORDS)
            .filter(|n| n.name_id == id)
            .find_map(|n| n.to_string())
    };
    find(ttf_parser::name_id::TYPOGRAPHIC_FAMILY).or_else(|| find(ttf_parser::name_id::FAMILY))
}

type ParsedFaces = std::rc::Rc<Vec<(u32, ttf_parser::Face<'static>)>>;

thread_local! {
    /// Parsed faces per collection file, keyed by the (leaked, never freed)
    /// buffer's address and length.
    static COLLECTION_FACES: std::cell::RefCell<Vec<((usize, usize), ParsedFaces)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Every parseable face of a collection (faces that fail to parse are
/// skipped: they can't match), parsed once per file.
fn collection_faces(bytes: &'static [u8], n: u32) -> ParsedFaces {
    let key = (bytes.as_ptr() as usize, bytes.len());
    COLLECTION_FACES.with(|cache| {
        if let Some((_, faces)) = cache.borrow().iter().find(|(k, _)| *k == key) {
            return faces.clone();
        }
        let faces: ParsedFaces = std::rc::Rc::new(
            (0..n)
                .filter_map(|i| ttf_parser::Face::parse(bytes, i).ok().map(|f| (i, f)))
                .collect(),
        );
        cache.borrow_mut().push((key, faces.clone()));
        faces
    })
}

/// `(tier, proportional, width-class distance, weight distance)`: lower wins.
type FaceRank = (u8, u8, u8, i32);

/// Rank a collection's parsed faces for `kind` and return the best
/// `(rank, index)`: tier 0 an exact OS/2
/// bold/italic match, tier 1 a variable face whose axes can produce the
/// style, tier 2 anything (the fallback when nothing provides it); tiers 0
/// and 1 only within `family` when given. Within a tier: monospace first (a
/// CJK collection often lists its proportional family first), then normal
/// width, then the closest weight class to 400/700 (a multi-weight collection has
/// Thin/Light/Medium faces whose bold bit is clear too).
fn rank_faces(
    faces: &[(u32, ttf_parser::Face<'_>)],
    kind: FaceKind,
    family: Option<&str>,
) -> Option<(FaceRank, u32)> {
    let target = if kind.is_bold() { 700 } else { 400 };
    let mut best: Option<(FaceRank, u32)> = None;
    for (i, face) in faces {
        // Family is only looked up when filtering (name tables can be big).
        let same_family = match family {
            Some(want) => family_name(face).is_none_or(|have| have == want),
            None => true,
        };
        let tier = if same_family && os2_matches(face, kind) {
            0
        } else if same_family && plan_face(face, *i, kind).provides {
            1
        } else {
            2
        };
        let proportional = u8::from(!is_monospace(face));
        // Normal width (class 5) before Condensed/Expanded siblings.
        let width = (face.width().to_number() as i32 - 5).unsigned_abs() as u8;
        let dist = (face.weight().to_number() as i32 - target).abs();
        let rank = (tier, proportional, width, dist);
        if best.is_none_or(|(b, _)| rank < b) {
            best = Some((rank, *i));
        }
    }
    best
}

/// The face's OS/2 bold and italic-or-oblique bits match `kind` exactly.
fn os2_matches(face: &ttf_parser::Face<'_>, kind: FaceKind) -> bool {
    let italic = face.is_italic() || face.is_oblique();
    face.is_bold() == kind.is_bold() && italic == kind.is_italic()
}

/// Plan one face (of a plain file or a collection) for `kind`: variable
/// faces get coordinates per [`variation_coords`] and provide what their
/// axes can produce; static faces provide what their OS/2 bits say.
fn plan_face(face: &ttf_parser::Face<'_>, index: u32, kind: FaceKind) -> Plan {
    let axes: Vec<Axis> = face
        .variation_axes()
        .into_iter()
        .map(|a| Axis {
            tag: a.tag.to_bytes(),
            min: a.min_value,
            default: a.def_value,
            max: a.max_value,
        })
        .collect();
    if is_variable(&axes) {
        let face_italic = face.is_italic() || face.is_oblique();
        let (coords, provides) = variation_coords(&axes, kind, face_italic);
        Plan {
            provides,
            variation: coords,
            collection_index: index,
        }
    } else {
        Plan {
            provides: os2_matches(face, kind),
            variation: Vec::new(),
            collection_index: index,
        }
    }
}

/// Whether the face this file supplies as Regular is flagged italic/oblique
/// (OS/2): then the whole set has an italic baseline.
fn regular_face_is_italic(bytes: &'static [u8]) -> bool {
    // The face actually chosen for Regular (in a collection that's the
    // upright face when there is one, not necessarily index 0).
    let Ok(plan) = plan_for_style(bytes, FaceKind::Regular) else {
        return false;
    };
    // Italic-flagged, and not made upright by the Regular plan setting a
    // slant axis to 0.
    let set_slant = plan
        .variation
        .iter()
        .any(|(tag, _)| tag == b"ital" || tag == b"slnt");
    !set_slant
        && ttf_parser::Face::parse(bytes, plan.collection_index)
            .is_ok_and(|f| f.is_italic() || f.is_oblique())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const VARIABLE_FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/JetBrainsMono[wght].ttf");
    const VARIABLE_ITALIC_FIXTURE: &[u8] =
        include_bytes!("../../tests/fixtures/JetBrainsMono-Italic[wght].ttf");

    fn all(kind: FaceKind) -> Vec<u8> {
        kind.embedded_bytes().to_vec()
    }

    fn files(
        regular: Option<Vec<u8>>,
        bold: Option<Vec<u8>>,
        italic: Option<Vec<u8>>,
        bold_italic: Option<Vec<u8>>,
    ) -> [Option<Vec<u8>>; 4] {
        [regular, bold, italic, bold_italic]
    }

    /// Same underlying face: identical `M` advance and identical rasterized ink.
    fn same_font(a: &FontArc, b: &FontArc) -> bool {
        a.h_advance_unscaled(a.glyph_id('M')) == b.h_advance_unscaled(b.glyph_id('M'))
            && ink(a, 'M') == ink(b, 'M')
            && ink(a, 'g') == ink(b, 'g')
    }

    /// Number of covered pixels when rasterizing `ch` at 64px.
    pub(crate) fn ink(font: &FontArc, ch: char) -> usize {
        use ab_glyph::ScaleFont;
        let scaled = font.as_scaled(64.0);
        let glyph = font
            .glyph_id(ch)
            .with_scale_and_position(64.0, ab_glyph::point(0.0, scaled.ascent()));
        let mut n = 0;
        if let Some(g) = font.outline_glyph(glyph) {
            g.draw(|_, _, c| {
                if c > 0.5 {
                    n += 1;
                }
            });
        }
        n
    }

    /// Build a TrueType collection from single-face files: `ttcf` header,
    /// then each face's table directory with offsets rewritten to absolute.
    pub(crate) fn build_ttc(faces: &[&[u8]]) -> Vec<u8> {
        fn be16(b: &[u8], o: usize) -> u16 {
            u16::from_be_bytes([b[o], b[o + 1]])
        }
        fn be32(b: &[u8], o: usize) -> u32 {
            u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
        }
        let header_len = 12 + 4 * faces.len();
        let mut dirs: Vec<Vec<u8>> = Vec::new();
        let mut dir_total = 0;
        for f in faces {
            let n = be16(f, 4) as usize;
            let len = 12 + 16 * n;
            dirs.push(f[..len].to_vec());
            dir_total += len;
        }
        let mut out = Vec::new();
        out.extend_from_slice(b"ttcf");
        out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        out.extend_from_slice(&(faces.len() as u32).to_be_bytes());
        let mut dir_off = header_len;
        for d in &dirs {
            out.extend_from_slice(&(dir_off as u32).to_be_bytes());
            dir_off += d.len();
        }
        // Table data follows all directories; each face's data copied whole.
        let mut data_off = header_len + dir_total;
        let mut data = Vec::new();
        for (f, dir) in faces.iter().zip(dirs.iter_mut()) {
            let n = be16(f, 4) as usize;
            for t in 0..n {
                let rec = 12 + 16 * t;
                let old = be32(f, rec + 8) as usize;
                let new = (data_off + old) as u32;
                dir[rec + 8..rec + 12].copy_from_slice(&new.to_be_bytes());
            }
            data_off += f.len();
            data.extend_from_slice(f);
        }
        for d in dirs {
            out.extend_from_slice(&d);
        }
        out.extend_from_slice(&data);
        out
    }

    #[test]
    fn embedded_faces_are_the_v2_304_release() {
        let set = FontSet::embedded();
        for kind in FaceKind::ALL {
            assert_eq!(set.face(kind).source, FaceSource::Embedded, "{kind:?}");
            assert!(!set.face(kind).synthetic_bold);
            let face = ttf_parser::Face::parse(kind.embedded_bytes(), 0).unwrap();
            let head = face
                .raw_face()
                .table(ttf_parser::Tag::from_bytes(b"head"))
                .unwrap();
            // head.fontRevision is a 16.16 fixed at offset 4: 2.304 = 150995.
            let rev = u32::from_be_bytes([head[4], head[5], head[6], head[7]]);
            assert_eq!(rev, 150_995, "{kind:?} fontRevision");
            assert_eq!(face.is_bold(), kind.is_bold(), "{kind:?}");
            assert_eq!(face.is_italic(), kind.is_italic(), "{kind:?}");
        }
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        ring::digest::digest(&ring::digest::SHA256, bytes)
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// Every embedded/fixture font file is byte-identical to its release: the
    /// JetBrains Mono v2.304 zip (`fonts/ttf/`, `fonts/variable/`, `OFL.txt`)
    /// and noto-emoji `v2026-09-24-unicode18_0` (`2D/fonts/`). When updating
    /// the fonts (see CLAUDE.md), update these hashes together. (The DejaVu
    /// subsets are generated, so not pinned.)
    #[test]
    fn embedded_files_match_their_releases() {
        for (name, bytes, sha) in [
            (
                "Regular",
                EMBEDDED_REGULAR,
                "a0bf60ef0f83c5ed4d7a75d45838548b1f6873372dfac88f71804491898d138f",
            ),
            (
                "Bold",
                EMBEDDED_BOLD,
                "5590990c82e097397517f275f430af4546e1c45cff408bde4255dad142479dcb",
            ),
            (
                "Italic",
                EMBEDDED_ITALIC,
                "9d0a1f7a708e6af183f1193b7e81d40da294f5c67682c085d8401c60aac8ded4",
            ),
            (
                "BoldItalic",
                EMBEDDED_BOLD_ITALIC,
                "4039d5ce0ed225bf9c8b2c8c6436290ae2f356b7e90d70fa666227238324aa3b",
            ),
            (
                "[wght] fixture",
                VARIABLE_FIXTURE,
                "662a196d58f1183bf2d77428b6d5283fe3f45161ab021bea4036bc98e5cac016",
            ),
            (
                "Italic[wght] fixture",
                VARIABLE_ITALIC_FIXTURE,
                "f115aaa12113718c02ce72864fe6823b87241bc23d3e44cf1220155f861063f2",
            ),
            (
                "NotoColorEmoji-COLRv1.ttf (noto-emoji v2026-09-24-unicode18_0)",
                EMOJI,
                "b8e25ea68db82f9e4d0aee921f4420be2be39887bd5c893a2ad98710531f9d0c",
            ),
            (
                "NotoColorEmoji-OFL.txt",
                include_bytes!("fonts/NotoColorEmoji-OFL.txt"),
                "6a73f9541c2de74158c0e7cf6b0a58ef774f5a780bf191f2d7ec9cc53efe2bf2",
            ),
            (
                "OFL.txt",
                include_bytes!("fonts/OFL.txt"),
                "30f0c136e3c88e422d0791acd97238870f9054a9729bc34cf2ff0d4ed8cac4ad",
            ),
        ] {
            assert_eq!(sha256_hex(bytes), sha, "{name}");
        }
    }

    #[test]
    fn font_only_builds_stand_ins_and_never_mixes_embedded() {
        let (set, warnings) =
            FontSet::resolve_bytes(files(Some(all(FaceKind::Regular)), None, None, None)).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(set.regular().source, FaceSource::Flag);
        let bold = set.face(FaceKind::Bold);
        assert_eq!(bold.source, FaceSource::StandIn(FaceKind::Regular));
        assert!(bold.synthetic_bold);
        let italic = set.face(FaceKind::Italic);
        assert_eq!(italic.source, FaceSource::StandIn(FaceKind::Regular));
        assert!(!italic.synthetic_bold);
        let bi = set.face(FaceKind::BoldItalic);
        assert!(bi.synthetic_bold);
        assert!(matches!(bi.source, FaceSource::StandIn(_)));
        for kind in FaceKind::ALL {
            assert_ne!(set.face(kind).source, FaceSource::Embedded);
            assert!(same_font(&set.face(kind).font, &set.regular().font));
        }
    }

    #[test]
    fn explicit_flags_win() {
        let (set, warnings) = FontSet::resolve_bytes(files(
            Some(all(FaceKind::Regular)),
            Some(all(FaceKind::Bold)),
            Some(all(FaceKind::Italic)),
            Some(all(FaceKind::BoldItalic)),
        ))
        .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        for kind in FaceKind::ALL {
            let face = set.face(kind);
            assert_eq!(face.source, FaceSource::Flag, "{kind:?}");
            assert!(!face.synthetic_bold);
            // Each slot holds the file given for it (no swapped slots).
            let expected = FontArc::try_from_slice(kind.embedded_bytes()).unwrap();
            assert!(same_font(&face.font, &expected), "{kind:?}");
            for other in FaceKind::ALL.into_iter().filter(|&o| o != kind) {
                let other_font = FontArc::try_from_slice(other.embedded_bytes()).unwrap();
                assert!(!same_font(&face.font, &other_font), "{kind:?} vs {other:?}");
            }
        }
        let reg = ink(&set.regular().font, 'M');
        assert!(ink(&set.face(FaceKind::Bold).font, 'M') > reg);
    }

    #[test]
    fn explicit_flag_without_font_keeps_embedded_for_the_rest() {
        let (set, _) =
            FontSet::resolve_bytes(files(None, Some(all(FaceKind::Bold)), None, None)).unwrap();
        assert_eq!(set.face(FaceKind::Bold).source, FaceSource::Flag);
        assert_eq!(set.regular().source, FaceSource::Embedded);
        assert_eq!(set.face(FaceKind::Italic).source, FaceSource::Embedded);
        assert_eq!(set.face(FaceKind::BoldItalic).source, FaceSource::Embedded);
    }

    #[test]
    fn font_plus_italic_gives_synthetic_bold_italic_from_italic() {
        let (set, _) = FontSet::resolve_bytes(files(
            Some(all(FaceKind::Regular)),
            None,
            Some(all(FaceKind::Italic)),
            None,
        ))
        .unwrap();
        let bi = set.face(FaceKind::BoldItalic);
        assert_eq!(bi.source, FaceSource::StandIn(FaceKind::Italic));
        assert!(bi.synthetic_bold);
        assert!(same_font(&bi.font, &set.face(FaceKind::Italic).font));
    }

    #[test]
    fn variable_font_provides_bold_but_not_italic() {
        let (set, _) =
            FontSet::resolve_bytes(files(Some(VARIABLE_FIXTURE.to_vec()), None, None, None))
                .unwrap();
        let reg = set.regular();
        assert_eq!(reg.variation, vec![(*b"wght", 400.0)]);
        let bold = set.face(FaceKind::Bold);
        assert_eq!(bold.source, FaceSource::FromRegularFile);
        assert!(!bold.synthetic_bold);
        assert_eq!(bold.variation, vec![(*b"wght", 700.0)]);
        assert!(ink(&bold.font, 'M') > ink(&reg.font, 'M'));
        // No ital/slnt axis → italic falls to step 4.
        let italic = set.face(FaceKind::Italic);
        assert_eq!(italic.source, FaceSource::StandIn(FaceKind::Regular));
        // BoldItalic: italic is a stand-in, so it comes from the resolved Bold.
        let bi = set.face(FaceKind::BoldItalic);
        assert_eq!(bi.source, FaceSource::StandIn(FaceKind::Bold));
        assert!(!bi.synthetic_bold, "real variable bold needs no synthesis");
    }

    fn axis(tag: &[u8; 4], min: f32, default: f32, max: f32) -> Axis {
        Axis {
            tag: *tag,
            min,
            default,
            max,
        }
    }

    #[test]
    fn variation_coords_axis_logic() {
        let wght = axis(b"wght", 100.0, 100.0, 800.0);
        // wght only.
        assert_eq!(
            variation_coords(&[wght], FaceKind::Regular, false),
            (vec![(*b"wght", 400.0)], true)
        );
        assert_eq!(
            variation_coords(&[wght], FaceKind::Bold, false),
            (vec![(*b"wght", 700.0)], true)
        );
        assert!(!variation_coords(&[wght], FaceKind::Italic, false).1);
        // wght + ital.
        let ital = axis(b"ital", 0.0, 0.0, 1.0);
        assert_eq!(
            variation_coords(&[wght, ital], FaceKind::BoldItalic, false),
            (vec![(*b"wght", 700.0), (*b"ital", 1.0)], true)
        );
        assert_eq!(
            variation_coords(&[wght, ital], FaceKind::Regular, false),
            (vec![(*b"wght", 400.0), (*b"ital", 0.0)], true)
        );
        // wght + slnt: italic → slnt minimum.
        let slnt = axis(b"slnt", -15.0, 0.0, 0.0);
        assert_eq!(
            variation_coords(&[wght, slnt], FaceKind::Italic, false),
            (vec![(*b"wght", 400.0), (*b"slnt", -15.0)], true)
        );
        assert_eq!(
            variation_coords(&[wght, slnt], FaceKind::Bold, false),
            (vec![(*b"wght", 700.0), (*b"slnt", 0.0)], true)
        );
        // Clamping: a 100–500 wght axis clamps bold to 500 and doesn't provide it.
        let light = axis(b"wght", 100.0, 300.0, 500.0);
        assert_eq!(
            variation_coords(&[light], FaceKind::Bold, false),
            (vec![(*b"wght", 500.0)], false)
        );
        // Axes that can't slant don't provide italic: ital pinned at 0, or a
        // slnt axis with no negative range. Neutral values are still set.
        let ital0 = axis(b"ital", 0.0, 0.0, 0.0);
        assert_eq!(
            variation_coords(&[wght, ital0], FaceKind::Italic, false),
            (vec![(*b"wght", 400.0), (*b"ital", 0.0)], false)
        );
        let slnt_pos = axis(b"slnt", 0.0, 0.0, 12.0);
        assert_eq!(
            variation_coords(&[wght, slnt_pos], FaceKind::BoldItalic, false),
            (vec![(*b"wght", 700.0), (*b"slnt", 0.0)], false)
        );
        // ital that can't slant falls through to a usable slnt.
        assert_eq!(
            variation_coords(&[ital0, slnt], FaceKind::Italic, false),
            (vec![(*b"slnt", -15.0)], true)
        );
        // No axes at all.
        assert_eq!(
            variation_coords(&[], FaceKind::Regular, false),
            (vec![], true)
        );
        assert!(!variation_coords(&[], FaceKind::Bold, false).1);
        assert!(!variation_coords(&[], FaceKind::Italic, false).1);
    }

    #[test]
    fn collection_picks_faces_by_os2_bits() {
        let ttc = build_ttc(&[
            EMBEDDED_REGULAR,
            EMBEDDED_BOLD,
            EMBEDDED_ITALIC,
            EMBEDDED_BOLD_ITALIC,
        ]);
        assert_eq!(ttf_parser::fonts_in_collection(&ttc), Some(4));
        let (set, warnings) = FontSet::resolve_bytes(files(Some(ttc), None, None, None)).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(set.regular().collection_index, 0);
        for (kind, idx) in [
            (FaceKind::Bold, 1),
            (FaceKind::Italic, 2),
            (FaceKind::BoldItalic, 3),
        ] {
            let face = set.face(kind);
            assert_eq!(face.source, FaceSource::FromRegularFile, "{kind:?}");
            assert_eq!(face.collection_index, idx, "{kind:?}");
            assert!(!face.synthetic_bold);
        }
    }

    #[test]
    fn partial_collection_sends_missing_styles_to_stand_ins() {
        let ttc = build_ttc(&[EMBEDDED_REGULAR, EMBEDDED_BOLD]);
        let (set, _) = FontSet::resolve_bytes(files(Some(ttc), None, None, None)).unwrap();
        assert_eq!(set.face(FaceKind::Bold).source, FaceSource::FromRegularFile);
        assert_eq!(set.face(FaceKind::Bold).collection_index, 1);
        assert_eq!(
            set.face(FaceKind::Italic).source,
            FaceSource::StandIn(FaceKind::Regular)
        );
        let bi = set.face(FaceKind::BoldItalic);
        assert_eq!(bi.source, FaceSource::StandIn(FaceKind::Bold));
        assert_eq!(bi.collection_index, 1);
    }

    /// Offset of table `tag` in a single-face font file.
    fn table_offset(font: &[u8], tag: &[u8; 4]) -> usize {
        let n = u16::from_be_bytes([font[4], font[5]]) as usize;
        (0..n)
            .map(|t| 12 + 16 * t)
            .find(|&rec| &font[rec..rec + 4] == tag)
            .map(|rec| u32::from_be_bytes(font[rec + 8..rec + 12].try_into().unwrap()) as usize)
            .expect("table present")
    }

    /// A copy of `font` whose `M` advance (the real `hmtx` advance width) is
    /// scaled by `factor`; everything else, including the vertical metrics
    /// that set the render scale, is untouched.
    pub(crate) fn with_m_advance_scaled(font: &[u8], factor: f32) -> Vec<u8> {
        let mut out = font.to_vec();
        let face = ttf_parser::Face::parse(font, 0).unwrap();
        let gid = face.glyph_index('M').unwrap().0 as usize;
        let hhea = table_offset(font, b"hhea");
        let long_metrics = u16::from_be_bytes([font[hhea + 34], font[hhea + 35]]) as usize;
        let hmtx = table_offset(font, b"hmtx");
        let rec = hmtx + 4 * gid.min(long_metrics - 1);
        let adv = u16::from_be_bytes([out[rec], out[rec + 1]]);
        let scaled = (adv as f32 * factor).round() as u16;
        out[rec..rec + 2].copy_from_slice(&scaled.to_be_bytes());
        out
    }

    #[test]
    fn variable_italic_file_supplies_real_bold_italic() {
        // How variable families ship: upright [wght] + Italic[wght].
        let (set, _) = FontSet::resolve_bytes(files(
            Some(VARIABLE_FIXTURE.to_vec()),
            None,
            Some(VARIABLE_ITALIC_FIXTURE.to_vec()),
            None,
        ))
        .unwrap();
        let italic = set.face(FaceKind::Italic);
        assert_eq!(italic.source, FaceSource::Flag);
        assert_eq!(italic.variation, vec![(*b"wght", 400.0)]);
        let bi = set.face(FaceKind::BoldItalic);
        assert_eq!(bi.source, FaceSource::FromOtherFlag(FaceKind::Italic));
        assert!(
            !bi.synthetic_bold,
            "real weight-700 italic, not synthesized"
        );
        assert_eq!(bi.variation, vec![(*b"wght", 700.0)]);
        assert!(ink(&bi.font, 'M') > ink(&italic.font, 'M'));
        // Bold still comes from the upright file.
        assert_eq!(set.face(FaceKind::Bold).source, FaceSource::FromRegularFile);
    }

    #[test]
    fn variation_coords_for_an_italic_file() {
        let wght = axis(b"wght", 100.0, 100.0, 800.0);
        assert_eq!(
            variation_coords(&[wght], FaceKind::BoldItalic, true),
            (vec![(*b"wght", 700.0)], true)
        );
        assert_eq!(
            variation_coords(&[wght], FaceKind::Italic, true),
            (vec![(*b"wght", 400.0)], true)
        );
        assert!(!variation_coords(&[wght], FaceKind::Regular, true).1);
        assert!(!variation_coords(&[wght], FaceKind::Bold, true).1);
        // An italic-flagged file *with* a usable ital axis is driven by the
        // axis: upright Regular is provided at ital 0, italic at ital 1.
        let ital = axis(b"ital", 0.0, 1.0, 1.0);
        assert_eq!(
            variation_coords(&[wght, ital], FaceKind::Regular, true),
            (vec![(*b"wght", 400.0), (*b"ital", 0.0)], true)
        );
        assert_eq!(
            variation_coords(&[wght, ital], FaceKind::Italic, true),
            (vec![(*b"wght", 400.0), (*b"ital", 1.0)], true)
        );
        // Same with a usable slnt axis (default slanted): upright Regular is
        // provided at slnt 0.
        let slnt = axis(b"slnt", -12.0, -12.0, 0.0);
        assert_eq!(
            variation_coords(&[wght, slnt], FaceKind::Regular, true),
            (vec![(*b"wght", 400.0), (*b"slnt", 0.0)], true)
        );
        // Without a usable slant axis (slnt can't go negative), the file is
        // italic by design: upright styles get neutral coordinates but
        // aren't provided.
        let slnt_pos = axis(b"slnt", 0.0, 0.0, 10.0);
        assert_eq!(
            variation_coords(&[wght, slnt_pos], FaceKind::Regular, true),
            (vec![(*b"wght", 400.0), (*b"slnt", 0.0)], false)
        );
    }

    #[test]
    fn variable_italic_file_without_font_supplies_bold_italic() {
        // --font-italic alone: BoldItalic follows the italic family instead
        // of falling back to embedded JetBrains Mono BoldItalic.
        let (set, _) = FontSet::resolve_bytes(files(
            None,
            None,
            Some(VARIABLE_ITALIC_FIXTURE.to_vec()),
            None,
        ))
        .unwrap();
        assert_eq!(set.regular().source, FaceSource::Embedded);
        assert_eq!(set.face(FaceKind::Bold).source, FaceSource::Embedded);
        let bi = set.face(FaceKind::BoldItalic);
        assert_eq!(bi.source, FaceSource::FromOtherFlag(FaceKind::Italic));
        assert_eq!(bi.variation, vec![(*b"wght", 700.0)]);
        // A static italic file doesn't provide BoldItalic: embedded it is.
        let (set, _) =
            FontSet::resolve_bytes(files(None, None, Some(all(FaceKind::Italic)), None)).unwrap();
        assert_eq!(set.face(FaceKind::BoldItalic).source, FaceSource::Embedded);
    }

    #[test]
    fn bogus_collection_face_count_fails_fast_with_the_flag() {
        // `ttcf`, version 1.0, numFonts = u32::MAX, and nothing else.
        let mut bad = b"ttcf".to_vec();
        bad.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        bad.extend_from_slice(&u32::MAX.to_be_bytes());
        let started = std::time::Instant::now();
        let err = FontSet::resolve_bytes(files(Some(bad), None, None, None))
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("--font: parse font data"), "{err}");
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    /// A copy of a single-face font with its OS/2 usWeightClass replaced.
    fn with_weight_class(font: &[u8], weight: u16) -> Vec<u8> {
        let mut out = font.to_vec();
        let os2 = table_offset(font, b"OS/2");
        out[os2 + 4..os2 + 6].copy_from_slice(&weight.to_be_bytes());
        out
    }

    #[test]
    fn collection_prefers_the_closest_weight_class() {
        // A multi-weight collection: Thin and Light also have the bold bit
        // clear, but Regular (400) must win, wherever it sits.
        let thin = with_weight_class(EMBEDDED_REGULAR, 100);
        let light = with_weight_class(EMBEDDED_REGULAR, 300);
        let semibold = with_weight_class(EMBEDDED_BOLD, 600);
        let ttc = build_ttc(&[&thin, &light, EMBEDDED_REGULAR, &semibold, EMBEDDED_BOLD]);
        let (set, _) = FontSet::resolve_bytes(files(Some(ttc), None, None, None)).unwrap();
        assert_eq!(set.regular().collection_index, 2);
        assert_eq!(set.face(FaceKind::Bold).collection_index, 4);
    }

    #[test]
    fn explicit_flag_beats_a_style_the_font_file_provides() {
        let ttc = build_ttc(&[EMBEDDED_REGULAR, EMBEDDED_BOLD]);
        // --font provides Bold, but --font-bold names another file: it wins.
        let (set, _) = FontSet::resolve_bytes(files(
            Some(ttc),
            Some(all(FaceKind::BoldItalic)),
            None,
            None,
        ))
        .unwrap();
        let bold = set.face(FaceKind::Bold);
        assert_eq!(bold.source, FaceSource::Flag);
        assert!(same_font(
            &bold.font,
            &FontArc::try_from_slice(EMBEDDED_BOLD_ITALIC).unwrap()
        ));
    }

    #[test]
    fn variable_face_inside_a_collection_gets_its_axes() {
        let ttc = build_ttc(&[VARIABLE_FIXTURE]);
        let (set, _) = FontSet::resolve_bytes(files(Some(ttc), None, None, None)).unwrap();
        assert_eq!(set.regular().variation, vec![(*b"wght", 400.0)]);
        let bold = set.face(FaceKind::Bold);
        assert_eq!(bold.source, FaceSource::FromRegularFile);
        assert!(!bold.synthetic_bold);
        assert_eq!(bold.variation, vec![(*b"wght", 700.0)]);
        assert!(ink(&bold.font, 'M') > ink(&set.regular().font, 'M'));
        // Same rendering as the plain variable file.
        let (plain, _) =
            FontSet::resolve_bytes(files(Some(VARIABLE_FIXTURE.to_vec()), None, None, None))
                .unwrap();
        assert!(same_font(&bold.font, &plain.face(FaceKind::Bold).font));
    }

    #[test]
    fn italic_variable_file_as_font_gets_real_bold() {
        let (set, _) = FontSet::resolve_bytes(files(
            Some(VARIABLE_ITALIC_FIXTURE.to_vec()),
            None,
            None,
            None,
        ))
        .unwrap();
        let bold = set.face(FaceKind::Bold);
        assert_eq!(bold.source, FaceSource::FromRegularFile);
        assert!(!bold.synthetic_bold, "weight 700 of the italic file");
        assert_eq!(bold.variation, vec![(*b"wght", 700.0)]);
        // ...and consistent with BoldItalic from the same file.
        let bi = set.face(FaceKind::BoldItalic);
        assert!(!bi.synthetic_bold);
        assert!(same_font(&bold.font, &bi.font));
    }

    #[test]
    fn font_without_usable_advance_is_an_error_not_a_panic() {
        let zero = with_m_advance_scaled(EMBEDDED_REGULAR, 0.0);
        let err = FontSet::resolve_bytes(files(Some(zero), None, None, None))
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("--font: font has no usable advance width"),
            "{err}"
        );
    }

    #[test]
    fn warning_reports_the_exact_percentage() {
        let (_, warnings) = FontSet::resolve_bytes(files(
            Some(all(FaceKind::Regular)),
            Some(with_m_advance_scaled(EMBEDDED_BOLD, 1.054)),
            None,
            None,
        ))
        .unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        // 600 units * 1.054 = 632 (rounded): 5.33%, shown as 5.3% -- not "5%".
        assert!(warnings[0].contains("by 5.3%"), "{}", warnings[0]);
    }

    #[test]
    fn italic_first_face_in_a_collection_does_not_make_bold_italic() {
        // [Italic, Regular, BoldItalic] with no upright Bold: Regular is the
        // upright face, so Bold is a synthetic bold of it (step 4), never
        // the BoldItalic face.
        let ttc = build_ttc(&[EMBEDDED_ITALIC, EMBEDDED_REGULAR, EMBEDDED_BOLD_ITALIC]);
        let (set, _) = FontSet::resolve_bytes(files(Some(ttc), None, None, None)).unwrap();
        assert_eq!(set.regular().collection_index, 1);
        let bold = set.face(FaceKind::Bold);
        assert_eq!(bold.source, FaceSource::StandIn(FaceKind::Regular));
        assert!(bold.synthetic_bold);
        assert_eq!(bold.collection_index, 1);
        assert_eq!(set.face(FaceKind::BoldItalic).collection_index, 2);
    }

    #[test]
    fn static_os2_match_outranks_a_variable_face() {
        // Bold: the static Bold face (exact OS/2 match) beats the variable
        // face that could also produce bold.
        let ttc = build_ttc(&[VARIABLE_FIXTURE, EMBEDDED_BOLD]);
        let (set, _) = FontSet::resolve_bytes(files(Some(ttc), None, None, None)).unwrap();
        let bold = set.face(FaceKind::Bold);
        assert_eq!(bold.collection_index, 1);
        assert!(bold.variation.is_empty());
    }

    /// A copy of a single-face font with every vertical metric zeroed (hhea
    /// ascender/descender/lineGap, OS/2 typo and win metrics).
    fn with_zero_vertical_metrics(font: &[u8]) -> Vec<u8> {
        let mut out = font.to_vec();
        let hhea = table_offset(font, b"hhea");
        out[hhea + 4..hhea + 10].fill(0);
        let os2 = table_offset(font, b"OS/2");
        out[os2 + 68..os2 + 74].fill(0);
        out[os2 + 74..os2 + 78].fill(0);
        out
    }

    #[test]
    fn zero_vertical_metrics_are_rejected_for_any_face() {
        let flat = with_zero_vertical_metrics(EMBEDDED_BOLD);
        let err = FontSet::resolve_bytes(files(
            Some(all(FaceKind::Regular)),
            Some(flat.clone()),
            None,
            None,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.starts_with("--font-bold: font has no usable"), "{err}");
        let err = FontSet::resolve_bytes(files(None, None, None, Some(flat.clone())))
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("--font-bold-italic: font has no usable"),
            "{err}"
        );
        let err = FontSet::resolve_bytes(files(Some(flat), None, None, None))
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("--font: font has no usable"), "{err}");
    }

    /// A copy of a single-face font whose hhea/OS/2 line height is 1 unit.
    fn with_one_unit_height(font: &[u8]) -> Vec<u8> {
        let mut out = with_zero_vertical_metrics(font);
        let hhea = table_offset(font, b"hhea");
        out[hhea + 4..hhea + 6].copy_from_slice(&1i16.to_be_bytes());
        let os2 = table_offset(font, b"OS/2");
        out[os2 + 68..os2 + 70].copy_from_slice(&1i16.to_be_bytes());
        out[os2 + 74..os2 + 76].copy_from_slice(&1u16.to_be_bytes());
        out
    }

    #[test]
    fn degenerate_line_height_is_rejected_not_rendered_huge() {
        let err = FontSet::resolve_bytes(files(
            Some(all(FaceKind::Regular)),
            Some(with_one_unit_height(EMBEDDED_BOLD)),
            None,
            None,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.starts_with("--font-bold: font has no usable"), "{err}");
    }

    /// A copy of a single-face font made proportional: `M` widened and the
    /// post table's isFixedPitch cleared.
    fn proportional(font: &[u8]) -> Vec<u8> {
        let mut out = with_m_advance_scaled(font, 1.3);
        let post = table_offset(font, b"post");
        out[post + 12..post + 16].fill(0);
        out
    }

    #[test]
    fn collection_prefers_a_monospace_face() {
        // Like Noto Sans CJK: the proportional family is listed first.
        let prop = proportional(EMBEDDED_REGULAR);
        assert!(!is_monospace(&ttf_parser::Face::parse(&prop, 0).unwrap()));
        assert!(is_monospace(
            &ttf_parser::Face::parse(EMBEDDED_REGULAR, 0).unwrap()
        ));
        let ttc = build_ttc(&[&prop, EMBEDDED_REGULAR]);
        let (set, warnings) = FontSet::resolve_bytes(files(Some(ttc), None, None, None)).unwrap();
        assert_eq!(set.regular().collection_index, 1);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn static_italic_collection_as_font_gets_its_bold_italic_for_bold() {
        // [Italic, BoldItalic], no upright face: Regular is the italic face,
        // so the set has an italic baseline and Bold is the BoldItalic face.
        let ttc = build_ttc(&[EMBEDDED_ITALIC, EMBEDDED_BOLD_ITALIC]);
        let (set, _) = FontSet::resolve_bytes(files(Some(ttc), None, None, None)).unwrap();
        assert_eq!(set.regular().collection_index, 0);
        let bold = set.face(FaceKind::Bold);
        assert_eq!(bold.source, FaceSource::FromRegularFile);
        assert_eq!(bold.collection_index, 1);
        assert!(!bold.synthetic_bold);
    }

    #[test]
    fn equivalent_paths_are_read_once() {
        let (set, _) = FontSet::resolve(&FontPaths {
            regular: Some("src/render/fonts/JetBrainsMono-Regular.ttf".into()),
            bold: Some("./src/render/fonts/JetBrainsMono-Regular.ttf".into()),
            ..Default::default()
        })
        .unwrap();
        let a = set.regular().font.font_data().as_ptr();
        let b = set.face(FaceKind::Bold).font.font_data().as_ptr();
        assert_eq!(a, b);
    }

    /// A copy of a font whose family name reads "JetBrains Xono" (same
    /// length, patched in every name record encoding).
    fn other_family(font: &[u8]) -> Vec<u8> {
        fn replace_all(hay: &mut [u8], from: &[u8], to: &[u8]) {
            let mut i = 0;
            while i + from.len() <= hay.len() {
                if &hay[i..i + from.len()] == from {
                    hay[i..i + from.len()].copy_from_slice(to);
                    i += from.len();
                } else {
                    i += 1;
                }
            }
        }
        let utf16 = |t: &str| {
            t.encode_utf16()
                .flat_map(u16::to_be_bytes)
                .collect::<Vec<u8>>()
        };
        let mut out = font.to_vec();
        replace_all(&mut out, &utf16("JetBrains Mono"), &utf16("JetBrains Xono"));
        replace_all(&mut out, b"JetBrains Mono", b"JetBrains Xono");
        out
    }

    #[test]
    fn collection_keeps_other_styles_in_the_regular_family() {
        // Regular from family A; the only Bold is family B: no cross-family
        // bold, a synthetic bold of Regular instead.
        let bold_b = other_family(EMBEDDED_BOLD);
        assert_eq!(
            family_name(&ttf_parser::Face::parse(&bold_b, 0).unwrap()).as_deref(),
            Some("JetBrains Xono")
        );
        let ttc = build_ttc(&[EMBEDDED_REGULAR, &bold_b]);
        let (set, _) = FontSet::resolve_bytes(files(Some(ttc), None, None, None)).unwrap();
        assert_eq!(set.regular().collection_index, 0);
        let bold = set.face(FaceKind::Bold);
        assert_eq!(bold.source, FaceSource::StandIn(FaceKind::Regular));
        assert!(bold.synthetic_bold);
    }

    #[test]
    fn unmatched_style_falls_back_to_a_monospace_face() {
        // A collection with no italic face, proportional face first, given
        // as --font-italic: the fallback picks the monospace face.
        let ttc = build_ttc(&[&proportional(EMBEDDED_REGULAR), EMBEDDED_REGULAR]);
        let (set, warnings) =
            FontSet::resolve_bytes(files(Some(all(FaceKind::Regular)), None, Some(ttc), None))
                .unwrap();
        assert_eq!(set.face(FaceKind::Italic).collection_index, 1);
        assert!(warnings.is_empty(), "{warnings:?}");
        // An all-bold collection as --font: Regular falls back to the
        // monospace bold, so the grid is monospace.
        let ttc = build_ttc(&[&proportional(EMBEDDED_BOLD), EMBEDDED_BOLD]);
        let (set, warnings) = FontSet::resolve_bytes(files(Some(ttc), None, None, None)).unwrap();
        assert_eq!(set.regular().collection_index, 1);
        assert_eq!(set.face(FaceKind::Bold).collection_index, 1);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn absurd_collection_face_count_is_rejected() {
        let n = MAX_COLLECTION_FACES + 1;
        let mut bad = b"ttcf".to_vec();
        bad.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        bad.extend_from_slice(&n.to_be_bytes());
        bad.resize(12 + 4 * n as usize, 0);
        let err = FontSet::resolve_bytes(files(Some(bad), None, None, None))
            .unwrap_err()
            .to_string();
        assert!(err.contains("at most 4096 are supported"), "{err}");
    }

    /// Rebuild a single-face font with table `tag` set to `data` (added, or
    /// replacing an existing one). Checksums aren't recomputed (ttf-parser
    /// doesn't check them).
    pub(crate) fn with_table(font: &[u8], tag: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let be16 = |o: usize| u16::from_be_bytes([font[o], font[o + 1]]);
        let be32 = |o: usize| u32::from_be_bytes(font[o..o + 4].try_into().unwrap());
        let n = be16(4) as usize;
        let mut tables: Vec<([u8; 4], Vec<u8>)> = (0..n)
            .map(|t| {
                let rec = 12 + 16 * t;
                let (off, len) = (be32(rec + 8) as usize, be32(rec + 12) as usize);
                (
                    font[rec..rec + 4].try_into().unwrap(),
                    font[off..off + len].to_vec(),
                )
            })
            .filter(|(t, _)| t != tag)
            .collect();
        tables.push((*tag, data.to_vec()));
        tables.sort_by_key(|a| a.0);
        let count = tables.len();
        let pow2 = 1usize << (usize::BITS - 1 - count.leading_zeros());
        let mut out = font[0..4].to_vec();
        out.extend_from_slice(&(count as u16).to_be_bytes());
        out.extend_from_slice(&((pow2 * 16) as u16).to_be_bytes());
        out.extend_from_slice(&(pow2.trailing_zeros() as u16).to_be_bytes());
        out.extend_from_slice(&((count * 16 - pow2 * 16) as u16).to_be_bytes());
        let mut offset = 12 + 16 * count;
        let mut body = Vec::new();
        for (t, d) in &tables {
            out.extend_from_slice(t);
            out.extend_from_slice(&0u32.to_be_bytes());
            out.extend_from_slice(&(offset as u32).to_be_bytes());
            out.extend_from_slice(&(d.len() as u32).to_be_bytes());
            body.extend_from_slice(d);
            while body.len() % 4 != 0 {
                body.push(0);
            }
            offset = 12 + 16 * count + body.len();
        }
        out.extend_from_slice(&body);
        out
    }

    /// A legacy `kern` table (format 0) with the given pairs.
    fn kern_table(pairs: &[(u16, u16, i16)]) -> Vec<u8> {
        let mut pairs = pairs.to_vec();
        pairs.sort();
        let n = pairs.len() as u16;
        let mut t = Vec::new();
        for v in [0u16, 1] {
            t.extend_from_slice(&v.to_be_bytes()); // version, nTables
        }
        // Subtable: version 0, length, coverage 1 (horizontal, format 0),
        // nPairs, then binary-search fields (unused by ttf-parser).
        for v in [0u16, 14 + 6 * n, 1, n, 6, 0, 0] {
            t.extend_from_slice(&v.to_be_bytes());
        }
        for (l, r, v) in pairs {
            t.extend_from_slice(&l.to_be_bytes());
            t.extend_from_slice(&r.to_be_bytes());
            t.extend_from_slice(&v.to_be_bytes());
        }
        t
    }

    /// JetBrains Mono Regular with a hostile kern pair between `e` and
    /// U+0301, in both orders (imageproc 0.27 looks pairs up reversed).
    pub(crate) fn hostile_kern_font() -> Vec<u8> {
        let face = ttf_parser::Face::parse(EMBEDDED_REGULAR, 0).unwrap();
        let e = face.glyph_index('e').unwrap().0;
        let acute = face.glyph_index('\u{301}').unwrap().0;
        with_table(
            EMBEDDED_REGULAR,
            b"kern",
            &kern_table(&[(e, acute, -30000), (acute, e, -30000)]),
        )
    }

    #[test]
    fn hostile_kern_pair_is_neutralized() {
        let font = hostile_kern_font();
        // The crafted table really kerns without the wrapper...
        let raw = FontRef::try_from_slice(&font).unwrap();
        let (e, acute) = (raw.glyph_id('e'), raw.glyph_id('\u{301}'));
        assert_eq!(raw.kern_unscaled(e, acute), -30000.0);
        // ...and the resolved face doesn't.
        let (set, _) = FontSet::resolve_bytes(files(Some(font), None, None, None)).unwrap();
        assert_eq!(set.regular().font.kern_unscaled(e, acute), 0.0);
    }

    /// A `name` table with `filler` copyright records, then a family record.
    fn name_table_with_family_after(filler: usize, family: &str) -> Vec<u8> {
        let fam: Vec<u8> = family.encode_utf16().flat_map(u16::to_be_bytes).collect();
        let count = filler + 1;
        let mut t = Vec::new();
        for v in [0u16, count as u16, (6 + 12 * count) as u16] {
            t.extend_from_slice(&v.to_be_bytes());
        }
        for _ in 0..filler {
            for v in [3u16, 1, 0x409, 0, 0, 0] {
                t.extend_from_slice(&v.to_be_bytes());
            }
        }
        for v in [3u16, 1, 0x409, 1, fam.len() as u16, 0] {
            t.extend_from_slice(&v.to_be_bytes());
        }
        t.extend_from_slice(&fam);
        t
    }

    #[test]
    fn family_lookup_scans_a_bounded_number_of_name_records() {
        let near = with_table(
            EMBEDDED_REGULAR,
            b"name",
            &name_table_with_family_after(10, "Near"),
        );
        assert_eq!(
            family_name(&ttf_parser::Face::parse(&near, 0).unwrap()).as_deref(),
            Some("Near")
        );
        let far = with_table(
            EMBEDDED_REGULAR,
            b"name",
            &name_table_with_family_after(MAX_NAME_RECORDS + 10, "Far"),
        );
        assert_eq!(
            family_name(&ttf_parser::Face::parse(&far, 0).unwrap()),
            None
        );
    }

    #[test]
    fn faces_never_kern() {
        // Embedded and user faces alike: a cell never kerns (and a hostile
        // negative kern can't trip imageproc's layout assert).
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/render/fonts/JetBrainsMono-Regular.ttf"
        );
        for set in [
            FontSet::embedded(),
            FontSet::resolve(&FontPaths {
                regular: Some(path.into()),
                ..Default::default()
            })
            .unwrap()
            .0,
        ] {
            for kind in FaceKind::ALL {
                let f = &set.face(kind).font;
                let (a, b) = (f.glyph_id('A'), f.glyph_id('V'));
                assert_eq!(f.kern_unscaled(a, b), 0.0, "{kind:?}");
            }
        }
    }

    /// A copy of a single-face font whose line height and every advance are
    /// shrunk together (passes the advance check, not the em check).
    fn with_scaled_down_metrics(font: &[u8]) -> Vec<u8> {
        let mut out = with_zero_vertical_metrics(font);
        let hhea = table_offset(font, b"hhea");
        out[hhea + 4..hhea + 6].copy_from_slice(&10i16.to_be_bytes());
        let os2 = table_offset(font, b"OS/2");
        out[os2 + 68..os2 + 70].copy_from_slice(&10i16.to_be_bytes());
        out[os2 + 74..os2 + 76].copy_from_slice(&10u16.to_be_bytes());
        let long_metrics = u16::from_be_bytes([font[hhea + 34], font[hhea + 35]]) as usize;
        let hmtx = table_offset(font, b"hmtx");
        for i in 0..long_metrics {
            out[hmtx + 4 * i..hmtx + 4 * i + 2].copy_from_slice(&5u16.to_be_bytes());
        }
        out
    }

    #[test]
    fn line_height_far_below_the_em_is_rejected() {
        let tiny = with_scaled_down_metrics(EMBEDDED_REGULAR);
        let err = FontSet::resolve_bytes(files(Some(tiny), None, None, None))
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("--font: font has no usable"), "{err}");
    }

    #[test]
    fn same_path_under_several_flags_is_read_once() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/render/fonts/JetBrainsMono-Regular.ttf"
        );
        let (set, _) = FontSet::resolve(&FontPaths {
            regular: Some(path.into()),
            italic: Some(path.into()),
            ..Default::default()
        })
        .unwrap();
        // Both faces borrow the very same bytes.
        let a = set.regular().font.font_data().as_ptr();
        let b = set.face(FaceKind::Italic).font.font_data().as_ptr();
        assert_eq!(a, b);
    }

    #[test]
    fn warning_near_the_threshold_shows_two_decimals() {
        assert_eq!(format_pct(5.02), "5.02");
        assert_eq!(format_pct(5.049), "5.05");
        assert_eq!(format_pct(5.33), "5.3");
        assert_eq!(format_pct(50.0), "50.0");
        assert_eq!(format_pct(5.004), "5.004");
        assert_eq!(format_pct(4.9), "4.9");
    }

    #[test]
    fn unparsable_collection_face_is_skipped_not_fatal() {
        let mut ttc = build_ttc(&[EMBEDDED_REGULAR, EMBEDDED_BOLD]);
        // Corrupt the second face's sfnt version tag: ttf-parser rejects it.
        let dir1 = u32::from_be_bytes(ttc[16..20].try_into().unwrap()) as usize;
        ttc[dir1..dir1 + 4].copy_from_slice(b"XXXX");
        let (set, _) = FontSet::resolve_bytes(files(Some(ttc), None, None, None)).unwrap();
        assert_eq!(set.regular().collection_index, 0);
        assert_eq!(
            set.face(FaceKind::Bold).source,
            FaceSource::StandIn(FaceKind::Regular)
        );
    }

    #[test]
    fn mismatched_advance_warns_once_per_face_and_still_resolves() {
        let wide_bold = with_m_advance_scaled(EMBEDDED_BOLD, 1.5);
        let (set, warnings) = FontSet::resolve_bytes(files(
            Some(all(FaceKind::Regular)),
            Some(wide_bold),
            None,
            None,
        ))
        .unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0]
                .starts_with("tu: warning: --font-bold advance width differs from --font by 50.0%"),
            "{}",
            warnings[0]
        );
        assert_eq!(set.face(FaceKind::Bold).source, FaceSource::Flag);
    }

    #[test]
    fn matching_rendered_width_does_not_warn() {
        // Doubling unitsPerEm changes the em-relative advance but not the
        // rendered width (ab_glyph scales by ascent - descent): no warning.
        let mut bold = all(FaceKind::Bold);
        let head = table_offset(&bold, b"head");
        let upem = u16::from_be_bytes([bold[head + 18], bold[head + 19]]);
        bold[head + 18..head + 20].copy_from_slice(&(upem * 2).to_be_bytes());
        let (_, warnings) =
            FontSet::resolve_bytes(files(Some(all(FaceKind::Regular)), Some(bold), None, None))
                .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        // And a small (3%) real difference stays under the 5% threshold.
        let (_, warnings) = FontSet::resolve_bytes(files(
            Some(all(FaceKind::Regular)),
            Some(with_m_advance_scaled(EMBEDDED_BOLD, 1.03)),
            None,
            None,
        ))
        .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn unparsable_font_error_names_the_flag() {
        let err = FontSet::resolve_bytes(files(
            Some(all(FaceKind::Regular)),
            None,
            Some(b"definitely not a font".to_vec()),
            None,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.starts_with("--font-italic: parse font data"), "{err}");

        let err = FontSet::resolve(&FontPaths {
            bold_italic: Some("/nonexistent/tu-test-font.ttf".into()),
            ..Default::default()
        })
        .unwrap_err()
        .to_string();
        assert!(
            err.starts_with("--font-bold-italic: read font file"),
            "{err}"
        );
    }

    // --- #19: fallback chain ---------------------------------------------

    /// Index of the fallback tier `pick` chose, or `None` for the face itself.
    fn tier(set: &FontSet, pick: &Pick, wide: bool) -> Option<usize> {
        set.fallbacks
            .tiers
            .iter()
            .position(|t| std::ptr::eq(pick.font, &t.fonts[usize::from(wide)]))
    }

    #[test]
    fn fallback_chain_covers_spinners_jetbrains_mono_lacks() {
        let set = FontSet::embedded();
        assert_eq!(set.fallbacks.tiers.len(), 3);
        assert_eq!(
            tier(&set, &set.pick(FaceKind::Regular, "M", false), false),
            None
        );
        // ◐◓◑◒ (forestui's spinner) and arrows from DejaVu Sans Mono; Braille
        // spinners and ⟳ only DejaVu Sans has.
        for (text, want) in [("◐", 0), ("◒", 0), ("↻", 0), ("⠋", 1), ("⣾", 1), ("⟳", 1)]
        {
            let c = text.chars().next().unwrap();
            assert!(
                !has_glyph(&set.regular().font, c),
                "JetBrains Mono gained {text}"
            );
            for wide in [false, true] {
                let pick = set.pick(FaceKind::Regular, text, wide);
                assert_eq!(tier(&set, &pick, wide), Some(want), "{text}");
                assert!(!pick.synthetic_bold);
                assert_eq!(pick.text, text);
            }
            // Fallbacks have no bold face: bold cells get synthetic bold.
            assert!(set.pick(FaceKind::Bold, text, false).synthetic_bold);
            assert!(set.pick(FaceKind::BoldItalic, text, false).synthetic_bold);
            assert!(!set.pick(FaceKind::Italic, text, false).synthetic_bold);
        }
    }

    /// The fallback subsets hold only what the embedded faces lack, so they
    /// track the JetBrains Mono release. Fails when JetBrains Mono is updated
    /// and gains glyphs: rerun `scripts/update-fallback-fonts.py`.
    #[test]
    fn fallback_subsets_only_hold_what_jetbrains_mono_lacks() {
        let primary = FontRef::try_from_slice(EMBEDDED_REGULAR).unwrap();
        let mut earlier: Vec<FontRef<'_>> = vec![primary];
        // Noto Color Emoji (the last tier) is embedded unmodified.
        let (emoji, subsets) = FALLBACKS.split_last().unwrap();
        assert!(std::ptr::eq(*emoji, EMOJI));
        for (i, bytes) in subsets.iter().enumerate() {
            let font = FontRef::try_from_slice(bytes).unwrap();
            let overlap: Vec<char> = font
                .codepoint_ids()
                .map(|(_, c)| c)
                .filter(|&c| earlier.iter().any(|f| f.glyph_id(c).0 != 0))
                .collect();
            assert!(
                overlap.is_empty(),
                "fallback {i} repeats {} codepoints an earlier font has (e.g. {:?}): \
                 regenerate with scripts/update-fallback-fonts.py",
                overlap.len(),
                &overlap[..overlap.len().min(5)]
            );
            earlier.push(font);
        }
    }

    #[test]
    fn jetbrains_mono_backs_a_user_font() {
        // A user --font lacking Latin/Cyrillic (here: a DejaVu subset) gets
        // them from embedded JetBrains Mono, tier 0; the DejaVu tiers and the
        // emoji font follow.
        let (set, _) =
            FontSet::resolve_bytes(files(Some(FALLBACKS[1].to_vec()), None, None, None)).unwrap();
        assert_eq!(set.fallbacks.tiers.len(), FALLBACKS.len() + 1);
        for text in ["A", "Ж", "✓", "≤", "α"] {
            let pick = set.pick(FaceKind::Regular, text, false);
            assert_eq!(tier(&set, &pick, false), Some(0), "{text}");
        }
        assert_eq!(
            tier(&set, &set.pick(FaceKind::Regular, "◐", false), false),
            Some(1)
        );
        assert!(set
            .pick(FaceKind::Regular, "😀", true)
            .tier
            .is_some_and(|t| t.color.is_some()));
        // A user --font-bold alone gets the same chain.
        let (bold_only, _) =
            FontSet::resolve_bytes(files(None, Some(FALLBACKS[1].to_vec()), None, None)).unwrap();
        assert_eq!(bold_only.fallbacks.tiers.len(), FALLBACKS.len() + 1);
        // The embedded set has no such tier: its own face is JetBrains Mono.
        assert_eq!(FontSet::embedded().fallbacks.tiers.len(), FALLBACKS.len());
    }

    #[test]
    fn emoji_presentation_picks_the_color_font() {
        let set = FontSet::embedded();
        let color = |p: &Pick| p.tier.is_some_and(|t| t.color.is_some());
        // Wide emoji are color, even ⚡ that JetBrains Mono has; never
        // synthetic bold.
        for text in ["🔥", "😀", "✅", "✨", "⚡"] {
            assert!(color(&set.pick(FaceKind::Regular, text, true)), "{text}");
            assert!(!set.pick(FaceKind::Bold, text, true).synthetic_bold);
        }
        // Narrow symbols are text style unless U+FE0F asks for emoji.
        for text in ["❤", "☀", "⚠"] {
            assert!(!color(&set.pick(FaceKind::Regular, text, false)), "{text}");
            let emoji = format!("{text}\u{FE0F}");
            let pick = set.pick(FaceKind::Regular, &emoji, false);
            assert!(color(&pick), "{emoji:?}");
            assert_eq!(pick.text, text);
        }
        // U+FE0E asks for text style; wide CJK is not emoji.
        assert!(!color(&set.pick(FaceKind::Regular, "⚡\u{FE0E}", true)));
        assert!(!color(&set.pick(FaceKind::Regular, "中", true)));
    }

    #[test]
    fn emoji_sequences_shape_into_one_glyph() {
        let set = FontSet::embedded();
        for seq in [
            "👨\u{200D}👩\u{200D}👧",                                   // ZWJ family
            "❤\u{FE0F}\u{200D}🔥", // ZWJ with a variation selector
            "🇧🇷",                  // flag: two regional indicators
            "👍🏽",                  // skin tone
            "1\u{FE0F}\u{20E3}",   // keycap
            "🏴\u{E0067}\u{E0062}\u{E0073}\u{E0063}\u{E0074}\u{E007F}", // tag flag
        ] {
            let shaped = set
                .shape_sequence(seq)
                .unwrap_or_else(|| panic!("{seq:?} not combined"));
            assert!(shaped.tier.color_face(shaped.glyph).is_some(), "{seq:?}");
        }
        // Different flags are different glyphs.
        let flag = |s| set.shape_sequence(s).unwrap().glyph;
        assert_ne!(flag("🇧🇷"), flag("🇺🇸"));
        // Not sequences: single characters, text, an accent the emoji font lacks.
        for text in ["😀", "ab", "e\u{301}", "✓\u{FE0F}"] {
            assert!(set.shape_sequence(text).is_none(), "{text:?}");
        }
    }

    #[test]
    fn pick_drops_characters_the_font_lacks_but_keeps_tofu() {
        let set = FontSet::embedded();
        // A variation selector the face lacks is skipped, not drawn as a box.
        let pick = set.pick(FaceKind::Regular, "✓\u{FE0F}", false);
        assert_eq!(tier(&set, &pick, false), None);
        assert_eq!(pick.text, "✓");
        // Nothing has it: the face's .notdef box marks the gap.
        let pick = set.pick(FaceKind::Regular, "中", true);
        assert_eq!(tier(&set, &pick, true), None);
        assert_eq!(pick.text, "中");
    }

    #[test]
    fn fallbacks_are_fitted_to_the_regular_cell_and_baseline() {
        use ab_glyph::ScaleFont;
        // Embedded set, and a user --font with other metrics.
        let (variable, _) =
            FontSet::resolve_bytes(files(Some(VARIABLE_FIXTURE.to_vec()), None, None, None))
                .unwrap();
        let (dejavu, _) =
            FontSet::resolve_bytes(files(Some(FALLBACKS[0].to_vec()), None, None, None)).unwrap();
        for set in [FontSet::embedded(), variable, dejavu] {
            let regular = set.regular().font.as_scaled(28.0);
            let cell = regular.h_advance(regular.glyph_id('M'));
            for t in &set.fallbacks.tiers {
                for (cells, font) in [(1.0, &t.fonts[0]), (2.0, &t.fonts[1])] {
                    let fb = font.as_scaled(28.0);
                    assert!((fb.ascent() - regular.ascent()).abs() < 1e-3);
                    assert!((fb.descent() - regular.descent()).abs() < 1e-3);
                    for c in ['◐', '⠋', '⟳', '🔥'] {
                        if has_glyph(font, c) && t.color.is_none() {
                            let adv = fb.h_advance(fb.glyph_id(c));
                            assert!((adv - cell * cells).abs() < 1e-3, "{c}: {adv}");
                            // Ink stays inside the cell(s).
                            let g = fb
                                .glyph_id(c)
                                .with_scale_and_position(28.0, ab_glyph::point(0.0, 0.0));
                            let b = fb.outline_glyph(g).unwrap().px_bounds();
                            assert!(b.min.x >= -1.0 && b.max.x <= cell * cells + 1.0, "{c}");
                        }
                    }
                }
            }
        }
    }
}

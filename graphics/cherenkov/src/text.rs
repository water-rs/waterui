//! Shaped text lowering: turns shaper-produced lines of glyph runs and
//! horizontal decorations into the engine's glyph runs and rectangle fills.
//!
//! Shaping stays outside the engine. Callers build a [`TextLayout`] through
//! [`TextLayout::builder`] — feeding registered [`Font`] handles, positioned
//! [`Glyph`]s, synthetic oblique/bold parameters ([`TextSynthesis`]), and
//! underline/strikethrough spans ([`TextDecoration`]) line by line.
//! [`draw_text`] then records those primitives at an origin through any
//! [`Draw`], so text reaches both backends through the same glyph-run path as
//! [`Draw::glyphs`](crate::Draw::glyphs).

use std::sync::Arc;

use kurbo::{Affine, Cap, Join, Point, Rect, Stroke};
use rustc_hash::FxHashMap;

use crate::glyph::{FontId, Glyph, GlyphRun, GlyphStyle};
use crate::paint::Paint;
use crate::resource::Font;
use crate::{DisplayList, Draw, Fixed, Group, Picture, ResourceId, TextLayoutId};

/// Synthetic style adjustments when no native face or variation axis provides
/// the requested slant or weight.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TextSynthesis {
    /// Synthetic oblique lean angle in degrees (`None` when none).
    pub skew: Option<f32>,
    /// Whether to synthetically embolden the run with a fill-and-stroke pair.
    pub embolden: bool,
}

/// One shaped glyph run ready to lower into a [`TextLayout`].
#[derive(Clone, Debug)]
pub struct TextRun {
    /// The registered engine font this run draws with.
    pub font: Font,
    /// Size in layout units per em.
    pub size: f32,
    /// Normalized variation coordinates, in `F2Dot14`.
    pub coords: Arc<[i16]>,
    /// Positioned glyphs in layout coordinates.
    pub glyphs: Arc<[Glyph]>,
    /// Synthetic oblique and bold parameters for this run.
    pub synthesis: TextSynthesis,
    /// Fill paint for this run.
    pub paint: Paint,
}

/// One horizontal text decoration span (underline or strikethrough) across a
/// run, in layout coordinates.
#[derive(Clone, Debug, PartialEq)]
pub struct TextDecoration {
    /// Horizontal start of the decoration span.
    pub start: f32,
    /// Horizontal end of the decoration span.
    pub end: f32,
    /// Top edge of the decoration bar.
    pub top: f32,
    /// Vertical thickness of the decoration bar.
    pub thickness: f32,
    /// Fill paint for the decoration bar.
    pub paint: Paint,
}

/// A lowered text layout, ready to record with [`draw_text`] or register with
/// [`Engine::text_layout`](crate::Engine::text_layout).
///
/// Built line by line through [`TextLayout::builder`]. The layout lowers to:
/// - one [`GlyphRun`] per shaped glyph run, filled with the run's paint; a
///   synthetic oblique ([`TextSynthesis::skew`]) becomes each glyph's
///   transform;
/// - for a run with [`TextSynthesis::embolden`] set, the same run filled and
///   then stroked with a mitred outline 1/24 of the em wide at 9 px and below,
///   1/32 at 36 px and above and linear in between, so each outline grows by
///   half that width on every side. Unless the brush is an opaque colour, the
///   pair draws in an isolated group, so a translucent or patterned brush
///   covers the overlap once;
/// - one rectangle fill per underline and strikethrough span. Decorations that
///   continue across adjacent runs of a line with the same paint and geometry
///   are merged into one rectangle.
///
/// Each line draws its underlines, then its glyph runs, then its
/// strikethroughs.
#[derive(Debug)]
pub struct TextLayout {
    commands: Vec<TextCommand>,
    /// The colour of the paragraph's unstyled runs: what a
    /// [`Command::Text`](crate::Command::Text) paint replaces.
    default: Option<Paint>,
    /// Keeps every font the commands name registered.
    fonts: Vec<Font>,
}

/// Builds a [`TextLayout`] line by line from shaped glyph runs and
/// decorations, keeping every referenced [`Font`] alive and merging contiguous
/// decorations along each line.
#[derive(Debug, Default)]
pub struct TextLayoutBuilder {
    commands: Vec<TextCommand>,
    default: Option<Paint>,
    fonts: Vec<Font>,
}

impl TextLayoutBuilder {
    /// Creates an empty builder.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            commands: Vec::new(),
            default: None,
            fonts: Vec::new(),
        }
    }

    /// Lowers one line of shaped runs and decorations.
    ///
    /// Within each line, underlines draw first, then glyph runs in order, then
    /// strikethroughs. Contiguous decorations with the same geometry and paint
    /// merge into one rectangle.
    pub fn line(&mut self, build: impl FnOnce(&mut TextLineBuilder<'_>)) -> &mut Self {
        let mut line = TextLineBuilder {
            fonts: &mut self.fonts,
            underlines: Vec::new(),
            glyphs: Vec::new(),
            strikethroughs: Vec::new(),
        };
        build(&mut line);
        line.finish_into(&mut self.commands);
        self
    }

    /// Fallible variant of [`Self::line`].
    ///
    /// # Errors
    /// Any error `build` returns.
    pub fn try_line<E>(
        &mut self,
        build: impl FnOnce(&mut TextLineBuilder<'_>) -> Result<(), E>,
    ) -> Result<&mut Self, E> {
        let mut line = TextLineBuilder {
            fonts: &mut self.fonts,
            underlines: Vec::new(),
            glyphs: Vec::new(),
            strikethroughs: Vec::new(),
        };
        build(&mut line)?;
        line.finish_into(&mut self.commands);
        Ok(self)
    }

    /// Names the colour of the paragraph's unstyled runs: the colour a
    /// [`Command::Text`](crate::Command::Text) paint replaces. Runs styled
    /// with another colour keep theirs.
    pub fn default_paint(&mut self, paint: Paint) -> &mut Self {
        self.default = Some(paint);
        self
    }

    /// Finishes building the [`TextLayout`].
    #[must_use]
    pub fn build(self) -> TextLayout {
        TextLayout {
            commands: self.commands,
            default: self.default,
            fonts: self.fonts,
        }
    }
}

/// Collects one line's glyph runs, underlines and strikethroughs inside
/// [`TextLayoutBuilder::line`] or [`TextLayoutBuilder::try_line`].
#[derive(Debug)]
pub struct TextLineBuilder<'a> {
    fonts: &'a mut Vec<Font>,
    underlines: Vec<Stripe>,
    glyphs: Vec<TextCommand>,
    strikethroughs: Vec<Stripe>,
}

impl TextLineBuilder<'_> {
    /// Adds a shaped glyph run to the line, lowering synthetic oblique and
    /// bold parameters and retaining the run's [`Font`].
    pub fn glyph_run(&mut self, run: TextRun) -> &mut Self {
        let font_id = run.font.id();
        if !self.fonts.iter().any(|existing| existing.id() == font_id) {
            self.fonts.push(run.font);
        }
        self.glyphs.push(lower_run(
            font_id,
            run.size,
            run.coords,
            run.glyphs,
            run.synthesis,
            run.paint,
        ));
        self
    }

    /// Adds an underline span to the line, merging with the previous underline
    /// when contiguous with the same geometry and paint.
    pub fn underline(&mut self, decoration: TextDecoration) -> &mut Self {
        stripe(&mut self.underlines, decoration);
        self
    }

    /// Adds a strikethrough span to the line, merging with the previous
    /// strikethrough when contiguous with the same geometry and paint.
    pub fn strikethrough(&mut self, decoration: TextDecoration) -> &mut Self {
        stripe(&mut self.strikethroughs, decoration);
        self
    }

    fn finish_into(mut self, commands: &mut Vec<TextCommand>) {
        commands.extend(self.underlines.into_iter().map(Stripe::into_command));
        commands.append(&mut self.glyphs);
        commands.extend(self.strikethroughs.into_iter().map(Stripe::into_command));
    }
}

/// One lowered primitive, in layout coordinates.
#[derive(Clone, Debug)]
pub enum TextCommand {
    /// A glyph run and its paint.
    Glyphs(GlyphRun, Paint),
    /// A synthetic bold: the filled run, the stroke that widens it, and
    /// their paint.
    Bold(GlyphRun, Stroke, Paint),
    /// A decoration rectangle and its paint.
    Fill(Rect, Paint),
}

/// A decoration rectangle still open for extension along its line, in
/// the layout's f32 coordinates so contiguity and geometry compare
/// exactly.
#[derive(Debug)]
struct Stripe {
    start: f32,
    end: f32,
    top: f32,
    size: f32,
    paint: Paint,
}

impl Stripe {
    fn into_command(self) -> TextCommand {
        TextCommand::Fill(
            Rect::new(
                f64::from(self.start),
                f64::from(self.top),
                f64::from(self.end),
                f64::from(self.top) + f64::from(self.size),
            ),
            self.paint,
        )
    }
}

impl TextLayout {
    /// Starts building a lowered text layout line by line.
    #[must_use]
    pub const fn builder() -> TextLayoutBuilder {
        TextLayoutBuilder::new()
    }

    /// Names the colour of the paragraph's unstyled runs: the colour a
    /// [`Command::Text`](crate::Command::Text) paint replaces. Runs the
    /// text styled with another colour keep theirs.
    #[must_use]
    pub fn with_default_paint(mut self, paint: Paint) -> Self {
        self.default = Some(paint);
        self
    }

    /// Fills `rects` beneath the text, each in its paint: the backgrounds
    /// of styled spans, which a paragraph's runs do not carry.
    #[must_use]
    pub fn with_underlay(mut self, rects: impl IntoIterator<Item = (Rect, Paint)>) -> Self {
        let under = rects
            .into_iter()
            .map(|(rect, paint)| TextCommand::Fill(rect, paint));
        self.commands.splice(0..0, under);
        self
    }

    /// A layout of `commands` drawing with `fonts`, for engine tests that
    /// have no shaped paragraph.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(crate) const fn from_commands(commands: Vec<TextCommand>, fonts: Vec<Font>) -> Self {
        Self {
            commands,
            default: None,
            fonts,
        }
    }

    /// The registered fonts the commands draw with, held for as long as
    /// the layout lives.
    pub(crate) fn into_parts(self) -> (Vec<TextCommand>, Option<Paint>, Vec<Font>) {
        (self.commands, self.default, self.fonts)
    }

    /// The lowered primitives in layout coordinates, in draw order.
    pub(crate) fn commands(&self) -> &[TextCommand] {
        &self.commands
    }
}

/// The stroke width that draws a synthetic bold at `size` units per em:
/// 1/24 of the em at 9 and below, 1/32 at 36 and above, and linear in
/// between, so small text thickens relatively more.
fn embolden_width(size: f32) -> f64 {
    let size = f64::from(size);
    let t = ((size - 9.0) / 27.0).clamp(0.0, 1.0);
    size * t.mul_add(1.0 / 32.0 - 1.0 / 24.0, 1.0 / 24.0)
}

/// Lowers one shaped run's glyphs in layout coordinates, applying synthetic
/// oblique and bold synthesis.
fn lower_run(
    font: FontId,
    size: f32,
    coords: Arc<[i16]>,
    glyphs: Arc<[Glyph]>,
    synthesis: TextSynthesis,
    paint: Paint,
) -> TextCommand {
    // A synthetic oblique leans the glyph's top forward: `x' = x − y·tan θ`
    // in the glyph's y-down space, about its origin.
    let glyphs = if let Some(degrees) = synthesis.skew {
        let skew = Affine::skew(-libm::tan(f64::from(degrees).to_radians()), 0.0);
        glyphs
            .iter()
            .map(|glyph| Glyph {
                transform: Some(glyph.transform.map_or(skew, |existing| existing * skew)),
                ..*glyph
            })
            .collect()
    } else {
        glyphs
    };
    let run = GlyphRun {
        font,
        size,
        coords,
        glyphs,
        style: GlyphStyle::Fill,
    };
    if synthesis.embolden {
        let stroke = Stroke::new(embolden_width(size))
            .with_join(Join::Miter)
            .with_caps(Cap::Butt);
        TextCommand::Bold(run, stroke, paint)
    } else {
        TextCommand::Glyphs(run, paint)
    }
}

/// Adds `decoration` to `stripes`, extending the last stripe when it ends
/// where the new span starts with the same paint and geometry.
fn stripe(stripes: &mut Vec<Stripe>, decoration: TextDecoration) {
    if let Some(last) = stripes.last_mut()
        && contiguous(last, decoration.start, decoration.top, decoration.thickness)
        && last.paint == decoration.paint
    {
        last.end = decoration.end;
        return;
    }
    stripes.push(Stripe {
        start: decoration.start,
        end: decoration.end,
        top: decoration.top,
        size: decoration.thickness,
        paint: decoration.paint,
    });
}

/// Whether a stripe starting at `start` with `top` and `size` continues
/// `last`: shapers accumulate run offsets in f32, so a run that follows
/// another starts exactly where it ends.
#[expect(
    clippy::float_cmp,
    reason = "contiguity is exact: shapers add each run's advance to the previous offset"
)]
fn contiguous(last: &Stripe, start: f32, top: f32, size: f32) -> bool {
    last.end == start && last.top == top && last.size == size
}

/// Records `layout`'s lowered primitives into `draw` with the layout's
/// top-left at `origin`.
///
/// The primitives are the [`Draw::glyphs`], [`Draw::fill`] and
/// [`Draw::group`] commands [`TextLayout`] lowers to, recorded as
/// constants — a layout is not a signal, so nothing subscribes, and a new
/// layout is a new recording.
pub fn draw_text<D>(draw: &mut D, layout: &TextLayout, origin: Point)
where
    D: Draw,
    D::Value<GlyphRun>: From<Fixed<GlyphRun>>,
    D::Value<Paint>: From<Fixed<Paint>>,
    D::Value<Rect>: From<Fixed<Rect>>,
    D::Value<Group>: From<Fixed<Group>>,
{
    draw_commands(draw, layout.commands(), origin, None);
}

/// Records lowered text `commands` at `origin`. With `replace`, a command
/// painted with the first paint is painted with the second instead.
fn draw_commands<D>(
    draw: &mut D,
    commands: &[TextCommand],
    origin: Point,
    replace: Option<(&Paint, &Paint)>,
) where
    D: Draw,
    // The lowered primitives are constants: `Fixed` moves them into the
    // commands without a signal snapshot.
    D::Value<GlyphRun>: From<Fixed<GlyphRun>>,
    D::Value<Paint>: From<Fixed<Paint>>,
    D::Value<Rect>: From<Fixed<Rect>>,
    D::Value<Group>: From<Fixed<Group>>,
{
    let painted = |paint: &Paint| match replace {
        Some((default, with)) if paint == default => with.clone(),
        _ => paint.clone(),
    };
    for command in commands {
        match command {
            TextCommand::Glyphs(run, paint) => {
                let paint = &painted(paint);
                draw.glyphs(Fixed(place_run(run, origin)), Fixed(paint.clone()));
            }
            TextCommand::Bold(run, stroke, paint) => {
                let paint = &painted(paint);
                let fill = place_run(run, origin);
                let outline = GlyphRun {
                    style: GlyphStyle::Stroke(stroke.clone()),
                    ..fill.clone()
                };
                // With one opaque colour, the fill and then the stroke
                // composite to exactly what the isolated pair does; any
                // other paint would blend twice where the two overlap.
                if matches!(paint, Paint::Solid(color) if color.components[3] >= 1.0) {
                    draw.glyphs(Fixed(fill), Fixed(paint.clone()));
                    draw.glyphs(Fixed(outline), Fixed(paint.clone()));
                } else {
                    draw.group(Fixed(Group::new()), |draw| {
                        draw.glyphs(Fixed(fill), Fixed(paint.clone()));
                        draw.glyphs(Fixed(outline), Fixed(paint.clone()));
                    });
                }
            }
            TextCommand::Fill(rect, paint) => {
                draw.fill(Fixed(*rect + origin.to_vec2()), Fixed(painted(paint)));
            }
        }
    }
}

/// `run` moved by `origin`: glyph positions add in f64 and round once to
/// the run's f32.
#[expect(
    clippy::cast_possible_truncation,
    reason = "glyph positions are f32 by contract; the sum rounds once"
)]
pub fn place_run(run: &GlyphRun, origin: Point) -> GlyphRun {
    GlyphRun {
        font: run.font,
        size: run.size,
        coords: Arc::clone(&run.coords),
        glyphs: run
            .glyphs
            .iter()
            .map(|glyph| Glyph {
                id: glyph.id,
                x: (f64::from(glyph.x) + origin.x) as f32,
                y: (f64::from(glyph.y) + origin.y) as f32,
                transform: glyph.transform,
            })
            .collect(),
        style: run.style.clone(),
    }
}

/// One registered text layout on the render side.
#[derive(Debug)]
struct TextEntry {
    commands: Arc<[TextCommand]>,
    default: Option<Paint>,
    fonts: Box<[FontId]>,
    /// The layout recorded as drawn, for a `Command::Text` that keeps its
    /// colours.
    plain: Picture,
}

/// The text layouts a renderer holds, by the id their registration was
/// given. Lowering expands a [`Command::Text`](crate::Command::Text) into
/// the layout's glyph-run commands the way it expands a
/// [`Command::Picture`](crate::Command::Picture).
#[derive(Debug, Default)]
pub struct TextLayouts {
    entries: FxHashMap<TextLayoutId, TextEntry>,
}

/// What registering a text layout sends the render thread.
#[derive(Debug)]
pub struct TextLayoutData {
    commands: Arc<[TextCommand]>,
    default: Option<Paint>,
    fonts: Box<[FontId]>,
}

impl TextLayoutData {
    pub(crate) fn new(commands: Vec<TextCommand>, default: Option<Paint>, fonts: &[Font]) -> Self {
        Self {
            commands: commands.into(),
            default,
            fonts: fonts.iter().map(Font::id).collect(),
        }
    }
}

impl TextLayouts {
    /// Registers `data` as layout `id`.
    pub fn add(&mut self, id: TextLayoutId, data: TextLayoutData) {
        let TextLayoutData {
            commands,
            default,
            fonts,
        } = data;
        let plain = Picture::record(|c| draw_commands(c, &commands, Point::ZERO, None));
        self.entries.insert(
            id,
            TextEntry {
                commands,
                default,
                fonts,
                plain,
            },
        );
    }

    /// Unregisters layout `id`.
    ///
    /// # Panics
    /// When `id` is not registered.
    pub fn remove(&mut self, id: TextLayoutId) {
        assert!(
            self.entries.remove(&id).is_some(),
            "removal of unregistered text layout {}",
            id.raw()
        );
    }

    /// The glyph-run expansion of layout `id`, in layout coordinates. With
    /// `paint`, the runs drawn in the layout's default colour draw with it.
    ///
    /// # Panics
    /// When `id` is not registered: content names only layouts it holds.
    #[must_use]
    pub fn expand(&self, id: TextLayoutId, paint: Option<&Paint>) -> Picture {
        let entry = self.entries.get(&id).unwrap_or_else(|| {
            panic!(
                "text layout {} is drawn but not registered: a recording names only what it holds",
                id.raw()
            )
        });
        match (paint, &entry.default) {
            (Some(with), Some(default)) => Picture::record(|c| {
                draw_commands(c, &entry.commands, Point::ZERO, Some((default, with)));
            }),
            _ => entry.plain.clone(),
        }
    }

    /// Whether `list` samples `resource`, looking through its text commands
    /// to the fonts their layouts draw with.
    #[must_use]
    pub fn samples(&self, list: &DisplayList, resource: ResourceId) -> bool {
        list.references(resource)
            || match resource {
                ResourceId::Font(font) => self.entries.iter().any(|(id, entry)| {
                    entry.fonts.contains(&font) && list.references(ResourceId::TextLayout(*id))
                }),
                _ => false,
            }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::sync::Arc;

    use kurbo::{Affine, Point, Rect};

    use super::{
        TextCommand, TextDecoration, TextLayout, TextLayouts, TextRun, TextSynthesis, draw_text,
    };
    use crate::display_list::Command;
    use crate::glyph::{FontId, Glyph, GlyphStyle};
    use crate::paint::Paint;
    use crate::resource::Font;
    use crate::shape::ShapeData;
    use crate::{Draw, Fixed, Group, Picture, ResourceId, TextLayoutId, WorkingColor};

    const INK: Paint = Paint::Solid(WorkingColor::new([0.1, 0.2, 0.3, 1.0]));
    const RED: Paint = Paint::Solid(WorkingColor::new([1.0, 0.0, 0.0, 1.0]));
    const BLUE: Paint = Paint::Solid(WorkingColor::new([0.0, 0.0, 1.0, 1.0]));

    /// Glyph ids and positions.
    type Placed = Vec<(u32, f32, f32)>;

    fn test_font(id: u64) -> Font {
        Font::new(FontId::new(id), || {})
    }

    fn glyphs(items: &[(u32, f32, f32)]) -> Arc<[Glyph]> {
        items
            .iter()
            .map(|&(id, x, y)| Glyph {
                id,
                x,
                y,
                transform: None,
            })
            .collect()
    }

    fn run(
        font: &Font,
        items: &[(u32, f32, f32)],
        paint: Paint,
        synthesis: TextSynthesis,
    ) -> TextRun {
        TextRun {
            font: font.clone(),
            size: 20.0,
            coords: Arc::from([]),
            glyphs: glyphs(items),
            synthesis,
            paint,
        }
    }

    fn fills(text: &TextLayout) -> Vec<(Rect, Paint)> {
        text.commands()
            .iter()
            .filter_map(|command| match command {
                TextCommand::Fill(rect, paint) => Some((*rect, paint.clone())),
                TextCommand::Glyphs(..) | TextCommand::Bold(..) => None,
            })
            .collect()
    }

    #[test]
    fn a_layout_lowers_to_its_runs_and_decorations_in_line_order() {
        let font = test_font(7);
        let baseline = 18.0_f32;
        let first = [(10, 0.0, baseline), (11, 12.0, baseline)];
        let second = [(20, 24.0, baseline), (21, 36.0, baseline)];
        let third = [(30, 48.0, baseline), (31, 60.0, baseline)];

        let mut builder = TextLayout::builder();
        builder.line(|line| {
            line.glyph_run(run(&font, &first, INK, TextSynthesis::default()));
            line.glyph_run(run(&font, &second, RED, TextSynthesis::default()));
            line.underline(TextDecoration {
                start: 24.0,
                end: 48.0,
                top: baseline + 2.0,
                thickness: 1.5,
                paint: RED,
            });
            line.glyph_run(run(&font, &third, INK, TextSynthesis::default()));
            line.strikethrough(TextDecoration {
                start: 48.0,
                end: 72.0,
                top: baseline - 6.0,
                thickness: 1.5,
                paint: BLUE,
            });
        });
        let lowered = builder.build();

        let commands = lowered.commands();
        assert!(
            matches!(commands.first(), Some(TextCommand::Fill(..))),
            "the underline draws first"
        );
        assert!(
            matches!(commands.last(), Some(TextCommand::Fill(..))),
            "the strikethrough draws last"
        );

        let expected: Vec<(Placed, Paint)> = vec![
            (first.to_vec(), INK),
            (second.to_vec(), RED),
            (third.to_vec(), INK),
        ];
        let runs: Vec<(Placed, Paint)> = commands
            .iter()
            .filter_map(|command| match command {
                TextCommand::Glyphs(run, paint) => {
                    assert_eq!(run.font, FontId::new(7));
                    assert!(run.glyphs.iter().all(|g| g.transform.is_none()));
                    Some((
                        run.glyphs.iter().map(|g| (g.id, g.x, g.y)).collect(),
                        paint.clone(),
                    ))
                }
                TextCommand::Fill(..) => None,
                TextCommand::Bold(..) => panic!("no run is emboldened"),
            })
            .collect();
        assert_eq!(
            runs, expected,
            "each shaped run is one glyph run with its brush"
        );

        let fills = fills(&lowered);
        assert_eq!(fills.len(), 2);
        let (underline, paint) = &fills[0];
        assert_eq!(*paint, RED);
        assert!(
            underline.y0 > f64::from(baseline),
            "the underline sits below the baseline"
        );
        let (strikethrough, paint) = &fills[1];
        assert_eq!(*paint, BLUE);
        assert!(
            strikethrough.y1 < f64::from(baseline) && strikethrough.y0 > f64::from(baseline) - 20.0,
            "the strikethrough crosses the lowercase letters: {strikethrough:?}"
        );
        assert!(
            underline.x1 <= strikethrough.x0,
            "each decoration spans its own range"
        );

        let (_, _, held_fonts) = lowered.into_parts();
        assert_eq!(held_fonts.len(), 1, "one font, retained once");
        assert_eq!(held_fonts[0].id(), FontId::new(7));
    }

    #[test]
    fn a_decoration_continuing_across_runs_is_one_rectangle() {
        let font = test_font(7);
        let mut merged_builder = TextLayout::builder();
        merged_builder.line(|line| {
            line.glyph_run(run(&font, &[(1, 0.0, 16.0)], RED, TextSynthesis::default()));
            line.underline(TextDecoration {
                start: 0.0,
                end: 18.25,
                top: 18.0,
                thickness: 1.5,
                paint: INK,
            });
            line.glyph_run(run(
                &font,
                &[(2, 18.25, 16.0)],
                BLUE,
                TextSynthesis::default(),
            ));
            line.underline(TextDecoration {
                start: 18.25,
                end: 36.5,
                top: 18.0,
                thickness: 1.5,
                paint: INK,
            });
        });
        let merged = merged_builder.build();
        let runs = merged
            .commands()
            .iter()
            .filter(|command| matches!(command, TextCommand::Glyphs(..)))
            .count();
        assert_eq!(runs, 2, "the brush change splits the glyphs");
        assert_eq!(fills(&merged).len(), 1, "the shared underline does not");
        assert_eq!(fills(&merged)[0].0, Rect::new(0.0, 18.0, 36.5, 19.5));

        let mut split_builder = TextLayout::builder();
        split_builder.line(|line| {
            line.glyph_run(run(&font, &[(1, 0.0, 16.0)], INK, TextSynthesis::default()));
            line.underline(TextDecoration {
                start: 0.0,
                end: 18.25,
                top: 18.0,
                thickness: 1.5,
                paint: RED,
            });
            line.glyph_run(run(
                &font,
                &[(2, 18.25, 16.0)],
                INK,
                TextSynthesis::default(),
            ));
            line.underline(TextDecoration {
                start: 18.25,
                end: 36.5,
                top: 18.0,
                thickness: 1.5,
                paint: BLUE,
            });
        });
        let split = split_builder.build();
        let fills = fills(&split);
        assert_eq!(fills.len(), 2, "a brush change splits the underline");
        assert_eq!(
            fills[0].0.x1.to_bits(),
            fills[1].0.x0.to_bits(),
            "the halves abut"
        );
    }

    #[test]
    fn a_synthetic_oblique_leans_each_glyph_about_its_origin() {
        let font = test_font(7);
        let mut builder = TextLayout::builder();
        builder.line(|line| {
            line.glyph_run(run(
                &font,
                &[(1, 0.0, 16.0), (2, 10.0, 16.0)],
                INK,
                TextSynthesis {
                    skew: Some(14.0),
                    embolden: false,
                },
            ));
        });
        let lowered = builder.build();
        let Some(TextCommand::Glyphs(run, _)) = lowered.commands().first() else {
            panic!("one glyph run");
        };
        let lean = Affine::skew(-libm::tan(14_f64.to_radians()), 0.0);
        assert!(run.glyphs.iter().all(|g| g.transform == Some(lean)));
        // The top of an em leans forward, right of the glyph origin.
        assert!((lean * Point::new(0.0, -10.0)).x > 0.0);
    }

    #[test]
    fn a_synthetic_bold_fills_then_strokes_and_isolates_a_translucent_brush() {
        const GLASS: Paint = Paint::Solid(WorkingColor::new([0.0, 0.0, 1.0, 0.5]));
        let font = test_font(7);

        let mut unemboldened_builder = TextLayout::builder();
        unemboldened_builder.line(|line| {
            line.glyph_run(run(&font, &[(1, 0.0, 16.0)], INK, TextSynthesis::default()));
            line.glyph_run(run(
                &font,
                &[(2, 12.0, 16.0)],
                GLASS,
                TextSynthesis::default(),
            ));
        });
        let axis = unemboldened_builder.build();
        assert!(
            axis.commands()
                .iter()
                .all(|command| matches!(command, TextCommand::Glyphs(..))),
            "a non-emboldened run lowers to filled glyphs"
        );

        let mut emboldened_builder = TextLayout::builder();
        let embolden = TextSynthesis {
            skew: None,
            embolden: true,
        };
        emboldened_builder.line(|line| {
            line.glyph_run(run(&font, &[(1, 0.0, 16.0)], INK, embolden));
            line.glyph_run(run(&font, &[(2, 12.0, 16.0)], GLASS, embolden));
        });
        let lowered = emboldened_builder.build();
        let [
            TextCommand::Bold(ink, stroke, ink_paint),
            TextCommand::Bold(glass, _, glass_paint),
        ] = lowered.commands()
        else {
            panic!("two emboldened runs: {:?}", lowered.commands());
        };
        assert_eq!((ink_paint, glass_paint), (&INK, &GLASS));
        let t = 11.0 / 27.0;
        let width = 20.0 * f64::mul_add(t, 1.0 / 32.0 - 1.0 / 24.0, 1.0 / 24.0);
        assert!((stroke.width - width).abs() < 1e-12, "{}", stroke.width);
        assert_eq!(stroke.join, kurbo::Join::Miter);
        assert_eq!(ink.style, GlyphStyle::Fill);

        let picture = Picture::record(|c| draw_text(c, &lowered, Point::ZERO));
        let recorded = picture.display_list().commands();
        let run = |command: &Command| match command {
            Command::Glyphs { run, paint } => {
                (run.glyphs.clone(), run.style.clone(), paint.clone())
            }
            other => panic!("expected glyphs, got {other:?}"),
        };
        assert_eq!(recorded.len(), 6, "{recorded:?}");
        let filled = GlyphStyle::Fill;
        let stroked = GlyphStyle::Stroke(stroke.clone());
        assert_eq!(run(&recorded[0]), (ink.glyphs.clone(), filled.clone(), INK));
        assert_eq!(
            run(&recorded[1]),
            (ink.glyphs.clone(), stroked.clone(), INK)
        );
        assert!(
            matches!(&recorded[2], Command::BeginGroup { group, end: 5 } if *group == Group::new()),
            "the translucent pair is isolated: {:?}",
            recorded[2]
        );
        assert_eq!(run(&recorded[3]), (glass.glyphs.clone(), filled, GLASS));
        assert_eq!(run(&recorded[4]), (glass.glyphs.clone(), stroked, GLASS));
        assert_eq!(recorded[5], Command::End);
    }

    #[test]
    fn text_records_its_primitives_at_the_origin() {
        let font = test_font(7);
        let mut builder = TextLayout::builder();
        builder.line(|line| {
            line.glyph_run(run(
                &font,
                &[(1, 3.25, 16.5), (2, 14.75, 16.5)],
                INK,
                TextSynthesis::default(),
            ));
            line.underline(TextDecoration {
                start: 3.25,
                end: 25.0,
                top: 18.5,
                thickness: 1.25,
                paint: INK,
            });
        });
        let lowered = builder.build();
        let origin = Point::new(12.5, 40.25);
        let picture = Picture::record(|c| draw_text(c, &lowered, origin));
        let recorded = picture.display_list().commands();
        assert_eq!(recorded.len(), lowered.commands().len());
        for (command, lowered) in recorded.iter().zip(lowered.commands()) {
            match (command, lowered) {
                (Command::Glyphs { run, paint }, TextCommand::Glyphs(source, expected)) => {
                    assert_eq!(paint, expected);
                    for (glyph, source) in run.glyphs.iter().zip(source.glyphs.iter()) {
                        assert_eq!(glyph.id, source.id);
                        assert_eq!(glyph.x.to_bits(), (source.x + 12.5).to_bits());
                        assert_eq!(glyph.y.to_bits(), (source.y + 40.25).to_bits());
                    }
                }
                (
                    Command::Fill {
                        shape: ShapeData::Rect(rect),
                        paint,
                    },
                    TextCommand::Fill(source, expected),
                ) => {
                    assert_eq!(paint, expected);
                    assert_eq!(*rect, *source + origin.to_vec2());
                }
                other => panic!("mismatched command {other:?}"),
            }
        }
    }

    fn registered(paints: &[Paint]) -> super::TextLayoutData {
        let font = test_font(7);
        let mut builder = TextLayout::builder();
        builder.line(|line| {
            for (index, paint) in paints.iter().enumerate() {
                #[expect(clippy::cast_precision_loss, reason = "test indices are tiny integers")]
                let x = index as f32 * 10.0;
                line.glyph_run(run(
                    &font,
                    &[(u32::try_from(index + 1).expect("small"), x, 16.0)],
                    paint.clone(),
                    TextSynthesis::default(),
                ));
            }
        });
        let (commands, default, fonts) = builder.build().with_default_paint(INK).into_parts();
        super::TextLayoutData::new(commands, default, &fonts)
    }

    fn run_paints(picture: &Picture) -> Vec<Paint> {
        picture
            .display_list()
            .commands()
            .iter()
            .filter_map(|command| match command {
                Command::Glyphs { paint, .. } => Some(paint.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_registered_layout_expands_to_its_runs_and_a_paint_replaces_the_default() {
        let id = TextLayoutId::new(3);
        let mut layouts = TextLayouts::default();
        layouts.add(id, registered(&[INK, BLUE]));

        let plain = layouts.expand(id, None);
        assert_eq!(run_paints(&plain), [INK, BLUE]);

        // The unstyled run takes the override; the run styled with its own
        // colour keeps it.
        let replaced = layouts.expand(id, Some(&RED));
        assert_eq!(run_paints(&replaced), [RED, BLUE]);

        layouts.remove(id);
    }

    #[test]
    fn a_layout_keeps_its_fonts_sampled_while_content_names_it() {
        let id = TextLayoutId::new(1);
        let mut layouts = TextLayouts::default();
        layouts.add(id, registered(&[INK]));
        let font = ResourceId::Font(FontId::new(7));

        let naming = Picture::record(|c| c.text(id, Fixed(Affine::IDENTITY)));
        let unrelated = Picture::record(|c| c.text(TextLayoutId::new(2), Fixed(Affine::IDENTITY)));
        assert!(layouts.samples(naming.display_list(), font));
        assert!(layouts.samples(naming.display_list(), ResourceId::TextLayout(id)));
        assert!(!layouts.samples(unrelated.display_list(), font));
        assert!(!layouts.samples(Picture::record(|_| {}).display_list(), font));
    }

    #[test]
    fn try_line_propagates_errors_without_committing_partial_line() {
        let font = test_font(7);
        let mut builder = TextLayout::builder();
        let err = builder
            .try_line(|line| {
                line.glyph_run(run(&font, &[(1, 0.0, 16.0)], INK, TextSynthesis::default()));
                Err::<(), &str>("font lookup failed")
            })
            .unwrap_err();
        assert_eq!(err, "font lookup failed");
        assert!(builder.build().commands().is_empty());
    }

    #[test]
    #[should_panic(expected = "not registered")]
    fn expanding_an_unregistered_layout_panics() {
        let _ = TextLayouts::default().expand(TextLayoutId::new(9), None);
    }

    #[test]
    #[should_panic(expected = "unregistered text layout")]
    fn removing_an_unregistered_layout_panics() {
        TextLayouts::default().remove(TextLayoutId::new(9));
    }
}

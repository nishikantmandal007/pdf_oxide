//! Lossless glyph records with immutable source identities.
//!
//! Every glyph shown by a page, including glyphs inside Form XObjects, is
//! reported once per execution. Nothing is sorted, merged or deduplicated:
//! two glyphs drawn at the same origin are two records. A glyph is identified
//! by its execution path, not by what it looks like, so the same Form drawn
//! twice yields two distinct identities; `forms` names the shared Form objects.
//!
//! Text state follows ISO 32000-1:2008 §9.3 and §9.4. Fonts whose code
//! boundaries or displacement cannot be established exactly are refused.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use super::geometry::{PageGeometry, Quad};
use super::cmap::{self, CMap};
use super::standard_fonts;
use super::stream::{named_resource, resolve, ContentStream, FormInvocation, PageContent, SurfaceKind};
use super::trace::{
    graphics_state, properties, Clip, CurrentPath, FillRule, MarkedContent, OptionalContent,
    PageTrace, Subpath, TjAdjustment, TraceGlyph, TraceMetadata, TraceSource, TraceSurface, Visibility,
};
use crate::content::{Matrix, Operator, TextElement};
use crate::fonts::FontInfo;
use crate::geometry::Point;
use crate::object::{Object, ObjectRef};
use crate::{Error, PdfDocument, Result};

/// Where a glyph's encoded bytes live.
///
/// `path` lists the operator index of each `Do` from the page stream down to
/// the stream that holds the glyph. `operator` indexes that stream's
/// operators, `string` the show string within the operator (the element index
/// for `TJ`, zero otherwise), and `offset..offset + len` the code bytes within
/// that string.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GlyphId {
    /// Operator index of each invoking `Do`, outermost first.
    pub path: Arc<[usize]>,
    /// Operator index within the stream that holds the glyph.
    pub operator: usize,
    /// Show-string index within the operator: the `TJ` element index, otherwise zero.
    pub string: usize,
    /// Byte offset of the code within the decoded show string.
    pub offset: usize,
    /// Number of bytes in the character code.
    pub len: usize,
}

impl fmt::Display for GlyphId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path: Vec<String> = self.path.iter().map(usize::to_string).collect();
        write!(f, "{}/{}:{}@{}+{}", path.join("."), self.operator, self.string, self.offset, self.len)
    }
}

/// A colour in effect when a glyph was shown.
#[derive(Debug, Clone, PartialEq)]
pub struct Color {
    /// Colour space name as set in the content.
    pub space: String,
    /// Colour components in that space.
    pub components: Vec<f32>,
}

impl Color {
    pub(super) fn initial(space: &str) -> Self {
        let components = match space {
            "DeviceGray" | "CalGray" | "G" => vec![0.0],
            "DeviceRGB" | "CalRGB" | "Lab" | "RGB" => vec![0.0, 0.0, 0.0],
            "DeviceCMYK" | "CMYK" => vec![0.0, 0.0, 0.0, 1.0],
            _ => Vec::new(),
        };
        Self { space: space.to_string(), components }
    }
}

/// One glyph execution.
#[derive(Debug, Clone)]
pub struct GlyphRecord {
    /// Immutable source identity.
    pub id: GlyphId,
    /// Form XObject invoked by each `Do` in `id.path`; glyphs with equal
    /// entries share the same Form bytes.
    pub forms: Arc<[Option<ObjectRef>]>,
    /// Character code.
    pub code: u32,
    /// CID for composite fonts; the code itself for simple fonts.
    pub cid: u32,
    /// Unicode text for the code, U+FFFD when unmapped.
    pub unicode: Arc<str>,
    /// Text matrix `Tm` at the start of this glyph (§9.4.2).
    pub text_matrix: Matrix,
    /// Text line matrix `Tlm` when this glyph was shown.
    pub line_matrix: Matrix,
    /// Font resource name used by `Tf`; `None` when an ExtGState `/Font` set the font.
    pub font_resource: Option<Arc<str>>,
    /// Font object, when indirect.
    pub font_object: Option<ObjectRef>,
    /// Font /BaseFont.
    pub base_font: Arc<str>,
    /// Text font size `Tfs`.
    pub font_size: f32,
    /// Character spacing `Tc`.
    pub character_spacing: f32,
    /// Word spacing `Tw`.
    pub word_spacing: f32,
    /// Horizontal scaling `Th` as a fraction.
    pub horizontal_scaling: f32,
    /// Text rise `Ts`.
    pub rise: f32,
    /// Text rendering mode `Tr`.
    pub render_mode: u8,
    /// Fill colour in effect.
    pub fill: Arc<Color>,
    /// Stroke colour in effect, used by render modes 1, 2, 5 and 6.
    pub stroke: Arc<Color>,
    /// Horizontal displacement `w0` in glyph space units of the em.
    pub width: f32,
    /// Font ascent as a fraction of the em.
    pub ascent: f32,
    /// Font descent as a fraction of the em.
    pub descent: f32,
    /// Text rendering matrix in PDF user space (§9.4.4).
    pub rendering_matrix: Matrix,
    /// Glyph origin in Maya page space.
    pub origin: Point,
    /// Corners in Maya page space: lower-left, lower-right, upper-right, upper-left
    /// in glyph space.
    pub quad: Quad,
    /// Signed displacement of the text pen in PDF user space. Includes applied
    /// character and word spacing. Numeric TJ adjustments are separate events.
    pub advance: Point,
    #[cfg(feature = "python")]
    pub(crate) page_unit: f32,
    /// Vertical em size in Maya page space after every transform.
    pub effective_size: f32,
    /// Whether the glyph intersects the visible page and survives active surface clips.
    pub visible: bool,
}

impl GlyphRecord {
    /// Encoded bytes of the character code.
    pub fn bytes(&self) -> Vec<u8> {
        self.code.to_be_bytes()[4 - self.id.len..].to_vec()
    }
}

/// Fonts parsed for one document generation, shared by every page.
#[derive(Default)]
pub struct FontCache(Mutex<(u64, HashMap<ObjectRef, Arc<Font>>)>);

impl fmt::Debug for FontCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FontCache")
    }
}

/// Execute a page's strict content and return every glyph in execution order.
pub fn page_glyphs(
    document: &PdfDocument,
    generation: u64,
    fonts: &FontCache,
    content: &PageContent,
    geometry: &PageGeometry,
) -> Result<Vec<GlyphRecord>> {
    Ok(walk_page(document, generation, fonts, content, geometry, None)?.0)
}

pub(super) fn page_trace(
    document: &PdfDocument,
    generation: u64,
    fonts: &FontCache,
    content: &PageContent,
    geometry: &PageGeometry,
    page: usize,
) -> Result<PageTrace> {
    let (metadata, containers) = TraceMetadata::read(document, page)?;
    let builder = TraceBuilder {
        metadata,
        page: PageTrace {
            page_geometry: *geometry,
            glyphs: Vec::new(),
            geometry: Vec::new(),
            clips: Vec::new(),
            marked_content: Vec::new(),
            visibility: vec![Visibility::default()],
            surfaces: Vec::new(),
            containers,
        },
    };
    walk_page(document, generation, fonts, content, geometry, Some(builder))?.1
        .map(|builder| builder.page)
        .ok_or_else(|| Error::InvalidOperation("missing page trace".into()))
}

fn walk_page(
    document: &PdfDocument,
    generation: u64,
    fonts: &FontCache,
    content: &PageContent,
    geometry: &PageGeometry,
    trace: Option<TraceBuilder>,
) -> Result<(Vec<GlyphRecord>, Option<TraceBuilder>)> {
    let mut cache = fonts.0.lock().unwrap_or_else(|poisoned| {
        fonts.0.clear_poison();
        let mut cache = poisoned.into_inner();
        cache.1.clear();
        cache
    });
    if cache.0 != generation {
        *cache = (generation, HashMap::new());
    }
    let (left, top, right, bottom) = geometry.rect;
    let page_clip = clip_from_quad([
        Point { x: left, y: top },
        Point { x: right, y: top },
        Point { x: right, y: bottom },
        Point { x: left, y: bottom },
    ]);
    let mut walker = Walker {
        document,
        geometry,
        page_clip,
        fonts: &mut cache.1,
        unicode: HashMap::new(),
        path: Arc::from([]),
        forms: Arc::from([]),
        glyphs: Vec::new(),
        trace,
        marked: None,
        memberships: Vec::new(),
        text_outline: false,
    };
    let state = GraphicsState::default();
    walker.stream(&content.stream, state)?;
    Ok((walker.glyphs, walker.trace))
}

#[derive(Clone)]
struct TextState {
    matrix: Matrix,
    line: Matrix,
    character_spacing: f32,
    word_spacing: f32,
    horizontal_scaling: f32,
    leading: f32,
    rise: f32,
    render_mode: u8,
    font: Option<(Option<Arc<str>>, Option<ObjectRef>, Arc<Font>)>,
    font_size: f32,
}

impl Default for TextState {
    fn default() -> Self {
        Self {
            matrix: Matrix::identity(),
            line: Matrix::identity(),
            character_spacing: 0.0,
            word_spacing: 0.0,
            horizontal_scaling: 1.0,
            leading: 0.0,
            rise: 0.0,
            render_mode: 0,
            font: None,
            font_size: 0.0,
        }
    }
}

#[derive(Clone, Copy)]
enum ClipRect {
    /// Non-empty convex clip quad in Maya page space, oriented counter-clockwise.
    Quad([Point; 4]),
    /// Zero-area clip (empty `/BBox` or singular transform) — hides all glyphs.
    Empty,
}

#[derive(Clone)]
struct GraphicsState {
    ctm: Matrix,
    fill: Arc<Color>,
    stroke: Arc<Color>,
    text: TextState,
    clips: Vec<ClipRect>,
    trace_clip: Option<usize>,
    visibility: usize,
    line_width: f32,
}

impl Default for GraphicsState {
    fn default() -> Self {
        Self {
            ctm: Matrix::identity(),
            fill: Arc::new(Color::initial("DeviceGray")),
            stroke: Arc::new(Color::initial("DeviceGray")),
            text: TextState::default(),
            clips: Vec::new(),
            trace_clip: None,
            visibility: 0,
            line_width: 1.0,
        }
    }
}

/// How a font's codes are split and how wide each glyph is (§9.6.2, §9.7.4).
enum Metrics {
    /// Composite font: codes split and mapped to CIDs by its CMap; `/W` `/DW`,
    /// and `/W2` `/DW2` in vertical mode.
    Composite(Arc<CMap>),
    /// Simple font with `/Widths`; codes outside the range take `/MissingWidth`.
    Widths { first: u32, widths: Vec<f32>, missing: f32 },
    /// Standard-14 font without `/Widths`: Adobe AFM widths by glyph name.
    Standard { font: &'static str, base: &'static str },
    /// Type3 font: `/Widths` and `/FontBBox` in the glyph space `/FontMatrix` maps to text space.
    Type3 { first: u32, widths: Vec<f32>, matrix: Matrix, bbox: Option<[f32; 4]> },
}

impl Font {
    fn vertical(&self) -> bool {
        matches!(&self.metrics, Metrics::Composite(cmap) if cmap.wmode == 1)
    }
}

/// The form of a font's `/ToUnicode` entry.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ToUnicode {
    Absent,
    /// A CMap stream, used exactly as written.
    Stream,
    /// The name `/Identity-H` or `/Identity-V`: not a valid ToUnicode, but
    /// conforming readers (MuPDF, PDFium) read each code as its Unicode value.
    Identity,
}

/// A parsed font and how its codes are measured.
pub struct Font {
    info: Arc<FontInfo>,
    to_unicode: ToUnicode,
    base_font: Arc<str>,
    metrics: Metrics,
}

struct TraceBuilder {
    metadata: TraceMetadata,
    page: PageTrace,
}

impl TraceBuilder {
    fn update_visibility(&mut self, state: &mut GraphicsState, memberships: &[OptionalContent]) {
        let current = &self.page.visibility[state.visibility];
        if current.optional_content != memberships {
            let mut visibility = current.clone();
            visibility.optional_content = memberships.to_vec();
            visibility.default_visible = memberships.iter().all(|oc| oc.default_visible);
            self.set_visibility(state, visibility);
        }
    }

    fn set_visibility(&mut self, state: &mut GraphicsState, visibility: Visibility) {
        if self.page.visibility[state.visibility] != visibility {
            state.visibility = self.page.visibility.len();
            self.page.visibility.push(visibility);
        }
    }
}

struct Walker<'a> {
    document: &'a PdfDocument,
    geometry: &'a PageGeometry,
    page_clip: ClipRect,
    fonts: &'a mut HashMap<ObjectRef, Arc<Font>>,
    /// Keyed by font address, code and code length; each entry holds its font
    /// so the address cannot be reused.
    unicode: HashMap<(usize, u32, usize), (Arc<Font>, Arc<str>)>,
    path: Arc<[usize]>,
    forms: Arc<[Option<ObjectRef>]>,
    glyphs: Vec<GlyphRecord>,
    trace: Option<TraceBuilder>,
    marked: Option<usize>,
    memberships: Vec<OptionalContent>,
    text_outline: bool,
}

impl Walker<'_> {
    fn invoke_surface(&mut self, invocation: &FormInvocation, mut inner: GraphicsState) -> Result<()> {
        let source = TraceSource {
            path: self.path.clone(),
            operator: invocation.operator_index,
            ctm: inner.ctm,
        };
        let child_path: Arc<[usize]> = Arc::from(invocation.child_path(&self.path));
        let memberships = self.memberships.len();
        if let Some(trace) = &mut self.trace {
            if !finite_matrix(inner.ctm) {
                return Err(Error::InvalidPdf("nonfinite surface CTM".into()));
            }
            for optional in &invocation.stream.optional_content {
                self.memberships.push(trace.metadata.optional(self.document, optional)?);
            }
            trace.update_visibility(&mut inner, &self.memberships);
            trace.page.surfaces.push(TraceSurface {
                source: source.clone(),
                path: child_path.clone(),
                object: invocation.object,
                kind: invocation.kind.clone(),
            });
        }
        if let Some(bbox) = invocation.bbox {
            inner.clips.push(clip_from_bbox(&inner.ctm, &self.geometry.user_to_page, bbox));
            if let Some(trace) = &mut self.trace {
                let [x0, y0, x1, y1] = bbox;
                let corners = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
                    .map(|(x, y)| inner.ctm.transform_point(x, y));
                if corners.iter().any(|p| !p.x.is_finite() || !p.y.is_finite()) {
                    return Err(Error::InvalidPdf("nonfinite transformed surface BBox".into()));
                }
                let parent = inner.trace_clip;
                inner.trace_clip = Some(trace.page.clips.len());
                trace.page.clips.push(Clip {
                    parent,
                    source,
                    rule: FillRule::NonZero,
                    path: vec![Subpath::rect(corners)],
                    implicit_bbox: true,
                });
            }
        }
        let outer = (self.path.clone(), self.forms.clone(), self.text_outline, self.marked);
        self.path = child_path;
        self.forms = outer.1.iter().copied().chain([invocation.object]).collect();
        self.text_outline |= matches!(invocation.kind, SurfaceKind::CharProc { .. });
        let result = self.stream(&invocation.stream, inner);
        (self.path, self.forms, self.text_outline, self.marked) = outer;
        self.memberships.truncate(memberships);
        result
    }

    fn stream(&mut self, stream: &ContentStream, entry: GraphicsState) -> Result<()> {
        let entry_ctm = entry.ctm;
        let mut state = entry;
        let mut saved: Vec<GraphicsState> = Vec::new();
        let mut current_path = CurrentPath::default();
        let mut adjustments = Vec::new();
        let entry_marked = self.marked;
        let namespace = if self.trace.is_some() { TraceMetadata::namespace(self.document, stream)? } else { None };
        let mut op_surfaces: HashMap<usize, Vec<usize>> = HashMap::new();
        let mut annotations: Vec<usize> = Vec::new();
        for (i, inv) in stream.forms.iter().enumerate() {
            if matches!(inv.kind, SurfaceKind::Annotation { .. }) {
                annotations.push(i);
            } else {
                op_surfaces.entry(inv.operator_index).or_default().push(i);
            }
        }
        for (index, spanned) in stream.operators.iter().enumerate() {
            if let Some(trace) = &mut self.trace {
                let source = || TraceSource { path: self.path.clone(), operator: index, ctm: state.ctm };
                let prior_clip = state.trace_clip;
                let rectangle = current_path.apply(
                    &spanned.operator, state.ctm, source, &mut trace.page, &mut state.trace_clip,
                    state.visibility, state.line_width, self.text_outline,
                )?;
                if let Some(corners) = rectangle {
                    state.clips.push(clip_from_quad(self.geometry.quad_to_page(corners)));
                } else if state.trace_clip != prior_clip && trace.page.clips.last().is_some_and(|clip| {
                    clip.path.iter().all(|subpath| !subpath.has_edges())
                }) {
                    state.clips.push(ClipRect::Empty);
                }
            }
            let text = &mut state.text;
            let surfaces = op_surfaces.get(&index).map(Vec::as_slice).unwrap_or_default();
            match &spanned.operator {
                Operator::SaveState => saved.push(state.clone()),
                Operator::RestoreState => {
                    let (matrix, line) = (text.matrix, text.line);
                    state = saved.pop().ok_or_else(|| Error::InvalidPdf("unbalanced Q".into()))?;
                    state.text.matrix = matrix;
                    state.text.line = line;
                    if let Some(trace) = &mut self.trace {
                        trace.update_visibility(&mut state, &self.memberships);
                    }
                },
                Operator::Cm { a, b, c, d, e, f } => {
                    state.ctm = Matrix { a: *a, b: *b, c: *c, d: *d, e: *e, f: *f }.multiply(&state.ctm);
                    if self.trace.is_some() && !finite_matrix(state.ctm) {
                        return Err(Error::InvalidPdf("nonfinite CTM".into()));
                    }
                },
                Operator::BeginText => {
                    adjustments.clear();
                    text.matrix = Matrix::identity();
                    text.line = Matrix::identity();
                },
                Operator::EndText => adjustments.clear(),
                Operator::Tc { char_space } => text.character_spacing = *char_space,
                Operator::Tw { word_space } => text.word_spacing = *word_space,
                Operator::Tz { scale } => text.horizontal_scaling = *scale / 100.0,
                Operator::TL { leading } => text.leading = *leading,
                Operator::Ts { rise } => text.rise = *rise,
                Operator::Tr { render } => text.render_mode = *render,
                Operator::SetExtGState { dict_name } => {
                    let (gs, _) = named_resource(self.document, &stream.resources, "ExtGState", dict_name)?;
                    if let Some(trace) = &mut self.trace {
                        let mut visibility = trace.page.visibility[state.visibility].clone();
                        graphics_state(self.document, &gs, &mut visibility, &mut state.line_width)?;
                        trace.set_visibility(&mut state, visibility);
                    }
                    if let Some((object, font, size)) = self.state_font(&gs, dict_name)? {
                        let text = &mut state.text;
                        text.font = Some((None, object, font));
                        text.font_size = size;
                    }
                    for &sidx in surfaces {
                        let invocation = &stream.forms[sidx];
                        if matches!(invocation.kind, SurfaceKind::SoftMask { .. }) {
                            let inner = GraphicsState {
                                ctm: invocation.matrix.multiply(&state.ctm),
                                clips: state.clips.clone(),
                                trace_clip: state.trace_clip,
                                ..GraphicsState::default()
                            };
                            self.invoke_surface(invocation, inner)?;
                        }
                    }
                },
                Operator::Tf { font, size } => {
                    let (object, info) = self.font(&stream.resources, font)?;
                    text.font = Some((Some(Arc::from(font.as_str())), object, info));
                    text.font_size = *size;
                },
                Operator::Td { tx, ty } => {
                    adjustments.clear();
                    move_line(text, *tx, *ty);
                },
                Operator::TD { tx, ty } => {
                    adjustments.clear();
                    text.leading = -*ty;
                    move_line(text, *tx, *ty);
                },
                Operator::Tm { a, b, c, d, e, f } => {
                    adjustments.clear();
                    text.line = Matrix { a: *a, b: *b, c: *c, d: *d, e: *e, f: *f };
                    text.matrix = text.line;
                },
                Operator::TStar => {
                    adjustments.clear();
                    next_line(text);
                },
                Operator::Tj { text: bytes } => {
                    self.show(&mut state, index, 0, bytes, stream, surfaces, &mut adjustments)?;
                },
                Operator::Quote { text: bytes } => {
                    adjustments.clear();
                    next_line(&mut state.text);
                    self.show(&mut state, index, 0, bytes, stream, surfaces, &mut adjustments)?;
                },
                Operator::DoubleQuote { word_space, char_space, text: bytes } => {
                    adjustments.clear();
                    state.text.word_spacing = *word_space;
                    state.text.character_spacing = *char_space;
                    next_line(&mut state.text);
                    self.show(&mut state, index, 0, bytes, stream, surfaces, &mut adjustments)?;
                },
                Operator::TJ { array } => {
                    for (element, item) in array.iter().enumerate() {
                        match item {
                            TextElement::String(bytes) => {
                                self.show(&mut state, index, element, bytes, stream, surfaces, &mut adjustments)?;
                            },
                            TextElement::Offset(amount) => {
                                let text = &mut state.text;
                                let vertical = text.font.as_ref().is_some_and(|(_, _, font)| font.vertical());
                                let shift = -amount / 1000.0 * text.font_size;
                                let step = if vertical {
                                    Matrix::translation(0.0, shift)
                                } else {
                                    Matrix::translation(shift * text.horizontal_scaling, 0.0)
                                };
                                if self.trace.is_some() {
                                    let displacement = pen_displacement(text.matrix, state.ctm, step.e, step.f);
                                    if !displacement.x.is_finite() || !displacement.y.is_finite() {
                                        return Err(Error::InvalidPdf("nonfinite user-space TJ displacement".into()));
                                    }
                                    adjustments.push(TjAdjustment { operator: index, element, value: *amount, displacement });
                                }
                                text.matrix = step.multiply(&text.matrix);
                                if self.trace.is_some() && !finite_matrix(text.matrix) {
                                    return Err(Error::InvalidPdf("nonfinite TJ displacement".into()));
                                }
                            },
                        }
                    }
                },
                Operator::SetFillGray { gray } => {
                    state.fill = Arc::new(Color { space: "DeviceGray".into(), components: vec![*gray] });
                },
                Operator::SetFillRgb { r, g, b } => {
                    state.fill = Arc::new(Color { space: "DeviceRGB".into(), components: vec![*r, *g, *b] });
                },
                Operator::SetFillCmyk { c, m, y, k } => {
                    state.fill = Arc::new(Color { space: "DeviceCMYK".into(), components: vec![*c, *m, *y, *k] });
                },
                Operator::SetFillColorSpace { name } => state.fill = Arc::new(Color::initial(name)),
                Operator::SetFillColor { components } => {
                    Arc::make_mut(&mut state.fill).components = components.clone();
                },
                Operator::SetFillColorN { components, .. } => {
                    Arc::make_mut(&mut state.fill).components = components.clone();
                    for &sidx in surfaces {
                        let invocation = &stream.forms[sidx];
                        if matches!(invocation.kind, SurfaceKind::Pattern { .. }) {
                            let inner = GraphicsState {
                                ctm: invocation.matrix.multiply(&entry_ctm),
                                clips: state.clips.clone(),
                                trace_clip: state.trace_clip,
                                ..GraphicsState::default()
                            };
                            self.invoke_surface(invocation, inner)?;
                        }
                    }
                },
                Operator::SetStrokeGray { gray } => {
                    state.stroke = Arc::new(Color { space: "DeviceGray".into(), components: vec![*gray] });
                },
                Operator::SetStrokeRgb { r, g, b } => {
                    state.stroke = Arc::new(Color { space: "DeviceRGB".into(), components: vec![*r, *g, *b] });
                },
                Operator::SetStrokeCmyk { c, m, y, k } => {
                    state.stroke = Arc::new(Color { space: "DeviceCMYK".into(), components: vec![*c, *m, *y, *k] });
                },
                Operator::SetStrokeColorSpace { name } => state.stroke = Arc::new(Color::initial(name)),
                Operator::SetStrokeColor { components } => {
                    Arc::make_mut(&mut state.stroke).components = components.clone();
                },
                Operator::SetStrokeColorN { components, .. } => {
                    Arc::make_mut(&mut state.stroke).components = components.clone();
                    for &sidx in surfaces {
                        let invocation = &stream.forms[sidx];
                        if matches!(invocation.kind, SurfaceKind::Pattern { .. }) {
                            let inner = GraphicsState {
                                ctm: invocation.matrix.multiply(&entry_ctm),
                                clips: state.clips.clone(),
                                trace_clip: state.trace_clip,
                                ..GraphicsState::default()
                            };
                            self.invoke_surface(invocation, inner)?;
                        }
                    }
                },
                Operator::SetLineWidth { width } if self.trace.is_some() => {
                    if *width < 0.0 {
                        return Err(Error::InvalidPdf("negative line width".into()));
                    }
                    state.line_width = *width;
                },
                Operator::BeginMarkedContent { tag } if self.trace.is_some() => {
                    self.push_mark(stream, namespace, &mut state, index, tag, None)?;
                },
                Operator::BeginMarkedContentDict { tag, properties } if self.trace.is_some() => {
                    self.push_mark(stream, namespace, &mut state, index, tag, Some(properties))?;
                },
                Operator::EndMarkedContent if self.trace.is_some() => {
                    let Some(trace) = &mut self.trace else { continue };
                    let frame = self.marked.filter(|id| Some(*id) != entry_marked)
                        .and_then(|id| trace.page.marked_content.get(id))
                        .ok_or_else(|| Error::InvalidPdf("unbalanced EMC".into()))?;
                    self.marked = frame.parent;
                    if frame.optional_content.is_some() {
                        self.memberships.pop();
                        trace.update_visibility(&mut state, &self.memberships);
                    }
                },
                Operator::Do { .. } => {
                    for &sidx in surfaces {
                        let invocation = &stream.forms[sidx];
                        if matches!(invocation.kind, SurfaceKind::Form) {
                            let mut inner = state.clone();
                            inner.ctm = invocation.matrix.multiply(&state.ctm);
                            inner.text.matrix = Matrix::identity();
                            inner.text.line = Matrix::identity();
                            self.invoke_surface(invocation, inner)?;
                        }
                    }
                },
                _ => {},
            }
        }
        current_path.finish()?;
        if self.marked != entry_marked {
            return Err(Error::InvalidPdf("unbalanced marked content at end of stream".into()));
        }
        for ann_idx in annotations {
            let invocation = &stream.forms[ann_idx];
            let inner = GraphicsState {
                ctm: invocation.matrix,
                ..GraphicsState::default()
            };
            self.invoke_surface(invocation, inner)?;
        }
        Ok(())
    }

    fn push_mark(
        &mut self,
        stream: &ContentStream,
        namespace: Option<i64>,
        state: &mut GraphicsState,
        operator: usize,
        tag: &str,
        property: Option<&Object>,
    ) -> Result<()> {
        let Some(trace) = &mut self.trace else { return Ok(()) };
        let mut mcid = None;
        let mut properties_name = None;
        let mut optional_content = None;
        if let Some(property) = property {
            let (name, raw) = properties(self.document, stream, property)?;
            properties_name = name;
            let (id, value) = TraceMetadata::mark_properties(self.document, &raw)?;
            mcid = id;
            if tag == "OC" {
                optional_content = Some(trace.metadata.optional(self.document, &raw)?);
            } else if let Some(oc) = value.as_dict().and_then(|d| d.get("OC")) {
                optional_content = Some(trace.metadata.optional(self.document, oc)?);
            }
        } else if tag == "OC" {
            return Err(Error::InvalidPdf("/OC marked content requires properties".into()));
        }
        if let Some(oc) = &optional_content {
            self.memberships.push(oc.clone());
            trace.update_visibility(state, &self.memberships);
        }
        let parent = self.marked;
        self.marked = Some(trace.page.marked_content.len());
        trace.page.marked_content.push(MarkedContent {
            parent,
            source: TraceSource { path: self.path.clone(), operator, ctm: state.ctm },
            tag: tag.to_string(),
            mcid,
            properties_name,
            structure: trace.metadata.structure(self.document, namespace, mcid)?,
            optional_content,
        });
        Ok(())
    }

    fn font(&mut self, resources: &HashMap<String, Object>, name: &str) -> Result<(Option<ObjectRef>, Arc<Font>)> {
        let (value, object) = named_resource(self.document, resources, "Font", name)?;
        self.load_font(value, object, name)
    }

    /// The font and size an ExtGState's `/Font [font size]` entry sets (§8.4.5), if any.
    fn state_font(&mut self, state: &Object, name: &str) -> Result<Option<(Option<ObjectRef>, Arc<Font>, f32)>> {
        let Some(entry) = state.as_dict().and_then(|dict| dict.get("Font")) else {
            return Ok(None);
        };
        let invalid = || Error::InvalidPdf(format!("ExtGState /{name} /Font must be [font size]"));
        let Object::Array(items) = resolve(self.document, entry)?.0 else { return Err(invalid()) };
        let [font, size] = items.as_slice() else { return Err(invalid()) };
        let size = self.number(Some(size)).map_err(|_| invalid())?;
        let (value, object) = resolve(self.document, font)?;
        let (object, font) = self.load_font(value, object, name)?;
        Ok(Some((object, font, size)))
    }

    fn load_font(&mut self, value: Object, object: Option<ObjectRef>, name: &str) -> Result<(Option<ObjectRef>, Arc<Font>)> {
        if let Some(font) = object.and_then(|reference| self.fonts.get(&reference)) {
            return Ok((object, font.clone()));
        }
        let info = Arc::new(FontInfo::from_dict(&value, self.document)?);
        let dict = value.as_dict().ok_or_else(|| Error::InvalidPdf(format!("font /{name} is not a dictionary")))?;
        let refuse = |why: &str| Error::Unsupported(format!("font /{name}: {why}"));
        let to_unicode = match self.resolved(dict.get("ToUnicode")).ok().flatten() {
            Some(Object::Stream { .. }) => ToUnicode::Stream,
            Some(Object::Name(name)) if name == "Identity-H" || name == "Identity-V" => ToUnicode::Identity,
            _ => ToUnicode::Absent,
        };
        if to_unicode == ToUnicode::Stream && info.to_unicode.as_ref().and_then(|lazy| lazy.get()).is_none() {
            return Err(refuse("ToUnicode is present but unreadable"));
        }
        let metrics = match dict.get("Subtype").and_then(Object::as_name) {
            Some("Type0") => self.composite(dict).map_err(|why| refuse(&why))?,
            Some("Type1" | "MMType1" | "TrueType") => self.simple(dict, &info).map_err(|why| refuse(&why))?,
            Some("Type3") => self.type3(dict).map_err(|why| refuse(&why))?,
            _ => return Err(refuse("unknown /Subtype")),
        };
        let font = Arc::new(Font { base_font: Arc::from(info.base_font.as_str()), to_unicode, info, metrics });
        if let Some(reference) = object {
            self.fonts.insert(reference, font.clone());
        }
        Ok((object, font))
    }

    fn resolved(&self, value: Option<&Object>) -> std::result::Result<Option<Object>, String> {
        value.map(|value| resolve(self.document, value).map(|(object, _)| object).map_err(|e| e.to_string())).transpose()
    }

    fn composite(&self, dict: &HashMap<String, Object>) -> std::result::Result<Metrics, String> {
        let encoding = dict.get("Encoding").ok_or("Type0 font has no /Encoding")?;
        let cmap = cmap::from_encoding(self.document, encoding).map_err(|e| e.to_string())?;
        let descendant = match self.resolved(dict.get("DescendantFonts"))? {
            Some(Object::Array(items)) if items.len() == 1 => self.resolved(items.first())?,
            _ => None,
        };
        match descendant.as_ref().and_then(Object::as_dict).and_then(|d| d.get("Subtype")).and_then(Object::as_name) {
            Some("CIDFontType0" | "CIDFontType2") => Ok(Metrics::Composite(cmap)),
            _ => Err("missing or invalid descendant CIDFont".into()),
        }
    }

    fn number(&self, value: Option<&Object>) -> std::result::Result<f32, String> {
        match self.resolved(value)? {
            Some(Object::Integer(n)) => Ok(n as f32),
            Some(Object::Real(n)) => Ok(n as f32),
            _ => Err("expected a number".to_string()),
        }
    }

    fn numbers(&self, value: Option<&Object>, count: Option<usize>) -> std::result::Result<Vec<f32>, String> {
        let Some(Object::Array(items)) = self.resolved(value)? else { return Err("expected an array".into()) };
        if count.is_some_and(|count| count != items.len()) {
            return Err("array has the wrong length".into());
        }
        items.iter().map(|item| self.number(Some(item))).collect()
    }

    fn type3(&self, dict: &HashMap<String, Object>) -> std::result::Result<Metrics, String> {
        let m = self.numbers(dict.get("FontMatrix"), Some(6)).map_err(|e| format!("/FontMatrix: {e}"))?;
        let bbox = self.numbers(dict.get("FontBBox"), Some(4)).map_err(|e| format!("/FontBBox: {e}"))?;
        let widths = self.numbers(dict.get("Widths"), None).map_err(|e| format!("/Widths: {e}"))?;
        let first = self.number(dict.get("FirstChar")).map_err(|e| format!("/FirstChar: {e}"))? as u32;
        let matrix = Matrix { a: m[0], b: m[1], c: m[2], d: m[3], e: m[4], f: m[5] };
        let determinant = matrix.a * matrix.d - matrix.b * matrix.c;
        if !determinant.is_finite() || determinant.abs() < 1e-12 {
            return Err("/FontMatrix is singular".into());
        }
        // All zeros means "no assumptions about glyph sizes" (Table 112).
        let bbox = (!bbox.iter().all(|&v| v == 0.0)).then(|| [bbox[0], bbox[1], bbox[2], bbox[3]]);
        Ok(Metrics::Type3 { first, widths, matrix, bbox })
    }

    fn simple(&self, dict: &HashMap<String, Object>, info: &FontInfo) -> std::result::Result<Metrics, String> {
        if dict.contains_key("Widths") {
            let widths = self.numbers(dict.get("Widths"), None).map_err(|e| format!("/Widths: {e}"))?;
            let first = self.number(dict.get("FirstChar")).map_err(|e| format!("/FirstChar: {e}"))? as u32;
            let descriptor = self.resolved(dict.get("FontDescriptor"))?;
            let missing = match descriptor.as_ref().and_then(Object::as_dict).and_then(|d| d.get("MissingWidth")) {
                Some(value) => self.number(Some(value)).map_err(|e| format!("/MissingWidth: {e}"))?,
                None => 0.0,
            };
            return Ok(Metrics::Widths { first, widths, missing });
        }
        let font = standard_fonts::canonical(&info.base_font)
            .ok_or_else(|| format!("no /Widths and /{} is not a standard 14 font", info.base_font))?;
        let base = match self.resolved(dict.get("Encoding"))? {
            Some(Object::Name(name)) => Some(name),
            Some(Object::Dictionary(encoding)) => encoding.get("BaseEncoding").and_then(Object::as_name).map(str::to_string),
            None => None,
            Some(_) => return Err("invalid /Encoding".into()),
        };
        let base = match (base.as_deref(), font) {
            (_, "Symbol" | "ZapfDingbats") => font,
            (Some("WinAnsiEncoding"), _) => "WinAnsiEncoding",
            (Some("MacRomanEncoding"), _) => "MacRomanEncoding",
            (Some("StandardEncoding") | None, _) => "StandardEncoding",
            (Some(other), _) => return Err(format!("unsupported base encoding /{other}")),
        };
        Ok(Metrics::Standard { font, base })
    }

    fn show(
        &mut self,
        state: &mut GraphicsState,
        operator: usize,
        string: usize,
        bytes: &[u8],
        stream: &ContentStream,
        surfaces: &[usize],
        tj_before: &mut Vec<TjAdjustment>,
    ) -> Result<()> {
        let text = &state.text;
        let (resource, object, font) = text.font.clone()
            .ok_or_else(|| Error::InvalidPdf("text shown before Tf".into()))?;
        let info = &font.info;
        let cmap = match &font.metrics {
            Metrics::Composite(cmap) => Some(cmap.clone()),
            _ => None,
        };
        let type3_matrix = match &font.metrics {
            Metrics::Type3 { matrix, .. } => Some(*matrix),
            _ => None,
        };
        let vertical = cmap.as_ref().is_some_and(|cmap| cmap.wmode == 1);
        let mut matrix = text.matrix;
        let mut offset = 0;
        while offset < bytes.len() {
            let (code, len, cid) = match &cmap {
                Some(cmap) => {
                    let code = cmap.decode(&bytes[offset..])
                        .ok_or_else(|| Error::InvalidPdf(format!("font /{}: string ends inside a character code", resource_name(&resource))))?;
                    (code.code, code.len, code.cid)
                },
                None => (u32::from(bytes[offset]), 1, u32::from(bytes[offset])),
            };
            let (width, glyph_units) = glyph_width(&font, cid)
                .ok_or_else(|| Error::Unsupported(format!("font /{}: no width for code {code}", resource_name(&resource))))?;
            let (shift, displacement) = if vertical {
                let metrics = vertical_metrics(info, cid, width);
                ((-metrics.v_x / 1000.0, -metrics.v_y / 1000.0), metrics.w1y / 1000.0)
            } else {
                ((0.0, 0.0), 0.0)
            };
            let params = Matrix {
                a: text.font_size * text.horizontal_scaling,
                b: 0.0,
                c: 0.0,
                d: text.font_size,
                e: shift.0 * text.font_size,
                f: shift.1 * text.font_size + text.rise,
            };
            let rendering = params.multiply(&matrix).multiply(&state.ctm);
            let word = len == 1 && code == 32;
            let spacing = text.character_spacing + if word { text.word_spacing } else { 0.0 };
            let (dx, dy) = if vertical {
                (0.0, displacement * text.font_size + spacing)
            } else {
                ((width * text.font_size + spacing) * text.horizontal_scaling, 0.0)
            };
            let next = Matrix::translation(dx, dy).multiply(&matrix);
            let to_page = self.geometry.user_to_page;
            let corner = |x: f32, y: f32| {
                let user = rendering.transform_point(x, y);
                to_page.transform_point(user.x, user.y)
            };
            let origin = corner(0.0, 0.0);
            let advance = pen_displacement(matrix, state.ctm, dx, dy);
            let em = corner(0.0, 1.0);
            let thousandths = Matrix { a: 0.001, b: 0.0, c: 0.0, d: 0.001, e: 0.0, f: 0.0 };
            let (glyph_space, [left, low, right, high]) = match &font.metrics {
                Metrics::Type3 { matrix, bbox: Some(bbox), .. } => (*matrix, [0.0, bbox[1], glyph_units, bbox[3]]),
                Metrics::Type3 { bbox: None, .. } => (thousandths, [0.0, 0.0, width * 1000.0, 1000.0]),
                _ => (thousandths, [0.0, info.descent * 1000.0, glyph_units, info.ascent * 1000.0]),
            };
            let corners = [(left, low), (right, low), (right, high), (left, high)];
            let heights = corners.map(|(x, y)| glyph_space.transform_point(x, y).y);
            let (descent, ascent) = heights.iter().fold((f32::MAX, f32::MIN), |(lo, hi), &y| (lo.min(y), hi.max(y)));
            let outline = glyph_space.multiply(&rendering);
            let raw_user_quad = corners.map(|(x, y)| outline.transform_point(x, y));
            let raw_quad = self.geometry.quad_to_page(raw_user_quad);
            let (inside_surface, quad) = clip_quad(raw_quad, &state.clips);
            let visible = inside_surface && clip_quad(raw_quad, &[self.page_clip]).0;
            let unicode = self.unicode.entry((Arc::as_ptr(&font) as usize, code, len))
                .or_insert_with(|| (font.clone(), Arc::from(unicode(&font, cmap.as_deref(), code, cid, &bytes[offset..offset + len]))))
                .1
                .clone();
            let glyph = GlyphRecord {
                id: GlyphId { path: self.path.clone(), operator, string, offset, len },
                forms: self.forms.clone(),
                code,
                cid,
                unicode,
                text_matrix: matrix,
                line_matrix: text.line,
                font_resource: resource.clone(),
                font_object: object,
                base_font: font.base_font.clone(),
                font_size: text.font_size,
                character_spacing: text.character_spacing,
                word_spacing: text.word_spacing,
                horizontal_scaling: text.horizontal_scaling,
                rise: text.rise,
                render_mode: text.render_mode,
                fill: state.fill.clone(),
                stroke: state.stroke.clone(),
                width,
                ascent,
                descent,
                rendering_matrix: rendering,
                origin,
                quad,
                advance,
                #[cfg(feature = "python")]
                page_unit: to_page.a.abs().max(to_page.b.abs()),
                effective_size: distance(origin, em),
                visible,
            };
            if let Some(trace) = &mut self.trace {
                if !finite_matrix(rendering) || !finite_matrix(next)
                    || [advance.x, advance.y, glyph.effective_size].iter().any(|n| !n.is_finite())
                    || raw_user_quad.iter().chain(&quad).any(|p| !p.x.is_finite() || !p.y.is_finite())
                {
                    return Err(Error::InvalidPdf("nonfinite glyph geometry".into()));
                }
                let visibility = &trace.page.visibility[state.visibility];
                let fill = matches!(text.render_mode, 0 | 2 | 4 | 6) && visibility.fill_alpha > 0.0;
                let stroke = matches!(text.render_mode, 1 | 2 | 5 | 6) && visibility.stroke_alpha > 0.0;
                trace.page.glyphs.push(TraceGlyph {
                    glyph,
                    ctm: state.ctm,
                    raw_user_quad,
                    line_width: state.line_width,
                    display_quad_clipped: raw_quad != quad,
                    clip: state.trace_clip,
                    marked_content: self.marked,
                    visibility: state.visibility,
                    paint_enabled: visible && visibility.default_visible && (fill || stroke),
                    order: trace.page.glyphs.len() + trace.page.geometry.len(),
                    tj_before: std::mem::take(tj_before),
                    applied_word_spacing: if word { text.word_spacing } else { 0.0 },
                });
            } else {
                self.glyphs.push(glyph);
            }
            if let Some(font_matrix) = type3_matrix {
                for &sidx in surfaces {
                    let invocation = &stream.forms[sidx];
                    if matches!(
                        invocation.kind,
                        SurfaceKind::CharProc { string: s, offset: o, .. } if s == string && o == offset
                    ) {
                        let inner = GraphicsState {
                            ctm: font_matrix.multiply(&rendering),
                            fill: state.fill.clone(),
                            stroke: state.stroke.clone(),
                            clips: state.clips.clone(),
                            text: TextState::default(),
                            trace_clip: state.trace_clip,
                            visibility: state.visibility,
                            line_width: state.line_width,
                        };
                        self.invoke_surface(invocation, inner)?;
                    }
                }
            }
            matrix = next;
            offset += len;
        }
        state.text.matrix = matrix;
        Ok(())
    }
}

fn move_line(text: &mut TextState, tx: f32, ty: f32) {
    text.line = Matrix::translation(tx, ty).multiply(&text.line);
    text.matrix = text.line;
}

fn next_line(text: &mut TextState) {
    let leading = text.leading;
    move_line(text, 0.0, -leading);
}

/// A present ToUnicode entry is used exactly as written (§9.10.2); only codes
/// it does not map fall back to the font's other encodings.
/// ToUnicode stream (verbatim), else a simple font's `/Differences` glyph name
/// through the Adobe Glyph List, else Unicode-keyed CMap, else the Adobe
/// collection table by CID, else the embedded TrueType cmap by GID, else the
/// font's own encodings by CID (§9.10.2).
/// A `/ToUnicode` that is not a stream is invalid and ignored.
fn unicode(font: &Font, cmap: Option<&CMap>, code: u32, cid: u32, bytes: &[u8]) -> String {
    let info = &font.info;
    if font.to_unicode == ToUnicode::Identity {
        if let Some(text) = char::from_u32(code).filter(|c| !c.is_control()) {
            return text.to_string();
        }
    }
    let mapped = (font.to_unicode == ToUnicode::Stream).then(|| info.to_unicode.as_ref().and_then(|lazy| lazy.get())).flatten()
        .and_then(|cmap| cmap.get(&code).map(|text| text.into_owned()));
    if let Some(text) = mapped {
        return text;
    }
    if cmap.is_none() {
        let named = u8::try_from(code).ok().and_then(|byte| info.diff_glyph_names.get(&byte));
        if let Some(text) = named.and_then(|name| glyph_name_unicode(name)) {
            return text;
        }
    }
    if let Some(cmap) = cmap {
        if let Some(text) = cmap.unicode_form().and_then(|form| form.text(bytes)) {
            return text;
        }
        let ordered = info.cid_system_info.as_ref()
            .and_then(|system| cmap::collection_unicode(&system.registry, &system.ordering, cid));
        if let Some(text) = ordered {
            return text;
        }
        let glyph = u16::try_from(cid).ok().map(|cid| info.cid_to_gid_map.as_ref().map_or(cid, |map| map.get_gid(cid)));
        if let Some(text) = glyph.and_then(|gid| info.truetype_cmap()?.get_unicode(gid)) {
            return text.to_string();
        }
    }
    info.char_to_unicode(code).unwrap_or_else(|| "\u{FFFD}".to_string())
}

/// Unicode for a glyph name by the Adobe Glyph List specification: drop any
/// suffix after the first period, split ligatures on underscores, and map each
/// component exactly (AGL entry, `uniXXXX...` or `uXXXX[XX]`), else nothing.
fn glyph_name_unicode(name: &str) -> Option<String> {
    let base = name.split('.').next().filter(|base| !base.is_empty())?;
    let mut text = String::new();
    for part in base.split('_') {
        if let Some(&c) = crate::fonts::adobe_glyph_list::ADOBE_GLYPH_LIST.get(part) {
            text.push(c);
        } else if let Some(hex) = part.strip_prefix("uni").filter(|h| !h.is_empty() && h.len() % 4 == 0) {
            for chunk in hex.as_bytes().chunks(4) {
                let unit = std::str::from_utf8(chunk).ok().filter(|t| t.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_lowercase()))?;
                let value = u32::from_str_radix(unit, 16).ok().filter(|v| !(0xD800..=0xDFFF).contains(v))?;
                text.push(char::from_u32(value)?);
            }
        } else if let Some(hex) = part.strip_prefix('u').filter(|h| (4..=6).contains(&h.len())) {
            let digits = hex.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_lowercase());
            let value = u32::from_str_radix(hex, 16).ok().filter(|_| digits)?;
            text.push(char::from_u32(value).filter(|_| !(0xD800..=0xDFFF).contains(&value))?);
        } else {
            return None;
        }
    }
    Some(text)
}

/// Vertical metrics for a CID (§9.7.4.3): `/W2`, else `/DW2` with `v_x = w0 / 2`.
fn vertical_metrics(info: &FontInfo, cid: u32, width: f32) -> crate::fonts::font_dict::VerticalMetrics {
    let explicit = u16::try_from(cid).ok()
        .and_then(|cid| info.cid_vertical_metrics.as_ref().and_then(|metrics| metrics.get(&cid)).copied());
    explicit.unwrap_or(crate::fonts::font_dict::VerticalMetrics {
        v_x: width * 1000.0 / 2.0,
        ..info.cid_default_vertical_metrics
    })
}

/// Advance per unit font size in text space, and the width in glyph space units.
fn glyph_width(font: &Font, code: u32) -> Option<(f32, f32)> {
    let width = match &font.metrics {
        Metrics::Type3 { first, widths, matrix, .. } => {
            let width = code.checked_sub(*first).and_then(|index| widths.get(index as usize)).copied().unwrap_or(0.0);
            return Some((width * matrix.a, width));
        },
        Metrics::Composite(_) => {
            let info = &font.info;
            let default = if info.has_explicit_dw { info.cid_default_width } else { 1000.0 };
            let explicit = u16::try_from(code).ok().and_then(|cid| info.cid_widths.as_ref().and_then(|widths| widths.get(&cid)).copied());
            explicit.unwrap_or(default)
        },
        Metrics::Widths { first, widths, missing } => {
            code.checked_sub(*first).and_then(|index| widths.get(index as usize)).copied().unwrap_or(*missing)
        },
        Metrics::Standard { font: name, base } => {
            let byte = u8::try_from(code).ok()?;
            let glyph = font.info.diff_glyph_names.get(&byte).map(String::as_str)
                .or_else(|| standard_fonts::encoding(base, byte))?;
            standard_fonts::width(name, glyph)?
        },
    };
    Some((width / 1000.0, width))
}

fn resource_name(resource: &Option<Arc<str>>) -> &str {
    resource.as_deref().unwrap_or("(ExtGState /Font)")
}

fn distance(a: Point, b: Point) -> f32 {
    ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt()
}

fn clip_from_bbox(ctm: &Matrix, user_to_page: &Matrix, [x0, y0, x1, y1]: [f32; 4]) -> ClipRect {
    let to_page = ctm.multiply(user_to_page);
    clip_from_quad([
        to_page.transform_point(x0, y0),
        to_page.transform_point(x1, y0),
        to_page.transform_point(x1, y1),
        to_page.transform_point(x0, y1),
    ])
}

fn clip_from_quad(mut quad: Quad) -> ClipRect {
    let area2 = signed_area2(&quad);
    if !area2.is_finite() || area2.abs() <= 1e-6 {
        return ClipRect::Empty;
    }
    if area2 < 0.0 {
        quad = [quad[0], quad[3], quad[2], quad[1]];
    }
    ClipRect::Quad(quad)
}

fn signed_area2(poly: &[Point]) -> f32 {
    if poly.len() < 3 {
        return 0.0;
    }
    let mut sum = 0.0f64;
    for i in 0..poly.len() {
        let a = poly[i];
        let b = poly[(i + 1) % poly.len()];
        sum += f64::from(a.x) * f64::from(b.y) - f64::from(b.x) * f64::from(a.y);
    }
    sum as f32
}

fn cross(a: Point, b: Point, p: Point) -> f64 {
    (f64::from(b.x) - f64::from(a.x)) * (f64::from(p.y) - f64::from(a.y))
        - (f64::from(b.y) - f64::from(a.y)) * (f64::from(p.x) - f64::from(a.x))
}

fn point_in_clip(p: Point, clip: &[Point; 4]) -> bool {
    for i in 0..4 {
        if cross(clip[i], clip[(i + 1) % 4], p) < -1e-4 {
            return false;
        }
    }
    true
}

/// Clip a glyph quad against all active Form/surface `/BBox` clips (ISO 32000-1 §8.10.1).
/// Returns `(visible, clipped_quad)`.
fn clip_quad(quad: Quad, clips: &[ClipRect]) -> (bool, Quad) {
    if clips.is_empty() {
        return (true, quad);
    }
    if clips.iter().any(|c| matches!(c, ClipRect::Empty)) {
        return (false, quad);
    }
    if clips.iter().all(|c| match c {
        ClipRect::Quad(clip) => (0..4).all(|i| quad.iter().all(|&p| cross(clip[i], clip[(i + 1) % 4], p) >= -1e-5)),
        ClipRect::Empty => false,
    }) && {
        let area = signed_area2(&quad).abs() * 0.5;
        area <= 1e-6 || area > 1e-5
    } {
        return (true, quad);
    }
    let raw_area = signed_area2(&quad).abs() * 0.5;
    if raw_area <= 1e-6 {
        let mid = Point {
            x: (quad[0].x + quad[1].x + quad[2].x + quad[3].x) * 0.25,
            y: (quad[0].y + quad[1].y + quad[2].y + quad[3].y) * 0.25,
        };
        let inside = clips.iter().all(|c| match c {
            ClipRect::Quad(clip) => quad.iter().any(|&p| point_in_clip(p, clip)) || point_in_clip(mid, clip),
            ClipRect::Empty => false,
        });
        return (inside, quad);
    }

    let mut poly: Vec<Point> = quad.to_vec();
    let mut was_clipped = false;
    for clip in clips {
        let ClipRect::Quad(edges) = clip else { return (false, quad) };
        for i in 0..4 {
            let a = edges[i];
            let b = edges[(i + 1) % 4];
            if poly.is_empty() {
                return (false, quad);
            }
            let mut next = Vec::with_capacity(poly.len() + 1);
            let Some(mut prev) = poly.last().copied() else { return (false, quad) };
            let mut prev_d = cross(a, b, prev);
            let mut prev_in = prev_d >= -1e-5;
            for &curr in &poly {
                let curr_d = cross(a, b, curr);
                let curr_in = curr_d >= -1e-5;
                if !curr_in {
                    was_clipped = true;
                }
                if curr_in != prev_in {
                    let denom = prev_d - curr_d;
                    if denom.abs() > 1e-12 {
                        let t = (prev_d / denom).clamp(0.0, 1.0);
                        next.push(Point {
                            x: (f64::from(prev.x) + t * (f64::from(curr.x) - f64::from(prev.x))) as f32,
                            y: (f64::from(prev.y) + t * (f64::from(curr.y) - f64::from(prev.y))) as f32,
                        });
                    }
                }
                if curr_in {
                    next.push(curr);
                }
                prev = curr;
                prev_d = curr_d;
                prev_in = curr_in;
            }
            poly = next;
        }
    }

    if poly.len() < 3 || signed_area2(&poly).abs() * 0.5 <= 1e-5 {
        return (false, quad);
    }
    if !was_clipped {
        return (true, quad);
    }

    // Re-express the clipped polygon as an oriented quad aligned with the glyph's axes.
    let e1x = f64::from(quad[1].x) - f64::from(quad[0].x);
    let e1y = f64::from(quad[1].y) - f64::from(quad[0].y);
    let e2x = f64::from(quad[3].x) - f64::from(quad[0].x);
    let e2y = f64::from(quad[3].y) - f64::from(quad[0].y);
    let det = e1x * e2y - e1y * e2x;
    if det.abs() <= 1e-12 {
        return (true, quad);
    }
    let (mut u_min, mut u_max) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut v_min, mut v_max) = (f64::INFINITY, f64::NEG_INFINITY);
    for p in &poly {
        let dx = f64::from(p.x) - f64::from(quad[0].x);
        let dy = f64::from(p.y) - f64::from(quad[0].y);
        let u = ((dx * e2y - dy * e2x) / det).clamp(0.0, 1.0);
        let v = ((e1x * dy - e1y * dx) / det).clamp(0.0, 1.0);
        u_min = u_min.min(u);
        u_max = u_max.max(u);
        v_min = v_min.min(v);
        v_max = v_max.max(v);
    }
    let at = |u: f64, v: f64| Point {
        x: (f64::from(quad[0].x) + u * e1x + v * e2x) as f32,
        y: (f64::from(quad[0].y) + u * e1y + v * e2y) as f32,
    };
    (true, [at(u_min, v_min), at(u_max, v_min), at(u_max, v_max), at(u_min, v_max)])
}

fn finite_matrix(m: Matrix) -> bool {
    [m.a, m.b, m.c, m.d, m.e, m.f].iter().all(|n| n.is_finite())
}


fn pen_displacement(matrix: Matrix, ctm: Matrix, dx: f32, dy: f32) -> Point {
    let x = matrix.a * dx + matrix.c * dy;
    let y = matrix.b * dx + matrix.d * dy;
    Point { x: ctm.a * x + ctm.c * y, y: ctm.b * x + ctm.d * y }
}

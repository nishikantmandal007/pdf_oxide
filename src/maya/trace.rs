//! Read-only execution evidence for one Maya page.

mod metadata;
mod path;

pub(super) use metadata::{graphics_state, properties, TraceMetadata};
pub(super) use path::CurrentPath;

use super::{geometry::PageGeometry, glyphs::GlyphRecord, stream::SurfaceKind};
use crate::{content::Matrix, geometry::Point, object::ObjectRef};
use std::{collections::BTreeMap, sync::Arc};

/// Execution evidence in page traversal order. Paths and advances use PDF user
/// space. Glyph origins and glyph quads retain Maya's display coordinates.
#[derive(Debug)]
pub struct PageTrace {
    /// Coordinate transforms for the traced page.
    pub page_geometry: PageGeometry,
    /// Glyph executions, including those in nested content surfaces.
    pub glyphs: Vec<TraceGlyph>,
    /// Path painting operations in execution order.
    pub geometry: Vec<PaintedPath>,
    /// Clip intersections, addressed by index. The initial page boundary is
    /// given by `page_geometry`; a missing clip index refers to that boundary.
    pub clips: Vec<Clip>,
    /// Marked-content stack frames, addressed by index.
    pub marked_content: Vec<MarkedContent>,
    /// Visibility states, addressed by index.
    pub visibility: Vec<Visibility>,
    /// Nested stream invocations in execution order.
    pub surfaces: Vec<TraceSurface>,
    /// Page widgets and FreeText annotations in annotation order.
    pub containers: Vec<Container>,
}

/// Original glyph data and the additional state captured at this show site.
#[derive(Debug)]
pub struct TraceGlyph {
    /// Original glyph record.
    pub glyph: GlyphRecord,
    /// Unclipped glyph quad in PDF user space.
    pub raw_user_quad: super::geometry::Quad,
    /// Whether a rectangular clip modified the display quad.
    pub display_quad_clipped: bool,
    /// User-space CTM at the show.
    pub ctm: Matrix,
    /// Line width in effect when stroke text is painted, before the CTM.
    pub line_width: f32,
    /// Active clip. Follow its parents for the full intersection.
    pub clip: Option<usize>,
    /// Innermost marked-content frame. Follow parents for the stack.
    pub marked_content: Option<usize>,
    /// Visibility state index.
    pub visibility: usize,
    /// Whether the painting mode, opacity, optional content and rectangular
    /// clips allow paint. Soft masks and nonrectangular clips are supplied
    /// separately because this flag does not rasterize their coverage.
    pub paint_enabled: bool,
    /// Index in the combined glyph and path-paint sequence.
    pub order: usize,
    /// Raw TJ numbers since the previous glyph or text positioning operator.
    pub tj_before: Vec<TjAdjustment>,
    /// Unscaled word spacing applied to this glyph (zero for non-word codes).
    pub applied_word_spacing: f32,
}

/// A raw adjustment in a TJ array.
#[derive(Debug, Clone, Copy)]
pub struct TjAdjustment {
    /// Source operator index in the glyph’s enclosing stream.
    pub operator: usize,
    /// Array operand index.
    pub element: usize,
    /// Original numeric adjustment in thousandths of an em.
    pub value: f32,
    /// Signed user-space displacement made by the adjustment.
    pub displacement: Point,
}

/// Source and transform of an execution event.
#[derive(Debug, Clone)]
pub struct TraceSource {
    /// Invocation path, with the same indexing as Maya glyph IDs.
    pub path: Arc<[usize]>,
    /// Operator index in the enclosing stream (invoker for an implicit clip).
    pub operator: usize,
    /// CTM at the event.
    pub ctm: Matrix,
}

/// A nested execution site. Pattern, mask and appearance streams are walked
/// with Maya's inspection semantics, including alternate appearance states.
#[derive(Debug)]
pub struct TraceSurface {
    /// Invocation source in the parent stream.
    pub source: TraceSource,
    /// Child stream execution path.
    pub path: Arc<[usize]>,
    /// The nested stream object, when indirect.
    pub object: Option<ObjectRef>,
    /// Surface category and its associated provenance.
    pub kind: SurfaceKind,
}

/// The interior rule for a fill or clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillRule {
    /// Nonzero winding number.
    NonZero,
    /// Odd crossing count.
    EvenOdd,
}

/// A region defined by intersecting this path with every ancestor clip.
#[derive(Debug)]
pub struct Clip {
    /// Previous clip in the intersection, if any.
    pub parent: Option<usize>,
    /// Source of the clip operation.
    pub source: TraceSource,
    /// Path interior rule. Subpaths are implicitly closed.
    pub rule: FillRule,
    /// Exact user-space boundary, including original cubic control points.
    pub path: Vec<Subpath>,
    /// Whether the clip originated in an implicit surface bounding box.
    pub implicit_bbox: bool,
}

/// One subpath in page user space.
#[derive(Debug, Clone)]
pub struct Subpath {
    /// Starting point.
    pub start: Point,
    /// Exact commands in traversal order, for nonrectangular subpaths.
    pub segments: Vec<PathSegment>,
    /// Whether the subpath has an explicit closing edge.
    pub closed: bool,
    /// Compact boundary of a rectangle constructed by `re` or a surface BBox.
    pub rectangle: Option<super::geometry::Quad>,
}

/// A path segment in page user space.
#[derive(Debug, Clone, Copy)]
pub enum PathSegment {
    /// Line to an endpoint.
    Line(Point),
    /// Cubic Bézier with two control points and an endpoint.
    Cubic([Point; 3]),
}

/// A filled or stroked vector path. Text and Type 3 glyph outlines are excluded.
#[derive(Debug)]
pub struct PaintedPath {
    /// Source of the painting operator.
    pub source: TraceSource,
    /// Index in the combined glyph and path-paint sequence.
    pub order: usize,
    /// Clip in effect during paint.
    pub clip: Option<usize>,
    /// Visibility state index.
    pub visibility: usize,
    /// Fill rule when filled.
    pub fill: Option<FillRule>,
    /// Line width in the coordinate system at paint time, when stroked.
    /// Apply the linear part of the source CTM for user-space stroke offsets.
    pub line_width: Option<f32>,
    /// Exact user-space path.
    pub path: Vec<Subpath>,
    /// User-space polylines, one per subpath, with curves flattened. A single
    /// filled rectangle uses its exact corners directly and has no duplicate
    /// polyline. For combined fill and stroke, open subpaths stay open for the
    /// stroke and are implicitly closed for the fill.
    pub polylines: Vec<Vec<Point>>,
    /// User-space bounds enclosing the path centerline or fill boundary.
    pub bounds: [f32; 4],
}

/// Marked-content frame in execution order.
#[derive(Debug)]
pub struct MarkedContent {
    /// Outer frame in the stack, if any.
    pub parent: Option<usize>,
    /// Source of the BMC or BDC.
    pub source: TraceSource,
    /// Tag as written.
    pub tag: String,
    /// Marked-content ID in the owning stream's structure namespace.
    pub mcid: Option<usize>,
    /// Named properties resource used by BDC.
    pub properties_name: Option<String>,
    /// Linked parent structure element.
    pub structure: Option<Arc<StructureElement>>,
    /// Optional-content membership introduced by this frame.
    pub optional_content: Option<OptionalContent>,
}

/// A parent structure element linked by the structure parent tree.
#[derive(Debug)]
pub struct StructureElement {
    /// Indirect element reference, if any.
    pub object: Option<ObjectRef>,
    /// The original /S structural type.
    pub element_type: String,
    /// Attribute dictionaries from /A, in declaration order.
    pub attributes: Vec<BTreeMap<String, TraceValue>>,
}

/// A PDF metadata value with deterministic dictionary ordering.
#[derive(Debug)]
pub enum TraceValue {
    /// PDF null.
    Null,
    /// PDF boolean.
    Boolean(bool),
    /// PDF integer.
    Integer(i64),
    /// PDF real.
    Real(f64),
    /// PDF name.
    Name(String),
    /// PDF text string, decoded.
    String(String),
    /// PDF array.
    Array(Vec<TraceValue>),
    /// PDF dictionary.
    Dictionary(BTreeMap<String, TraceValue>),
}

/// An optional-content group or membership dictionary.
#[derive(Debug, Clone, PartialEq)]
pub struct OptionalContent {
    /// Indirect identity, if any.
    pub object: Option<ObjectRef>,
    /// Group name, when present.
    pub name: Option<String>,
    /// OCG or OCMD.
    pub kind: String,
    /// Visibility under the document's default configuration.
    pub default_visible: bool,
}

/// Graphics state relevant to visibility.
#[derive(Debug, Clone, PartialEq)]
pub struct Visibility {
    /// Nonstroking alpha constant.
    pub fill_alpha: f32,
    /// Stroking alpha constant.
    pub stroke_alpha: f32,
    /// Whether a soft mask is active.
    pub soft_mask: bool,
    /// Blend modes in preference order.
    pub blend_modes: Vec<String>,
    /// Effective optional-content memberships from outermost to innermost.
    pub optional_content: Vec<OptionalContent>,
    /// Whether all effective optional-content memberships allow painting.
    pub default_visible: bool,
}

impl Default for Visibility {
    fn default() -> Self {
        Self {
            fill_alpha: 1.0,
            stroke_alpha: 1.0,
            soft_mask: false,
            blend_modes: vec!["Normal".into()],
            optional_content: Vec::new(),
            default_visible: true,
        }
    }
}

/// A read-only widget or FreeText layout container.
#[derive(Debug)]
pub struct Container {
    /// Widget or FreeText.
    pub kind: String,
    /// Position in the page's annotation array.
    pub annotation_index: usize,
    /// Annotation reference, if indirect.
    pub object: Option<ObjectRef>,
    /// Normalized annotation rectangle in PDF user space.
    pub rect: [f32; 4],
    /// Explicit or inherited /Q alignment.
    pub quadding: Option<i64>,
    /// Parsed default appearance.
    pub default_appearance: Option<DefaultAppearance>,
    /// Explicit or inherited /Ff flags.
    pub field_flags: Option<i64>,
    /// Explicit or inherited /MaxLen.
    pub max_len: Option<i64>,
    /// /MK appearance characteristics.
    pub appearance_characteristics: Option<BTreeMap<String, TraceValue>>,
    /// Fully qualified field name, if any.
    pub field_name: Option<String>,
}

/// Font and colour from a widget or FreeText /DA.
#[derive(Debug, Default)]
pub struct DefaultAppearance {
    /// Original appearance program.
    pub bytes: Vec<u8>,
    /// Font resource set by Tf.
    pub font: Option<String>,
    /// Tf size, including zero for automatic sizing.
    pub size: Option<f32>,
    /// Nonstroking colour.
    pub color: Option<super::glyphs::Color>,
}

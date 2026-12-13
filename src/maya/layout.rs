//! Read-only container and alignment recovery from the Maya page trace.

mod columns;
mod evidence;
mod grid;

use super::glyphs::{Color, GlyphId};
use super::stream::SurfaceKind;
use super::trace::{Container, PageTrace};
use crate::content::graphics_state::Matrix;
use crate::geometry::Point;
use crate::{Error, Result};
use std::collections::{BTreeMap, BTreeSet};

use evidence::{AlignmentFit, Evidence};
use grid::Cell;

const EPS: f32 = 0.12;

fn invalid(reason: &str) -> Error {
    Error::InvalidPdf(format!("Maya layout: {reason}"))
}

/// The evidence that bounds a replacement unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ContainerProvenance {
    /// An AcroForm widget rectangle.
    AcroForm,
    /// A FreeText annotation rectangle.
    FreeText,
    /// A painted cell background.
    FilledCell,
    /// The inside edges of a closed face in the painted border grid.
    StrokedGridCell,
    /// An intersection of rectangular clipping paths.
    Clip,
    /// The implicit clip of an invoked Form XObject.
    FormBBox,
    /// A column reconstructed from neighboring public segments.
    PublicRowRail,
    /// The page or its public text column.
    PageMargin,
}

/// The text placement model in the container's user space.
#[derive(Debug, Clone, PartialEq)]
pub enum Alignment {
    /// Align the start of the line to the left inset.
    Start,
    /// Align the end of the line to the right inset.
    End,
    /// Align the midpoint of the line to the container midpoint.
    Center,
    /// Align the decimal separator to a public pivot.
    Decimal {
        /// Horizontal user-space coordinate.
        pivot: f32,
    },
    /// Place the currency symbol and the amount independently.
    SplitAnchorAccounting {
        /// Horizontal anchor for the symbol.
        left_symbol: f32,
        /// Horizontal anchor for the numeric run's right edge.
        right_pivot: f32,
    },
    /// Fit both margins by distributing space within the line.
    Justified,
    /// Place a secondary run at an independently repeated tab stop.
    Tab {
        /// Horizontal user-space coordinate.
        stop: f32,
    },
}

impl Alignment {
    fn in_user_space(self, scale: f32) -> Self {
        match self {
            Self::Decimal { pivot } => Self::Decimal { pivot: pivot * scale },
            Self::SplitAnchorAccounting { left_symbol, right_pivot } => Self::SplitAnchorAccounting {
                left_symbol: left_symbol * scale, right_pivot: right_pivot * scale,
            },
            Self::Tab { stop } => Self::Tab { stop: stop * scale },
            model => model,
        }
    }
}

/// An upstream layout dependency or limit of the available evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LeakAudit {
    /// Public text fills the column or varies in font size or horizontal scaling.
    PossibleAutofitColumn,
    /// Multiple baselines or wrapped public rows indicate a multiline block.
    ParagraphLineCountDelta,
    /// A public run lies to the right on a recovered baseline without an intervening edge.
    UnboxedRightNeighbor,
    /// A same-baseline public run to the right may be an in-flow tab stop.
    MultiStopTabJump,
    /// No independent container was established.
    NoIndependentContainer,
    /// The public rows do not establish a unique alignment.
    AmbiguousAlignment,
    /// The text runs neither horizontally nor at a quarter turn, so the
    /// axis-aligned container only approximates its box.
    UnsupportedOrientation,
}

/// A glyph-independent style recovered from public text or the field default.
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutStyle {
    /// Resource name in the source resource dictionary.
    pub font_resource: Option<String>,
    /// Stable PDF font identity where the dictionary is indirect.
    pub font_object: Option<crate::object::ObjectRef>,
    /// Effective font size in user space (zero for field autosizing).
    pub size: f32,
    /// Public fill colour.
    pub fill: Color,
    /// Public PDF text rendering mode.
    pub render_mode: u8,
}

/// A public row used in fitting one or more competing models.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutRow {
    /// User-space baseline height.
    pub baseline: f32,
    /// User-space horizontal bounds of the public sample.
    pub span: [f32; 2],
}

/// One atomic replacement unit and its public layout evidence.
///
/// Geometry in painted paths or surviving text may already reflect upstream
/// authoring decisions. The audit codes describe those unresolved dependencies.
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutSlot {
    /// All glyphs in the segment or paragraph, in execution order.
    pub unit: Vec<GlyphId>,
    /// Left, right, top, bottom in PDF user space.
    pub container: [f32; 4],
    /// Origin of the container.
    pub provenance: ContainerProvenance,
    /// Representative alignment model for the available evidence.
    pub alignment: Alignment,
    /// Models consistent with the public samples, in deterministic order.
    pub competing_models: Vec<Alignment>,
    /// Public samples used for alignment inference.
    pub evidence: Vec<LayoutRow>,
    /// Left padding in user space, quantized in the layout frame.
    pub padding_left: f32,
    /// Right padding in user space, quantized in the layout frame.
    pub padding_right: f32,
    /// Public baseline anchors, from top to bottom. An empty list means that
    /// no independent anchor is available for this block.
    pub baselines: Vec<f32>,
    /// Public line pitch in user space, if established.
    pub line_pitch: Option<f32>,
    /// Modal public style or explicit field default, if established.
    pub style: Option<LayoutStyle>,
    /// Conservative audit codes in deterministic order.
    pub risks: Vec<LeakAudit>,
    /// Writing direction in user space. Container, padding, baselines and
    /// evidence are measured along it and along its left normal.
    pub direction: [f32; 2],
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Bounds {
    l: f32,
    r: f32,
    t: f32,
    b: f32,
}

impl Bounds {
    fn from_rect([l, b, r, t]: [f32; 4]) -> Option<Self> {
        ([l, b, r, t].into_iter().all(|v| v.is_finite() && v.abs() <= 1.0e9)
            && l < r && b < t).then_some(Self { l, r, t, b })
    }

    fn of(points: &[Point]) -> Option<Self> {
        let p = points.first()?;
        let (mut l, mut r, mut t, mut b) = (p.x, p.x, p.y, p.y);
        for p in points {
            if !p.x.is_finite() || !p.y.is_finite() {
                return None;
            }
            (l, r, t, b) = (l.min(p.x), r.max(p.x), t.max(p.y), b.min(p.y));
        }
        Self::from_rect([l, b, r, t])
    }

    fn unscale(self, scale: f32) -> Self {
        Self { l: self.l / scale, r: self.r / scale, t: self.t / scale, b: self.b / scale }
    }

    fn width(self) -> f32 { self.r - self.l }
    fn height(self) -> f32 { self.t - self.b }
    fn area(self) -> f32 { self.width() * self.height() }
    fn contains(self, p: Point) -> bool {
        p.x >= self.l - EPS && p.x < self.r + EPS && p.y >= self.b - EPS && p.y < self.t + EPS
    }

    fn intersection(self, other: Self) -> Option<Self> {
        Self::from_rect([self.l.max(other.l), self.b.max(other.b), self.r.min(other.r), self.t.min(other.t)])
    }

    fn cmp(self, other: Self) -> std::cmp::Ordering {
        self.l.total_cmp(&other.l)
            .then(self.r.total_cmp(&other.r))
            .then(other.t.total_cmp(&self.t))
            .then(other.b.total_cmp(&self.b))
    }
}

// A writing frame: x runs along the text direction `u`, y along its left
// normal. Quarter turns keep axis-aligned boxes axis-aligned.
#[derive(Clone, Copy)]
struct Frame {
    u: Point,
    quarter: bool,
    scale: f32,
}

impl Frame {
    fn of(m: &Matrix) -> i32 {
        let degrees = m.b.atan2(m.a).to_degrees();
        let quarter = (degrees / 90.0).round() * 90.0;
        let key = if (degrees - quarter).abs() <= 2.0 { quarter } else { degrees.round() };
        (key as i32).rem_euclid(360)
    }

    fn new(key: i32, scale: f32) -> Self {
        let (x, y) = match key {
            0 => (1.0, 0.0),
            90 => (0.0, 1.0),
            180 => (-1.0, 0.0),
            270 => (0.0, -1.0),
            _ => ((key as f32).to_radians().cos(), (key as f32).to_radians().sin()),
        };
        Self { u: Point { x, y }, quarter: key % 90 == 0, scale }
    }

    fn point(self, p: Point) -> Point {
        Point { x: p.x * self.u.x + p.y * self.u.y, y: p.y * self.u.x - p.x * self.u.y }
    }

    fn coordinate(self, p: Point) -> Point {
        let p = self.point(p);
        Point { x: p.x / self.scale, y: p.y / self.scale }
    }

    fn bounds(self, b: Bounds) -> Bounds {
        let corners = [(b.l, b.b), (b.r, b.b), (b.r, b.t), (b.l, b.t)].map(|(x, y)| self.point(Point { x, y }));
        Bounds::of(&corners).unwrap_or(b)
    }

    fn upright(self, m: &Matrix) -> bool {
        let (a, b) = (self.point(Point { x: m.a, y: m.b }), self.point(Point { x: m.c, y: m.d }));
        a.x > 0.0 && b.y > 0.0 && a.y.abs() <= a.x * 0.01 && b.x.abs() <= b.y * 0.01
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Region {
    Field(usize),
    Cell(usize),
    Clip(usize),
    Rail(usize),
    Page,
    Column(usize),
    Side(usize),
}

#[derive(Clone, Copy)]
struct Glyph {
    origin: Point,
    end: f32,
    size: f32,
    index: usize,
    hit: bool,
}

#[derive(Debug, Clone)]
struct Line {
    y: f32,
    left: f32,
    right: f32,
    size: f32,
    glyphs: Vec<usize>,
    affected: bool,
    tainted: bool,
    shadowed: bool,
}

struct Unit {
    region: Region,
    lines: Vec<Line>,
}

impl Unit {
    fn affected(&self) -> bool {
        self.lines.iter().any(|line| line.affected)
    }
}

struct RegionMap<'a> {
    trace: &'a PageTrace,
    cells: Vec<Cell>,
    clips: Vec<Option<Bounds>>,
    page: Bounds,
    fields: Vec<Bounds>,
    columns: Vec<(Region, Bounds)>,
    surfaces: BTreeMap<&'a [usize], usize>,
    frame: Frame,
}

impl RegionMap<'_> {
    fn x(&self, index: usize) -> f32 {
        let m = self.trace.glyphs[index].glyph.rendering_matrix;
        self.frame.coordinate(Point { x: m.e, y: m.f }).x
    }

    fn baseline(&self, index: usize) -> f32 {
        let g = &self.trace.glyphs[index];
        self.frame.coordinate(g.ctm.transform_point(g.glyph.text_matrix.e, g.glyph.text_matrix.f)).y
    }

    fn advance(&self, index: usize) -> f32 {
        self.frame.coordinate(self.trace.glyphs[index].glyph.advance).x
    }

    fn scale(&self, index: usize) -> f32 {
        let m = self.trace.glyphs[index].glyph.rendering_matrix;
        self.frame.coordinate(Point { x: m.a, y: m.b }).x
    }

    fn render_point(&self, index: usize) -> Point {
        let m = self.trace.glyphs[index].glyph.rendering_matrix;
        self.frame.coordinate(Point { x: m.e, y: m.f })
    }

    fn region(&self, index: usize, origin: Point) -> Result<Region> {
        let g = &self.trace.glyphs[index];
        for depth in 1..=g.glyph.id.path.len() {
            let Some(&surface) = self.surfaces.get(&g.glyph.id.path[..depth]) else { continue };
            match &self.trace.surfaces[surface].kind {
                SurfaceKind::Annotation { annot_index, .. } => {
                    return Ok(self.trace.containers.iter().position(|c| c.annotation_index == *annot_index)
                        .map_or(Region::Side(surface), Region::Field));
                }
                SurfaceKind::Form => {}
                _ => return Ok(Region::Side(surface)),
            }
        }
        // Page content belongs to a widget only strictly inside its rectangle;
        // widget appearances are routed by surface identity above.
        if let Some(i) = self.fields.iter().position(|b| origin.x > b.l && origin.x < b.r && origin.y > b.b && origin.y < b.t) {
            return Ok(Region::Field(i));
        }
        if let Some(i) = self.cells.iter().position(|c| c.bounds.contains(origin)) {
            return Ok(Region::Cell(i));
        }
        if let Some(i) = g.clip {
            let rect = self.clips.get(i).ok_or_else(|| invalid("invalid glyph clip index"))?;
            if rect.is_some_and(|b| b.contains(origin) && b.area() < self.page.area() * 0.95) {
                return Ok(Region::Clip(i));
            }
        }
        Ok(Region::Page)
    }
}

// Paint and the first root text show must agree on a shared coordinate scale.
// A local transform used only for painting should not change text layout.
fn layout_scale(trace: &PageTrace) -> f32 {
    let mut matrices = trace.geometry.iter().filter(|paint| paint.source.path.is_empty())
        .map(|paint| paint.source.ctm);
    let Some(first) = matrices.next() else { return 1.0 };
    let uniform = |m: Matrix| m.a == first.a && m.d == first.a && m.b == 0.0 && m.c == 0.0;
    let first_text = trace.glyphs.iter().find(|g| g.glyph.id.path.is_empty());
    if first.a.is_normal() && first.a > 0.0 && uniform(first) && matrices.all(uniform)
        && first_text.is_some_and(|text| uniform(text.ctm))
    {
        first.a
    } else {
        1.0
    }
}

pub(super) fn recover(trace: &PageTrace, affected: &[GlyphId]) -> Result<Vec<LayoutSlot>> {
    Ok(recover_units(trace, affected)?.into_iter().map(|(slot, _)| slot).collect())
}

/// Recover slots with their actual source line counts.
pub(super) fn recover_units(trace: &PageTrace, affected: &[GlyphId]) -> Result<Vec<(LayoutSlot, usize)>> {
    if affected.is_empty() {
        return Ok(Vec::new());
    }
    let (_, _, w, h) = trace.page_geometry.rect;
    let tx = &trace.page_geometry.page_to_user;
    let page = Bounds::of(&[tx.transform_point(0.0, 0.0), tx.transform_point(w, h)])
        .ok_or_else(|| invalid("invalid page bounds"))?;
    let scale = layout_scale(trace);
    let normalized = page.unscale(scale);
    let (page, scale) = match Bounds::from_rect([normalized.l, normalized.b, normalized.r, normalized.t]) {
        Some(bounds) => (bounds, scale),
        None => (page, 1.0),
    };
    let clips = grid::clip_boxes(trace, page, scale)?;
    let cells = grid::cells(trace, page, &clips, scale)?;
    let fields: Vec<_> = trace.containers.iter().map(|c| Bounds::from_rect(c.rect)
        .map(|bounds| bounds.unscale(scale)).ok_or_else(|| invalid("invalid field rectangle"))).collect::<Result<_>>()?;

    let mut wanted: BTreeSet<_> = affected.iter().collect();
    let hits: Vec<_> = trace.glyphs.iter().map(|g| wanted.remove(&g.glyph.id)).collect();
    if !wanted.is_empty() {
        return Err(Error::InvalidOperation("Maya layout selection contains an unknown glyph ID".into()));
    }

    // Each writing direction is laid out on its own, in its own frame.
    let frames: Vec<_> = trace.glyphs.iter().map(|g| Frame::of(&g.glyph.rendering_matrix)).collect();
    let keys: BTreeSet<_> = frames.iter().zip(&hits).filter(|(_, hit)| **hit).map(|(key, _)| *key).collect();
    let mut slots = Vec::new();
    for key in keys {
        let frame = Frame::new(key, scale);
        let map = RegionMap {
            trace, frame, page: frame.bounds(page), columns: Vec::new(),
            cells: cells.iter().map(|c| Cell { bounds: frame.bounds(c.bounds), interior: frame.bounds(c.interior), ..*c }).collect(),
            clips: clips.iter().map(|c| c.map(|b| frame.bounds(b))).collect(),
            fields: fields.iter().map(|&b| frame.bounds(b)).collect(),
            surfaces: trace.surfaces.iter().enumerate().map(|(i, s)| (s.path.as_ref(), i)).collect(),
        };
        let inside: Vec<_> = frames.iter().map(|&k| k == key).collect();
        let hits: Vec<_> = hits.iter().zip(&inside).map(|(hit, inside)| *hit && *inside).collect();
        slots.extend(layout(map, &hits, &inside)?);
    }
    slots.sort_by_key(|(first, _, _)| *first);
    Ok(slots.into_iter().map(|(_, slot, lines)| (slot, lines)).collect())
}

fn layout(mut map: RegionMap<'_>, hits: &[bool], inside: &[bool]) -> Result<Vec<(usize, LayoutSlot, usize)>> {
    let trace = map.trace;
    let page = map.page;
    let mut locations = Vec::with_capacity(trace.glyphs.len());
    for (index, g) in trace.glyphs.iter().enumerate() {
        if hits[index] || !g.glyph.visible || !inside[index] {
            locations.push(None);
            continue;
        }
        let origin = Point { x: map.x(index), y: map.baseline(index) };
        let end = if g.glyph.unicode.trim().is_empty() { origin.x } else { origin.x + map.advance(index) };
        let m = g.glyph.rendering_matrix;
        let size = m.c.hypot(m.d) / map.frame.scale;
        let at = map.render_point(index);
        if [origin.x, origin.y, at.y, size, end].iter().any(|n| !n.is_finite() || n.abs() > 1.0e9) {
            return Err(invalid("invalid public glyph location"));
        }
        let region = map.region(index, at)?;
        locations.push(Some((region, Glyph { origin, end, size, index, hit: false })));
    }

    // The entry pen of the first affected glyph on a text line is set by
    // public positioning alone. Every later glyph on that line, affected or
    // public, sits at an offset that depends on the secret's advances, so it
    // is routed by that entry pen until the next positioning operator.
    let mut groups = BTreeMap::<Region, Vec<Glyph>>::new();
    let mut anchor: Option<(&[usize], Matrix, Matrix, Region, Point)> = None;
    let mut anchored = vec![false; trace.glyphs.len()];
    for (index, g) in trace.glyphs.iter().enumerate() {
        if !inside[index] {
            continue;
        }
        let line = (&g.glyph.id.path[..], g.glyph.line_matrix, g.ctm);
        if anchor.is_some_and(|(path, tlm, ctm, _, _)| (path, tlm, ctm) != line) {
            anchor = None;
        }
        if hits[index] {
            let (region, origin) = match anchor {
                Some((_, _, _, region, origin)) => (region, origin),
                None => {
                    let at = map.render_point(index);
                    let origin = Point { x: at.x, y: map.baseline(index) };
                    if [at.x, at.y, origin.y].iter().any(|n| !n.is_finite() || n.abs() > 1.0e9) {
                        return Err(invalid("invalid text-line location"));
                    }
                    let region = map.region(index, at)?;
                    anchor = Some((line.0, line.1, line.2, region, origin));
                    (region, origin)
                }
            };
            locations[index] = Some((region, Glyph { origin, end: origin.x, size: 0.0, index, hit: true }));
        } else if let (Some((_, _, _, region, origin)), Some((_, glyph))) = (anchor, locations[index]) {
            locations[index] = Some((region, Glyph { origin, end: origin.x, ..glyph }));
            anchored[index] = true;
        }
        if let Some((region, location)) = locations[index] {
            groups.entry(region).or_default().push(location);
        }
    }

    let mut units = Vec::new();
    let mut unboxed = Vec::new();
    for (region, glyphs) in groups {
        let lines = lines(glyphs);
        if region == Region::Page {
            unboxed = lines;
        } else if let Some(bounds) = match region {
            Region::Cell(i) => Some(map.cells[i].interior),
            Region::Clip(i) => map.clips[i].filter(|b| b.width() >= page.width() * 0.5 && b.height() > 45.0),
            _ => None,
        } {
            let rows: Vec<_> = lines.into_iter().map(|line| split_public(line, &locations)).collect();
            let evidence_rows: Vec<_> = rows.iter().map(|row| public_part(trace, row, hits, &locations)).collect();
            let columns = columns::split(bounds, evidence_rows.iter().map(Vec::as_slice));
            let cuts: Vec<_> = columns.iter().map(|cut| (cut.x, Some(*cut))).collect();
            let rows = rows.into_iter().map(|row| split_at_cuts(row, &locations, &cuts)).collect();
            add_columns(&mut map, region, bounds, rows, columns, hits, &mut units);
        } else {
            let mut lines = lines;
            shade(&mut lines, hits);
            if matches!(region, Region::Cell(_) | Region::Field(_))
                || matches!(region, Region::Clip(i) if map.clips[i].is_some_and(|b| b.height() <= 45.0))
            {
                units.push(Unit { region, lines });
            } else {
                units.extend(paragraphs(region, lines));
            }
        }
    }

    let rows: Vec<_> = unboxed.into_iter().map(|line| {
        let split = split_public(line, &locations);
        let affected = split.iter().any(|part| part.affected);
        (split, affected)
    }).collect();
    // Public rail fitting uses multi-column rows and leaves out every affected
    // row. In prose a surviving word on a tainted line is never a rail sample.
    let rails = evidence::rails(page, rows.iter().filter(|(lines, hit)| !hit && lines.len() >= 2)
        .flat_map(|(lines, _)| lines.iter()));
    let evidence_rows: Vec<_> = rows.iter().map(|(row, _)| public_part(trace, row, hits, &locations)).collect();
    let columns = columns::split(page, evidence_rows.iter().map(Vec::as_slice));
    let cuts: Vec<_> = columns.iter().map(|cut| (cut.x, Some(*cut)))
        .chain(rails.iter().filter_map(evidence::Rail::start_edge).map(|x| (x, None))).collect();
    let rows: Vec<_> = rows.into_iter().map(|(row, hit)| (split_at_cuts(row, &locations, &cuts), hit)).collect();
    let mut prose = Vec::new();
    for (row, tainted) in rows {
        let mut leftovers = Vec::new();
        for mut line in row {
            line.tainted = tainted;
            if let Some(index) = evidence::rail_for(&rails, &line) {
                units.push(Unit { region: Region::Rail(index), lines: vec![line] });
            } else {
                leftovers.push(line);
            }
        }
        if !leftovers.is_empty() {
            prose.push(leftovers);
        }
    }
    add_columns(&mut map, Region::Page, page, prose, columns, hits, &mut units);

    // Alignment models use complete public units. Public prefixes can
    // supply a tentative start when the complete rows are inconclusive.
    let public = Evidence::new(&map, &units, &rails, hits, &anchored);
    Ok(units.iter().filter(|unit| unit.affected()).map(|unit| {
        let first = unit.lines.iter().flat_map(|line| &line.glyphs).copied().min().unwrap_or(0);
        (first, slot(&map, unit, &public, &rails, hits, &anchored), unit.lines.len())
    }).collect())
}

fn add_columns(
    map: &mut RegionMap<'_>, parent: Region, bounds: Bounds, rows: Vec<Vec<Line>>,
    cuts: Vec<columns::Cut>, hits: &[bool], units: &mut Vec<Unit>,
) {
    let mut created = BTreeMap::<(i64, i64), usize>::new();
    let mut groups = BTreeMap::<Region, Vec<Line>>::new();
    for row in rows {
        let tainted = row.iter().any(|line| line.affected || line.tainted);
        for mut line in row {
            line.tainted = tainted;
            let active = || cuts.iter().filter(|cut| cut.active(line.y));
            let l = active().map(|cut| cut.x).filter(|&x| x <= line.left + EPS).fold(bounds.l, f32::max);
            let r = active().map(|cut| cut.x).filter(|&x| x >= line.right - EPS).fold(bounds.r, f32::min);
            let region = if l <= bounds.l && r >= bounds.r {
                parent
            } else {
                let key = ((l * 4.0).round() as i64, (r * 4.0).round() as i64);
                let index = *created.entry(key).or_insert_with(|| {
                    map.columns.push((parent, Bounds { l, r, ..bounds }));
                    map.columns.len() - 1
                });
                Region::Column(index)
            };
            let lines = groups.entry(region).or_default();
            if let Some(previous) = lines.last_mut().filter(|last| last.y == line.y) {
                previous.left = previous.left.min(line.left);
                previous.right = previous.right.max(line.right);
                previous.glyphs.extend(line.glyphs);
                previous.affected |= line.affected;
            } else {
                lines.push(line);
            }
        }
    }
    for (region, mut lines) in groups {
        shade(&mut lines, hits);
        if cuts.is_empty() && matches!(parent, Region::Cell(_)) {
            units.push(Unit { region, lines });
        } else {
            units.extend(paragraphs(region, lines));
        }
    }
}

fn lines(mut glyphs: Vec<Glyph>) -> Vec<Line> {
    glyphs.sort_by(|a, b| b.origin.y.total_cmp(&a.origin.y).then(a.origin.x.total_cmp(&b.origin.x)));
    let mut result: Vec<Line> = Vec::new();
    for g in glyphs {
        if let Some(line) = result.last_mut().filter(|line| (line.y - g.origin.y).abs() <= 0.8) {
            line.left = line.left.min(g.origin.x.min(g.end));
            line.right = line.right.max(g.origin.x.max(g.end));
            if line.size == 0.0 {
                line.size = g.size;
            }
            line.affected |= g.hit;
            line.glyphs.push(g.index);
        } else {
            result.push(Line {
                y: g.origin.y, left: g.origin.x.min(g.end), right: g.origin.x.max(g.end),
                size: g.size, glyphs: vec![g.index], affected: g.hit, tainted: false, shadowed: false,
            });
        }
    }
    result
}

fn split_public(line: Line, locations: &[Option<(Region, Glyph)>]) -> Vec<Line> {
    if line.affected { vec![line] } else { split_line(line, locations) }
}

// The public part of a row: all of it when nothing is affected, otherwise
// the glyphs shown before the first affected glyph. Their positions are set
// before any affected advance, so they cannot depend on the secret. The last
// run is marked open: the line goes on past it by a secret-dependent amount.
fn public_part(trace: &PageTrace, row: &[Line], hits: &[bool], locations: &[Option<(Region, Glyph)>]) -> Vec<Line> {
    if row.iter().all(|line| !line.affected) {
        return row.to_vec();
    }
    let Some(first_hit) = row.iter().flat_map(|line| line.glyphs.iter().copied()).filter(|&i| hits[i]).min() else {
        return Vec::new();
    };
    let prefix: Vec<usize> = row.iter().flat_map(|line| line.glyphs.iter().copied())
        .filter(|&i| i < first_hit && !hits[i] && locations[i].is_some()
            && !trace.glyphs[i].glyph.unicode.trim().is_empty()).collect();
    if prefix.is_empty() {
        return Vec::new();
    }
    let size = row.iter().map(|line| line.size).fold(0.0, f32::max);
    let line = Line { y: row[0].y, left: 0.0, right: 0.0, size, glyphs: prefix, affected: false, tainted: false, shadowed: false };
    let mut runs = split_line(line, locations);
    if let Some(open) = runs.last_mut() {
        open.tainted = true;
    }
    runs
}

// An affected line keeps its glyphs together unless a cut established by
// public rows falls inside one of its gaps. Gaps next to affected glyphs
// depend on the secret's width, so they never split a line on their own.
fn split_at_cuts(row: Vec<Line>, locations: &[Option<(Region, Glyph)>], cuts: &[(f32, Option<columns::Cut>)]) -> Vec<Line> {
    if row.len() != 1 || !row[0].affected || cuts.is_empty() {
        return row;
    }
    let mut result: Vec<Line> = Vec::new();
    for run in split_line(row.into_iter().next().unwrap(), locations) {
        match result.last_mut() {
            Some(previous) if !cuts.iter().any(|&(x, band)| band.is_none_or(|b| b.active(run.y)) && x > previous.right && x <= run.left + EPS) => {
                previous.right = previous.right.max(run.right);
                previous.glyphs.extend(run.glyphs);
                previous.affected |= run.affected;
            }
            _ => result.push(run),
        }
    }
    result
}

fn split_line(line: Line, locations: &[Option<(Region, Glyph)>]) -> Vec<Line> {
    let mut glyphs: Vec<_> = line.glyphs.iter().filter_map(|&i| locations[i].map(|(_, glyph)| glyph)).collect();
    glyphs.sort_by(|a, b| a.origin.x.total_cmp(&b.origin.x));
    let mut result: Vec<Line> = Vec::new();
    for glyph in glyphs {
        let x = glyph.origin.x;
        let end = glyph.end;
        if let Some(run) = result.last_mut().filter(|run| x - run.right <= (line.size * 0.9).max(8.0)) {
            run.right = run.right.max(end);
            run.glyphs.push(glyph.index);
            run.affected |= glyph.hit;
        } else {
            result.push(Line {
                y: line.y, left: x.min(end), right: x.max(end), size: line.size,
                glyphs: vec![glyph.index], affected: glyph.hit, tainted: false, shadowed: false,
            });
        }
    }
    result
}

// A public line below an affected line and shown after it may be a wrapped
// tail whose existence depends on the secret's width. Wrapping cannot pass
// another affected line or a change of size, so the walk stops there. Such
// lines are replacement coverage only: never evidence, never a link.
fn shade(lines: &mut [Line], hits: &[bool]) {
    for at in 0..lines.len() {
        let (head, rest) = lines.split_at_mut(at + 1);
        let affected = &head[at];
        let Some(hit) = affected.glyphs.iter().copied().filter(|&i| hits[i]).min() else { continue };
        for line in rest {
            let size = affected.size.max(line.size);
            if line.affected || (affected.size > 0.0 && line.size > 0.0 && (affected.size - line.size).abs() > size * 0.2) {
                break;
            }
            line.shadowed |= line.glyphs.iter().any(|&i| i > hit);
        }
    }
}

fn paragraphs(region: Region, lines: Vec<Line>) -> Vec<Unit> {
    let mut units: Vec<Unit> = Vec::new();
    for line in lines {
        if let Some(previous) = units.last_mut().filter(|unit| unit.lines.last().is_some_and(|last| {
            let pitch = last.y - line.y;
            let size = last.size.max(line.size);
            let size = if size > 0.0 { size } else { 10.0 };
            (line.shadowed || !last.shadowed)
                && pitch > 0.8 && pitch <= (size * 1.55).max(12.0)
                && (last.size == 0.0 || line.size == 0.0 || (last.size - line.size).abs() <= size * 0.2)
                && ((last.left - line.left).abs() <= size * 4.5
                    || (!last.affected && !line.affected
                        && ((last.right - line.right).abs() <= size * 0.5
                            || ((last.left + last.right) - (line.left + line.right)).abs() <= size)))
        })) {
            previous.lines.push(line);
        } else {
            units.push(Unit { region, lines: vec![line] });
        }
    }
    units
}

// A line carries placement evidence when it is affected or shows visible
// public ink; leading blank lines are coverage only.
fn occupied(trace: &PageTrace, line: &Line, hits: &[bool]) -> bool {
    line.affected || line.glyphs.iter().any(|&i| !hits[i] && !trace.glyphs[i].glyph.unicode.trim().is_empty())
}

fn public_start(map: &RegionMap<'_>, line: &Line, hits: &[bool]) -> Option<f32> {
    // Only a prefix in execution order is usable. The positioned tail
    // can depend on the advances of glyphs that are being replaced.
    let first_hit = line.glyphs.iter().copied().filter(|&i| hits[i]).min();
    line.glyphs.iter().copied().filter(|&i| first_hit.is_none_or(|hit| i < hit))
        .filter(|&i| !map.trace.glyphs[i].glyph.unicode.trim().is_empty())
        .map(|i| map.x(i))
        .min_by(f32::total_cmp)
}

// With no visible prefix, the first affected glyph supplies the entry pen.
fn line_entry(map: &RegionMap<'_>, line: &Line, hits: &[bool]) -> Option<f32> {
    let first_hit = line.glyphs.iter().copied().filter(|&i| hits[i]).min()?;
    public_start(map, line, hits).is_none().then(|| map.x(first_hit))
}

// The start a line pins independently of the secret: the leading prefix of
// an affected line, or a public line shown entirely before the unit's first
// affected glyph.
fn line_start(map: &RegionMap<'_>, line: &Line, unit_hit: Option<usize>, hits: &[bool], anchored: &[bool]) -> Option<f32> {
    if line.affected {
        public_start(map, line, hits).filter(|_| prefix_leads(map, line, hits, anchored))
    } else if unit_hit.is_none_or(|hit| line.glyphs.iter().all(|&i| i < hit)) {
        public_start(map, line, hits)
    } else {
        None
    }
}

// The public prefix pins the line start only when it is shown left to right
// up to the secret's entry pen and no independently positioned public ink on
// the line lies left of it. Ink placed after the secret is never consulted.
fn prefix_leads(map: &RegionMap<'_>, line: &Line, hits: &[bool], anchored: &[bool]) -> bool {
    let Some(first_hit) = line.glyphs.iter().copied().filter(|&i| hits[i]).min() else { return false };
    let x = |i: usize| map.x(i);
    let mut prefix: Vec<usize> = line.glyphs.iter().copied().filter(|&i| i < first_hit).collect();
    prefix.sort_unstable();
    let ordered = prefix.windows(2).all(|pair| x(pair[0]) <= x(pair[1]) + EPS)
        && prefix.last().is_some_and(|&last| x(last) <= x(first_hit) + EPS);
    let Some(&lead) = prefix.first() else { return false };
    ordered && line.glyphs.iter().copied().filter(|&i| i > first_hit && !hits[i] && !anchored[i])
        .all(|i| map.trace.glyphs[i].glyph.unicode.trim().is_empty() || x(i) >= x(lead) - EPS)
}

fn slot(
    map: &RegionMap<'_>, unit: &Unit, public: &Evidence<'_>, rails: &[evidence::Rail], hits: &[bool],
    anchored: &[bool],
) -> LayoutSlot {
    use ContainerProvenance as P;
    let (bounds, provenance, field) = match unit.region {
        Region::Field(i) => {
            let field = &map.trace.containers[i];
            let kind = if field.kind == "FreeText" { P::FreeText } else { P::AcroForm };
            (map.fields[i], kind, Some(field))
        }
        Region::Cell(i) => (map.cells[i].interior, map.cells[i].provenance, None),
        Region::Clip(i) => {
            let provenance = if map.trace.clips[i].implicit_bbox { P::FormBBox } else { P::Clip };
            (map.clips[i].unwrap_or(map.page), provenance, None)
        }
        Region::Rail(i) => (rails[i].bounds, P::PublicRowRail, None),
        Region::Column(i) => {
            let (parent, bounds) = map.columns[i];
            let provenance = match parent {
                Region::Cell(index) => map.cells[index].provenance,
                Region::Clip(index) if map.trace.clips[index].implicit_bbox => P::FormBBox,
                Region::Clip(_) => P::Clip,
                _ => P::PageMargin,
            };
            (bounds, provenance, None)
        }
        Region::Page | Region::Side(_) => (map.page, P::PageMargin, None),
    };
    let samples = public.samples(unit.region);
    let mut style = public.style(unit.region, &samples);
    let unit_hit = unit.lines.iter().flat_map(|line| &line.glyphs).copied().filter(|&i| hits[i]).min();
    let independent: Vec<&Line> = unit.lines.iter()
        .filter(|line| !line.shadowed && occupied(map.trace, line, hits)).collect();
    let first = independent.first().copied().unwrap_or(&unit.lines[0]);
    let mut fit = public.fit(unit.region, bounds, first.y, &samples);
    let is_cell = matches!(unit.region, Region::Cell(_));
    let table_start = public.start_table_padding(unit.region);
    let column_start = table_start.is_some_and(|pad| {
        let entry = line_entry(map, first, hits).map(|x| x - bounds.l);
        public.column_starts_at(unit.region, pad, entry)
    });
    if let Some(field) = field {
        apply_field(field, &mut fit, &mut style, map.frame.scale);
    } else {
        // Centred samples can come from a different row population than the
        // starts other rows of the same table column pin independently.
        if is_cell && fit.alignment == Alignment::Center && !fit.tagged {
            if let Some(pad) = public.peer_start(unit.region, bounds, first.y) {
                fit.alignment = Alignment::Start;
                fit.padding[0] = pad;
                fit.inconsistent = true;
            }
        }
        let mut prefix = None;
        if fit.alignment == Alignment::Start || fit.models.is_empty() {
            prefix = line_start(map, first, unit_hit, hits, anchored).or_else(|| {
                (fit.models.is_empty() && !fit.local).then(|| public.nearby_start(unit.region, bounds, first.y)).flatten()
            });
            if let Some(prefix) = prefix {
                let pad = prefix - bounds.l;
                if (0.0..=bounds.width()).contains(&pad) && (fit.alignment != Alignment::Start || (fit.padding[0] - pad).abs() > 1.0) {
                    fit.alignment = Alignment::Start;
                    fit.padding[0] = (pad * 4.0).round() / 4.0;
                    fit.inconsistent = true;
                }
            }
        }
        // With no public evidence at all, a centred cell is the weaker guess
        // to be wrong by; the slot stays ambiguous.
        if is_cell && prefix.is_none() && fit.models.is_empty() && fit.evidence.is_empty()
            && fit.alignment == Alignment::Start && fit.padding == [0.0, 0.0]
            && !column_start
        {
            fit.alignment = Alignment::Center;
        }
    }

    let (baselines, line_pitch) = public.vertical(unit.region, bounds, &samples, style.as_ref());
    let mut risks = Vec::new();
    if matches!(provenance, P::FilledCell | P::StrokedGridCell)
        && public.possible_autofit(bounds, fit.padding, &samples)
    {
        risks.push(LeakAudit::PossibleAutofitColumn);
    }
    if baselines.len() > 1 || samples.iter().any(|sample| sample.is_continuation()) {
        risks.push(LeakAudit::ParagraphLineCountDelta);
    }
    if public.has_right_neighbor(bounds, &baselines, fit.padding[0], &samples) {
        risks.extend([LeakAudit::UnboxedRightNeighbor, LeakAudit::MultiStopTabJump]);
    }
    // A start pinned by public ink needs no alignment guess: a public prefix
    // on the same line, a public continuation line in a block whose public
    // first lines share its edge, a tagged alignment two public rows back, or
    // a cell in a table whose public columns all start at the same padding.
    // A prefix alone never pins the start: the authoring application may
    // have centred the whole line, secret included. Two complete public lines,
    // a public rail or two other lines' own prefixes must share that start.
    let start = bounds.l + fit.padding[0];
    let inliers = fit.evidence.iter().filter(|s| (s.left_inset() - fit.padding[0]).abs() <= 1.0).count();
    let starts_at = |line: &&Line| line_start(map, line, unit_hit, hits, anchored).is_some_and(|x| (x - start).abs() <= 1.0);
    let start_aligned = matches!(fit.alignment, Alignment::Start | Alignment::Justified);
    if !map.frame.quarter {
        risks.push(LeakAudit::UnsupportedOrientation);
    }
    let upright = map.frame.quarter && unit.lines.iter().flat_map(|line| &line.glyphs)
        .all(|&i| map.frame.upright(&map.trace.glyphs[i].glyph.rendering_matrix));
    // In a cell with room for several lines, internal gutters can mark
    // separate blocks even where no gutter crosses the current baseline.
    let subdivided_block = is_cell
        && line_pitch.is_some_and(|pitch| pitch > 0.0 && bounds.height() >= 3.0 * pitch)
        && map.columns.iter().any(|&(parent, _)| parent == unit.region);
    let shared = samples.iter().filter(|s| (s.left_inset() - fit.padding[0]).abs() <= 1.0).count() >= 2
        || rails.iter().filter_map(evidence::Rail::start_edge).any(|x| (x - start).abs() <= 1.0)
        || public.pooled_prefixes(unit.region, bounds, first.y, !subdivided_block).iter()
            .filter(|&&(_, x)| (x - start).abs() <= 2.0 * EPS).count() >= 2;
    let locked = upright && ((start_aligned && first.affected && starts_at(&first) && shared)
        || (start_aligned && independent.len() >= 2 && inliers >= 2 && !fit.inconsistent
            && independent[1..].iter().any(starts_at)
            && samples.iter().filter(|s| s.is_continuation()).count() >= 2
            && samples.iter().all(|s| (s.left_inset() - fit.padding[0]).abs() <= 1.0))
        || (fit.tagged && inliers >= 2)
        || (fit.alignment == Alignment::Start && fit.evidence.len() <= 1 && inliers == fit.evidence.len()
            && (inliers == 1 || column_start)
            && table_start.is_some_and(|left| (left - fit.padding[0]).abs() <= 0.25)));
    if !locked && (matches!(provenance, P::PageMargin | P::Clip | P::FormBBox)
        || matches!(unit.region, Region::Column(_)))
    {
        risks.push(LeakAudit::NoIndependentContainer);
    }
    let unmatched_cell = is_cell && !fit.tagged && !starts_at(&first)
        && !fit.evidence.is_empty()
        && !fit.evidence.iter().any(|sample| sample.comparable_height(bounds));
    if !locked && (unmatched_cell || fit.inconsistent || fit.models.len() != 1 || fit.evidence.len() < 2
        || (matches!(unit.region, Region::Cell(_)) && fit.alignment == Alignment::Center && fit.evidence.len() < 3))
    {
        risks.push(LeakAudit::AmbiguousAlignment);
    }
    let mut ids: Vec<_> = unit.lines.iter().flat_map(|line| &line.glyphs).copied().collect();
    ids.sort_unstable();
    let scale = map.frame.scale;
    let evidence = fit.evidence.iter().map(|s| LayoutRow {
        baseline: s.line.y * scale, span: s.span().map(|x| x * scale),
    }).collect();
    LayoutSlot {
        unit: ids.into_iter().map(|i| map.trace.glyphs[i].glyph.id.clone()).collect(),
        container: [bounds.l, bounds.r, bounds.t, bounds.b].map(|x| x * scale), provenance,
        alignment: fit.alignment.in_user_space(scale),
        competing_models: fit.models.into_iter().map(|model| model.in_user_space(scale)).collect(),
        evidence,
        padding_left: fit.padding[0] * scale, padding_right: fit.padding[1] * scale,
        baselines: baselines.into_iter().map(|y| y * scale).collect(),
        line_pitch: line_pitch.map(|pitch| pitch * scale),
        style: style.map(|style| LayoutStyle { size: style.size * scale, ..style }),
        risks, direction: [map.frame.u.x, map.frame.u.y],
    }
}

fn apply_field(
    field: &Container, fit: &mut AlignmentFit<'_>, style: &mut Option<LayoutStyle>, scale: f32,
) {
    fit.alignment = match field.quadding {
        Some(1) => Alignment::Center,
        Some(2) => Alignment::End,
        _ => Alignment::Start,
    };
    fit.models = vec![fit.alignment.clone()];
    fit.evidence.clear();
    fit.padding = [0.0; 2];
    if let Some(da) = &field.default_appearance {
        if let (Some(font), Some(size)) = (&da.font, da.size.filter(|size| size.is_finite() && *size >= 0.0)) {
            *style = Some(LayoutStyle {
                font_resource: Some(font.clone()), font_object: None, size: size / scale,
                fill: da.color.clone().unwrap_or_else(|| Color::initial("DeviceGray")), render_mode: 0,
            });
        }
    }
}

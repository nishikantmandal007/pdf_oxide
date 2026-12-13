//! Glyph replacement. Trace evidence stays in planning, before excision.

pub(super) mod canonical;
mod fonts;
mod reflow;
mod stack;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::content::{Matrix, Operator, TextElement};
use crate::editor::DocumentEditor;
use crate::object::{Object, ObjectRef};
use crate::redaction::image_prune::invert_affine;
use crate::redaction::serialize::serialize_operator;
use crate::{Error, PdfDocument, Result};

use super::glyphs::{Color, GlyphId, GlyphRecord};
use super::layout::{self, Alignment, ContainerProvenance, LayoutSlot, LeakAudit};
use super::stream::{resolve, ContentStream, SurfaceKind};
use super::trace::{PageTrace, TraceGlyph};
use super::MayaDocument;
use fonts::{EncodedGlyph, FontCatalog, FontRun, PublicInventory, StagedFont};

/// One contiguous selection and its replacement text.
#[derive(Debug, Clone)]
pub struct Replacement {
    /// Source IDs from one slot unit in this session.
    pub affected: Vec<GlyphId>,
    /// Single-line replacement text. An empty string deletes the span.
    pub fake: String,
}

/// Font selected for a regenerated unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FontChoice {
    /// Original font with coverage established entirely by public shows.
    Embedded,
    /// Same PostScript face or a matching family and style, independently loaded.
    ExactSystem,
    /// A fallback face.
    Substitute,
}

/// A diagnostic about the replacement or its source layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReplacementKind {
    /// The slot required simple placement at the source text pen.
    SimplePlacement,
    /// Removal preserved the positions of public glyphs flowing after the selection.
    RemovalGeometryResidual,
    /// A selected span used multiple styles. Its first style was used for the fake.
    MixedStyle,
    /// A fallback font was selected.
    FontSubstituted,
    /// No supported face covers the clean text. The selected glyphs were removed.
    MissingGlyph,
    /// The replacement was clipped to its container.
    FakeOverflow,
    /// A text column would cross a fixed boundary after reflow.
    StackOverflow,
    /// The replacement uses fewer or more lines than the source.
    ParagraphLineCountDelta,
    /// The single-line fit used horizontal scaling.
    HorizontalCompression,
    /// The single-line fit reduced the font size.
    FontSizeReduction,
    /// The single-line fit wrapped the unit inside its public box.
    WrappedToFit,
    /// The authored baseline conflicts with the public container or a suspected autofit.
    NoIndependentBaseline,
    /// A retained subset assigns public text to nonstandard source font codes.
    RetainedFontEncoding,
    /// The source used a rectangular clip that was not carried into the new layer.
    PaintOrderOrClip,
    /// Selected text belonged to an annotation appearance or a structure
    /// element whose separate text attributes need independent sanitization.
    AssociatedTextResidual,
    /// An R2 layout audit finding.
    Layout(LeakAudit),
}

/// A diagnostic located by page and public slot bounds in PDF user space.
#[derive(Debug, Clone, PartialEq)]
pub struct ReplacementEntry {
    /// Zero-based page index.
    pub page: usize,
    /// Slot index on that page, in layout order.
    pub slot: usize,
    /// Left, right, top and bottom coordinates in the slot's writing frame.
    pub container: [f32; 4],
    /// Unit's writing direction in PDF user space.
    pub direction: [f32; 2],
    /// Diagnostic category.
    pub kind: ReplacementKind,
}

/// Replacement diagnostics and counts. Contains no input text.
#[derive(Debug, Default)]
pub struct ReplacementReport {
    /// Number of units regenerated, including deletions.
    pub slots_replaced: usize,
    /// Regenerated units that occupied one source line.
    pub single_line_units: usize,
    /// Regenerated units that occupied multiple source lines.
    pub multi_line_units: usize,
    /// Units whose selected glyphs were removed without regenerating the unit.
    pub slots_removed: usize,
    /// Requested glyphs accounted for by the verified rewrite.
    pub selected_glyphs_verified: usize,
    /// Number of units painted using each font source. Mixed units can use several sources.
    pub font_choices: BTreeMap<FontChoice, usize>,
    /// Layout, font and fit diagnostics.
    pub entries: Vec<ReplacementEntry>,
    /// Source font object IDs for which R1 reported residual font data.
    pub font_scrub_flags: Vec<u32>,
}

#[derive(Default)]
pub(super) struct ReplacementPlan {
    pub(super) pages: BTreeMap<usize, PagePlan>,
    fonts: FontCatalog,
}

impl ReplacementPlan {
    pub(super) fn stage_fonts(&mut self, editor: &mut DocumentEditor) -> Result<Vec<Option<StagedFont>>> {
        self.fonts.stage(editor)
    }
}

#[derive(Default)]
pub(super) struct PagePlan {
    streams: BTreeMap<Vec<usize>, Vec<Line>>,
    anchors: BTreeMap<Vec<usize>, BTreeMap<usize, [f32; 2]>>,
    pub(super) moved: HashMap<GlyphId, f32>,
}

#[derive(Default)]
pub(super) struct StreamEmission {
    pub(super) bytes: Vec<u8>,
    pub(super) fonts: BTreeMap<String, ObjectRef>,
    pub(super) operators: usize,
    pub(super) text: String,
    pub(super) insertions: BTreeMap<usize, Vec<u8>>,
    pub(super) marked_text: BTreeMap<String, String>,
    pub(super) anchors: BTreeMap<usize, [f32; 2]>,
}

#[derive(Clone, PartialEq)]
struct Style {
    face: String,
    resource: Option<String>,
    object: Option<ObjectRef>,
    matrix: [f32; 4],
    size: f32,
    fill: Color,
    stroke: Color,
    render: u8,
    spacing: f32,
    word_spacing: f32,
    horizontal: f32,
    rise: f32,
    baseline_shift: f32,
    stroke_width: f32,
}

impl Style {
    fn read(g: &TraceGlyph) -> Self {
        let glyph = &g.glyph;
        let m = glyph.text_matrix.multiply(&g.ctm);
        Self {
            face: fonts::base_name(&glyph.base_font).to_owned(),
            resource: glyph.font_resource.as_deref().map(str::to_owned),
            object: glyph.font_object,
            matrix: [m.a, m.b, m.c, m.d],
            size: glyph.font_size,
            fill: (*glyph.fill).clone(),
            stroke: (*glyph.stroke).clone(),
            render: glyph.render_mode,
            spacing: glyph.character_spacing,
            word_spacing: glyph.word_spacing,
            horizontal: glyph.horizontal_scaling,
            rise: glyph.rise,
            baseline_shift: 0.0,
            stroke_width: g.line_width * g.ctm.a.hypot(g.ctm.b),
        }
    }

    fn supported(&self) -> bool {
        let [a, b, c, d] = self.matrix;
        // A nonuniform CTM would need replay of the stroke pen transform.
        self.size > 0.0 && self.horizontal > 0.0 && a > 0.0 && d > 0.0
            && b.abs() <= 1e-5 && c.abs() <= 1e-5
            && self.render <= 2 && device_color(&self.fill) && device_color(&self.stroke)
    }

    fn distance(&self, text_units: f32) -> f32 {
        text_units * self.matrix[0] * self.horizontal
    }
}

struct Line {
    style: Style,
    font: FontRun,
    positions: Vec<(f32, f32)>,
    baseline: f32,
    text: String,
    form: Option<FormPlacement>,
    clip: Option<[f32; 4]>,
    pen: Option<[f32; 2]>,
}

#[derive(Clone)]
struct FormPlacement {
    end_text: usize,
    inverse: Matrix,
    stroke_scale: f32,
    marker: String,
}

type Selection = BTreeMap<usize, Vec<GlyphId>>;

pub(super) fn prepare(
    maya: &MayaDocument,
    document: &PdfDocument,
    requests: &BTreeMap<usize, Vec<Replacement>>,
    allow_removal_only: bool,
) -> Result<(Selection, ReplacementPlan, ReplacementReport)> {
    let mut plan = ReplacementPlan::default();
    let mut report = ReplacementReport::default();
    let mut selection = BTreeMap::new();
    let mut traces = BTreeMap::new();
    let mut wanted = BTreeMap::new();

    for (&page, spans) in requests {
        if page >= maya.page_count()? {
            return Err(invalid("replacement page is out of bounds"));
        }
        if spans.is_empty() {
            continue;
        }
        let mut ids = HashMap::new();
        for (index, span) in spans.iter().enumerate() {
            if span.affected.is_empty() || span.fake.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')) {
                return Err(invalid("replacement requires glyph IDs and single-line text"));
            }
            for id in &span.affected {
                if ids.insert(id.clone(), index).is_some() {
                    return Err(invalid("replacement glyph spans overlap"));
                }
            }
        }
        wanted.insert(page, ids);
        traces.insert(page, maya.page_trace(page)?);
    }
    if wanted.is_empty() {
        return Ok((selection, plan, report));
    }

    // Freeze the public inventory before reading fake coverage. Including
    // public glyphs in affected units lets them be excised and re-emitted.
    let mut public = PublicInventory::default();
    for page in 0..maya.page_count()? {
        if let Some(trace) = traces.get(&page) {
            let hits = &wanted[&page];
            public.record(page, trace.glyphs.iter().filter(|g| {
                default_paint_state(trace, g) && !hits.contains_key(&g.glyph.id)
            }).map(|g| &g.glyph));
        } else {
            let trace = maya.page_trace(page)?;
            public.record(page, trace.glyphs.iter().filter(|g| default_paint_state(&trace, g)).map(|g| &g.glyph));
        }
    }

    for (page, trace) in traces {
        let hits = &wanted[&page];
        let spans = &requests[&page];
        let indices: HashMap<_, _> = trace.glyphs.iter().map(|g| (&g.glyph.id, g)).collect();
        let ids = hits.keys().cloned().collect::<Vec<_>>();
        let slots = layout::recover(&trace, &ids)?;
        let mut assigned = HashSet::new();
        let mut units = Vec::new();
        for slot in slots {
            let glyphs: Vec<_> = slot.unit.iter().map(|id| indices[id]).collect();
            let unit_spans = unit_spans(&glyphs, hits, spans)?;
            for &(_, _, index) in &unit_spans {
                if !assigned.insert(index) {
                    return Err(invalid("replacement glyph span crosses slot units"));
                }
            }
            units.push((slot, glyphs, unit_spans));
        }
        if assigned.len() != spans.len() {
            return Err(invalid("replacement glyph span has no slot unit"));
        }

        let content = maya.page_content(page)?;
        let mut marker_names: HashSet<_> = trace.marked_content.iter()
            .map(|mark| mark.tag.clone()).collect();
        let text_clips: HashSet<_> = trace.glyphs.iter()
            .filter(|g| g.glyph.render_mode >= 4)
            .map(|g| (g.glyph.id.path.as_ref(), g.glyph.id.operator)).collect();
        let type3_shows: HashSet<_> = trace.surfaces.iter().filter_map(|surface| {
            matches!(surface.kind, SurfaceKind::CharProc { .. })
                .then_some((surface.source.path.as_ref(), surface.source.operator))
        }).collect();
        let mut blocks = Vec::new();
        let mut text_objects = HashMap::new();
        for (slot_index, (slot, glyphs, spans)) in units.into_iter().enumerate() {
            let starts = block_starts(&content.stream, &glyphs, &spans, &mut text_objects);
            for (start, end) in starts.iter().copied().zip(starts.iter().copied().skip(1)) {
                let selected: Vec<_> = spans.iter().filter(|&&(first, _, _)| (start..end).contains(&first))
                    .map(|&(a, b, index)| (a - start, b - start, index)).collect();
                if selected.is_empty() {
                    continue;
                }
                let mut slot = slot.clone();
                slot.unit = slot.unit[start..end].to_vec();
                let glyphs = &glyphs[start..end];
                let line_count = 1 + glyphs.windows(2).filter(|g| different_line(g[0], g[1])).count();
                blocks.push((slot_index, slot, glyphs.to_vec(), selected, line_count));
            }
        }
        let affected_units: HashSet<_> = blocks.iter().flat_map(|(_, slot, _, _, _)| slot.unit.iter().cloned()).collect();
        let edited_anchors: Vec<_> = blocks.iter().map(|(_, _, glyphs, _, _)| glyphs[0]).collect();
        let mut next_marker = 0;
        let mut page_plan = PagePlan::default();
        let mut reported_encodings = HashSet::new();
        let mut stack_edits: BTreeMap<Vec<usize>, Vec<stack::Edit>> = BTreeMap::new();
        // Every request enters R1 even when its slot cannot be regenerated.
        let mut remove: HashSet<GlyphId> = hits.keys().cloned().collect();
        let mut last_reported_slot = None;
        for (index, mut slot, glyphs, unit_spans, lines) in blocks {
            use ReplacementKind as K;
            let path = glyphs[0].glyph.id.path.as_ref();
            let positions = text_objects.entry(path.to_vec()).or_insert_with(|| {
                form_stream(&content.stream, path).map_or_else(Vec::new, text_anchors)
            });
            let mut encoded_word_spaces = false;
            if slot.direction == [1.0, 0.0] {
                if slot.alignment == Alignment::Start
                    && slot.risks.contains(&LeakAudit::NoIndependentContainer)
                {
                    let start = glyphs[0].glyph.line_matrix.multiply(&glyphs[0].ctm).e;
                    slot.padding_left = (start - slot.container[0]).max(0.0);
                }
                extend_open_rail(&mut slot, &trace, glyphs[0], &affected_units, &edited_anchors);
                if matches!(slot.alignment, Alignment::Start | Alignment::Justified)
                    && !positions.is_empty()
                {
                    if let Some(encoded) = public_justification(
                        &slot, &trace, glyphs[0], positions, &affected_units,
                    ) {
                        slot.alignment = Alignment::Justified;
                        encoded_word_spaces = encoded;
                    }
                }
            }
            let mut flag = |kind| report.entries.push(ReplacementEntry {
                page, slot: index, container: slot.container, direction: slot.direction, kind,
            });
            if last_reported_slot != Some(index) {
                for &risk in &slot.risks {
                    if risk != LeakAudit::ParagraphLineCountDelta {
                        flag(K::Layout(risk));
                    }
                }
                last_reported_slot = Some(index);
            }
            let first = glyphs[unit_spans[0].0];
            let path = first.glyph.id.path.as_ref();
            if trace.surfaces.iter().any(|surface| {
                path.starts_with(&surface.path) && matches!(surface.kind, SurfaceKind::Annotation { .. })
            }) || unit_spans.iter().any(|&(start, end, _)| {
                glyphs[start..end].iter().any(|g| {
                    let mut frame = g.marked_content;
                    while let Some(index) = frame {
                        let mark = &trace.marked_content[index];
                        if mark.structure.is_some() {
                            return true;
                        }
                        frame = mark.parent;
                    }
                    false
                })
            }) {
                flag(K::AssociatedTextResidual);
            }
            let owner = form_stream(&content.stream, path);
            let anchor = owner.filter(|_| !path.is_empty())
                .and_then(|owner| form_anchor(owner, &glyphs, first, &text_clips));
            let (clean, mixed) = clean_runs(&glyphs, &unit_spans, spans, &slot, encoded_word_spaces);
            let can_reflow = owner.is_some() && (path.is_empty() || anchor.is_some())
                && slot.direction == [1.0, 0.0]
                && glyphs.iter().all(|g| g.glyph.id.path.as_ref() == path
                    && !type3_shows.contains(&(path, g.glyph.id.operator))
                    && supported_glyph(&trace, g))
                && clean.iter().all(|(style, _)| style.supported());
            let expected_runs = clean.len();
            let mut runs = Vec::with_capacity(expected_runs);
            if let Some(owner) = owner.filter(|_| can_reflow) {
                for (style, text) in clean {
                    let Some((font, choice)) = plan.fonts.encode(
                        document, path.is_empty().then_some(page), owner, &public, &style, &text,
                    )? else {
                        runs.clear();
                        break;
                    };
                    runs.push(reflow::Run { style, text, font, choice });
                }
            }
            if !can_reflow || runs.len() != expected_runs {
                flag(K::SimplePlacement);
                let mut choices = BTreeSet::new();
                let mut missing = false;
                for &(start, end, index) in &unit_spans {
                    let fake = &spans[index].fake;
                    if fake.is_empty() {
                        continue;
                    }
                    let first = glyphs[start];
                    let selected = &glyphs[start..end];
                    let path = first.glyph.id.path.as_ref();
                    let owner = form_stream(&content.stream, path);
                    let anchor = owner.filter(|_| !path.is_empty()
                        && trace.visibility.get(first.visibility).is_some_and(|v| *v == Default::default()))
                        .and_then(|owner| form_anchor(owner, selected, first, &text_clips));
                    let emit_path = if anchor.is_some() { path } else { &[] };
                    let owner = owner.filter(|_| emit_path == path).unwrap_or(&content.stream);
                    let direction = slot.direction;
                    let Some(mut style) = simple_style(first, &trace, hits, direction) else {
                        return Err(invalid("replacement has no finite writing frame"));
                    };
                    if emit_path != path {
                        style.object = None;
                        style.resource = None;
                    }
                    if anchor.is_none() && (emit_path != path || first.clip.is_some()) {
                        flag(K::PaintOrderOrClip);
                    }
                    let Some((font, choice)) = plan.fonts.encode(
                        document, emit_path.is_empty().then_some(page), owner, &public, &style, fake,
                    )? else {
                        if !allow_removal_only {
                            return Err(invalid("no replacement font covers the requested text"));
                        }
                        flag(K::MissingGlyph);
                        missing = true;
                        continue;
                    };
                    if glyphs.get(end).is_some_and(|next| {
                        next.glyph.id.path == first.glyph.id.path
                            && next.glyph.line_matrix == glyphs[end - 1].glyph.line_matrix
                            && !hits.contains_key(&next.glyph.id)
                    }) {
                        flag(K::RemovalGeometryResidual);
                    }
                    let matrix = first.glyph.text_matrix.multiply(&first.ctm);
                    let mut x = 0.0;
                    let positions = font.glyphs.iter().map(|g| {
                        let point = (x + g.offset[0] * style.size * style.horizontal, g.offset[1] * style.size);
                        x += (g.advance * style.size + style.spacing
                            + if g.end_space { style.word_spacing } else { 0.0 }) * style.horizontal;
                        point
                    }).collect();
                    let form = anchor.map(|anchor| placement(anchor, first, &mut marker_names, &mut next_marker));
                    plan.fonts.retain(&font, fake);
                    choices.insert(choice);
                    page_plan.streams.entry(emit_path.to_vec()).or_default().push(Line {
                        style, font, positions, baseline: 0.0, text: fake.clone(), form, clip: None,
                        pen: Some([matrix.e, matrix.f]),
                    });
                }
                if choices.contains(&FontChoice::Substitute) {
                    flag(K::FontSubstituted);
                }
                for choice in choices {
                    *report.font_choices.entry(choice).or_default() += 1;
                }
                if missing {
                    report.slots_removed += 1;
                } else {
                    if lines == 1 {
                        report.single_line_units += 1;
                    } else {
                        report.multi_line_units += 1;
                    }
                    report.slots_replaced += 1;
                }
                continue;
            }
            let form = anchor.map(|anchor| placement(anchor, first, &mut marker_names, &mut next_marker));
            if mixed {
                flag(K::MixedStyle);
            }
            if form.is_none() && first.clip.is_some() {
                flag(K::PaintOrderOrClip);
            }
            let mut frame = writing_frame(&slot, &trace, glyphs[0], &affected_units, &edited_anchors, positions);
            if frame.first_baseline > slot.container[2] || frame.first_baseline <= slot.container[3]
                || (slot.risks.contains(&LeakAudit::PossibleAutofitColumn) && slot.baselines.is_empty())
            {
                flag(K::NoIndependentBaseline);
            }
            let anchor = positions[glyphs[0].glyph.id.operator].absolute;
            let stackable = anchor.is_some()
                && stack::has_only_located_paint(&content.stream, path)
                && matches!(slot.alignment, Alignment::Start | Alignment::Justified)
                && !matches!(slot.provenance, ContainerProvenance::AcroForm | ContainerProvenance::FreeText)
                && glyphs.iter().take_while(|g| !hits.contains_key(&g.glyph.id))
                    .all(|g| positions[g.glyph.id.operator].absolute == anchor)
                && trace.glyphs.iter().filter(|g| g.glyph.id.path.as_ref() == path
                    && positions.get(g.glyph.id.operator).is_some_and(|p| p.absolute == anchor))
                    .all(|g| slot.unit.contains(&g.glyph.id));
            let fixed_bottom = frame.bottom;
            let pitch = frame.pitch;
            let stackable = stackable && slot.container[2] - slot.container[3] >= 3.0 * pitch;
            let can_stack = stackable && stack::has_successor(&trace, glyphs[0], positions, slot.container[1]);
            if can_stack {
                frame.bottom = slot.container[3];
                frame.can_wrap = frame.first_baseline - pitch > frame.bottom;
                frame.paragraph |= frame.can_wrap
                    && positions[glyphs[0].glyph.id.operator].leading.is_some();
            }
            let break_encoded_spaces = encoded_word_spaces || (frame.paragraph
                && runs.iter().any(|run| run.text.contains('\u{a0}'))
                && public_encoded_spaces(&trace, glyphs[0], &affected_units));
            let flow = reflow::fit(runs, &plan.fonts, frame, break_encoded_spaces);
            if flow.lines != lines && (lines > 1 || flow.lines > 1) {
                flag(K::ParagraphLineCountDelta);
            }
            for kind in flow.flags {
                flag(kind);
            }
            if matches!(slot.alignment, Alignment::SplitAnchorAccounting { .. } | Alignment::Tab { .. }) {
                flag(K::Layout(LeakAudit::AmbiguousAlignment));
            }
            let mut choices = BTreeSet::new();
            let start = page_plan.streams.entry(path.to_vec()).or_default().len();
            for placed in flow.runs {
                let reflow::Run { style, font, text, choice } = placed.run;
                choices.insert(choice);
                plan.fonts.retain(&font, &text);
                page_plan.streams.entry(path.to_vec()).or_default().push(Line {
                    style, font, positions: placed.positions, baseline: placed.baseline,
                    text, form: form.clone(), clip: flow.clip, pen: None,
                });
            }
            if let Some(anchor) = anchor.filter(|_| stackable) {
                let end = page_plan.streams.get(path).map_or(start, Vec::len);
                stack_edits.entry(path.to_vec()).or_default().push(stack::Edit {
                    anchor, runs: start..end, lines: flow.lines, pitch,
                    right: slot.container[1], fixed_bottom, top: slot.container[2],
                    report: ReplacementEntry {
                        page, slot: index, container: slot.container, direction: slot.direction,
                        kind: K::StackOverflow,
                    },
                });
            }
            if choices.contains(&FontChoice::Substitute) {
                flag(K::FontSubstituted);
            }
            for choice in choices {
                *report.font_choices.entry(choice).or_default() += 1;
            }
            let mut encoding_risk = false;
            for g in &glyphs {
                let glyph = &g.glyph;
                let scope = glyph.font_object.map_or_else(
                    || (None, path, glyph.font_resource.as_deref()),
                    |object| (Some(object), &[][..], None),
                );
                if public.assignment_risk(page, glyph) {
                    encoding_risk |= reported_encodings.insert(scope);
                }
            }
            if encoding_risk {
                flag(K::RetainedFontEncoding);
            }
            if lines == 1 {
                report.single_line_units += 1;
            } else {
                report.multi_line_units += 1;
            }
            remove.extend(slot.unit);
            report.slots_replaced += 1;
        }
        stack::apply(
            &trace, &content.stream, &text_objects, &affected_units, stack_edits,
            &mut page_plan, &mut report.entries,
        );
        if !remove.is_empty() {
            plan.pages.insert(page, page_plan);
            let mut remove: Vec<_> = remove.into_iter().collect();
            remove.sort_unstable();
            selection.insert(page, remove);
        }
    }
    Ok((selection, plan, report))
}

fn unit_spans(
    glyphs: &[&TraceGlyph],
    hits: &HashMap<GlyphId, usize>,
    spans: &[Replacement],
) -> Result<Vec<(usize, usize, usize)>> {
    let mut result = Vec::new();
    let mut i = 0;
    while i < glyphs.len() {
        let Some(&index) = hits.get(&glyphs[i].glyph.id) else {
            i += 1;
            continue;
        };
        let start = i;
        while i < glyphs.len() && hits.get(&glyphs[i].glyph.id) == Some(&index) {
            i += 1;
        }
        if i - start != spans[index].affected.len() {
            return Err(invalid("replacement glyph span must be contiguous within a slot unit"));
        }
        result.push((start, i, index));
    }
    Ok(result)
}

#[derive(Clone, Copy, PartialEq)]
struct TextAnchor {
    object_start: Option<usize>,
    absolute: Option<usize>,
    leading: Option<f32>,
}

type TextAnchors = HashMap<Vec<usize>, Vec<TextAnchor>>;

fn text_anchors(stream: &ContentStream) -> Vec<TextAnchor> {
    let mut anchor = TextAnchor { object_start: None, absolute: None, leading: None };
    stream.operators.iter().enumerate().map(|(index, op)| {
        match op.operator {
            Operator::BeginText => {
                anchor.object_start = Some(index);
                anchor.absolute = None;
            }
            Operator::Tm { .. } => anchor.absolute = Some(index),
            Operator::TL { leading } => anchor.leading = Some(leading),
            Operator::TD { ty, .. } => anchor.leading = Some(-ty),
            _ => {},
        }
        anchor
    }).collect()
}

fn block_starts(
    content: &ContentStream,
    glyphs: &[&TraceGlyph],
    spans: &[(usize, usize, usize)],
    anchors: &mut TextAnchors,
) -> Vec<usize> {
    let mut starts = vec![0];
    for (i, pair) in glyphs.windows(2).enumerate() {
        let [previous, next] = [pair[0], pair[1]];
        let start = i + 1;
        if spans.iter().any(|&(a, b, _)| a < start && start < b) {
            continue;
        }
        let prev_id = &previous.glyph.id;
        let next_id = &next.glyph.id;
        if prev_id.path != next_id.path || previous.ctm != next.ctm || previous.clip != next.clip {
            starts.push(start);
            continue;
        }
        if prev_id.operator == next_id.operator {
            continue;
        }
        let positions = anchors.entry(prev_id.path.to_vec()).or_insert_with(|| {
            form_stream(content, &prev_id.path).map_or_else(Vec::new, text_anchors)
        });
        let Some((before, after)) = positions.get(prev_id.operator).zip(positions.get(next_id.operator)) else {
            continue;
        };
        let pitch = baseline(previous) - baseline(next);
        let matches_leading = after.leading.is_some_and(|lead| {
            (pitch - lead * next.glyph.line_matrix.multiply(&next.ctm).d.abs()).abs() <= 0.25
                && (previous.glyph.line_matrix.e - next.glyph.line_matrix.e).abs() <= 0.25
                && previous.glyph.font_size == next.glyph.font_size
                && previous.glyph.fill == next.glyph.fill
        });
        // Separate independently positioned blocks inside a broad R2 cell.
        // A relative move belongs to its current block. Absolute line starts
        // can also continue a block when they repeat its explicit leading.
        if before.object_start != after.object_start
            || (before.absolute != after.absolute && pitch.abs() > 0.8 && !matches_leading)
        {
            starts.push(start);
        }
    }
    starts.push(glyphs.len());
    starts
}

fn default_paint_state(trace: &PageTrace, g: &TraceGlyph) -> bool {
    g.glyph.render_mode <= 2 && trace.visibility.get(g.visibility).is_some_and(|v| *v == Default::default())
}

fn supported_glyph(trace: &PageTrace, g: &TraceGlyph) -> bool {
    // Rectangular clipping depends on the old value's width. A fully
    // clipped show can still provide the style for a fake that fits.
    if !default_paint_state(trace, g) {
        return false;
    }
    let mut marked = g.marked_content;
    while let Some(index) = marked {
        let frame = &trace.marked_content[index];
        if frame.mcid.is_some() || frame.structure.is_some() {
            return false;
        }
        marked = frame.parent;
    }
    if g.glyph.id.path.is_empty() {
        let mut clip = g.clip;
        while let Some(index) = clip {
            let frame = &trace.clips[index];
            if frame.path.len() != 1 || frame.path[0].rectangle.is_none() {
                return false;
            }
            clip = frame.parent;
        }
    }
    true
}

fn form_stream<'a>(mut stream: &'a ContentStream, path: &[usize]) -> Option<&'a ContentStream> {
    for &index in path {
        let invocation = stream.forms.iter().find(|inv| {
            inv.operator_index == index && matches!(inv.kind, SurfaceKind::Form)
        })?;
        invocation.object?;
        stream = &invocation.stream;
    }
    Some(stream)
}

fn form_anchor(
    stream: &ContentStream,
    glyphs: &[&TraceGlyph],
    first: &TraceGlyph,
    text_clips: &HashSet<(&[usize], usize)>,
) -> Option<(usize, Matrix)> {
    if glyphs.iter().any(|g| {
        g.ctm != first.ctm || g.clip != first.clip || g.marked_content != first.marked_content
    }) {
        return None;
    }
    let start = glyphs.first()?.glyph.id.operator;
    let last = glyphs.last()?.glyph.id.operator;
    // Insert outside BT/ET, before any following Q, clip or paint operation.
    // A text clipping show takes effect at ET, so that block has no safe anchor here.
    let begin = stream.operators[..start].iter().rposition(|op| {
        matches!(op.operator, Operator::BeginText | Operator::EndText)
    })?;
    if !matches!(stream.operators[begin].operator, Operator::BeginText) {
        return None;
    }
    let mut in_text = true;
    for (index, spanned) in stream.operators.iter().enumerate().skip(begin + 1) {
        if text_clips.contains(&(first.glyph.id.path.as_ref(), index)) {
            return None;
        }
        match spanned.operator {
            Operator::EndText if in_text && index > last => return Some((index, invert_affine(&first.ctm)?)),
            Operator::EndText if in_text => in_text = false,
            Operator::BeginText if !in_text => in_text = true,
            Operator::BeginText | Operator::EndText => return None,
            Operator::Tf { .. } | Operator::Tc { .. } | Operator::Tw { .. } | Operator::Tz { .. }
            | Operator::TL { .. } | Operator::Ts { .. } | Operator::Tr { .. }
            | Operator::Tm { .. } | Operator::Td { .. } | Operator::TD { .. } | Operator::TStar
            | Operator::Tj { .. } | Operator::TJ { .. } | Operator::Quote { .. } | Operator::DoubleQuote { .. }
            | Operator::SetFillGray { .. } | Operator::SetFillRgb { .. } | Operator::SetFillCmyk { .. }
            | Operator::SetStrokeGray { .. } | Operator::SetStrokeRgb { .. } | Operator::SetStrokeCmyk { .. }
            | Operator::SetFillColorSpace { .. } | Operator::SetStrokeColorSpace { .. }
            | Operator::SetFillColor { .. } | Operator::SetStrokeColor { .. }
            | Operator::SetFillColorN { .. } | Operator::SetStrokeColorN { .. }
            | Operator::SetLineWidth { .. } => {},
            _ if index >= start => return None,
            _ => {},
        }
    }
    None
}

fn placement(
    (end_text, inverse): (usize, Matrix),
    first: &TraceGlyph,
    names: &mut HashSet<String>,
    next: &mut usize,
) -> FormPlacement {
    let marker = loop {
        *next += 1;
        let name = format!("MayaReplacementLine{next}");
        if names.insert(name.clone()) {
            break name;
        }
    };
    FormPlacement { end_text, inverse, stroke_scale: first.ctm.a.hypot(first.ctm.b), marker }
}

fn simple_style(
    first: &TraceGlyph,
    trace: &PageTrace,
    hits: &HashMap<GlyphId, usize>,
    [dx, dy]: [f32; 2],
) -> Option<Style> {
    let mut style = Style::read(first);
    let matrix = first.glyph.text_matrix.multiply(&first.ctm);
    if ![matrix.e, matrix.f, dx, dy].into_iter().all(f32::is_finite) {
        return None;
    }
    let readable = |style: &Style| {
        style.size.is_finite() && style.size > 0.0 && style.horizontal.is_finite()
            && style.horizontal > 0.0 && style.render <= 2
            && device_color(&style.fill) && device_color(&style.stroke)
    };
    if !readable(&style) {
        if let Some(public) = trace.glyphs.iter()
            .filter(|g| g.glyph.id.path == first.glyph.id.path && !hits.contains_key(&g.glyph.id)
                && default_paint_state(trace, g))
            .min_by_key(|g| g.order.abs_diff(first.order))
            .map(Style::read).filter(readable)
        {
            style = public;
        } else {
            style.fill = Color::initial("DeviceGray");
            style.stroke = style.fill.clone();
            style.render = 0;
            if !style.size.is_finite() || style.size <= 0.0 {
                return None;
            }
            if !style.horizontal.is_finite() || style.horizontal <= 0.0 {
                style.horizontal = 1.0;
            }
        }
    }
    let sx = matrix.a.hypot(matrix.b);
    let sy = matrix.c.hypot(matrix.d);
    if !sx.is_finite() || !sy.is_finite() || sx <= 0.0 || sy <= 0.0 {
        return None;
    }
    style.matrix = if (matrix.a / sx - dx).abs() + (matrix.b / sx - dy).abs() <= 0.01 {
        [matrix.a, matrix.b, matrix.c, matrix.d]
    } else {
        [dx * sx, dy * sx, -dy * sy, dx * sy]
    };
    Some(style)
}

fn clean_runs(
    glyphs: &[&TraceGlyph],
    spans: &[(usize, usize, usize)],
    input: &[Replacement],
    slot: &LayoutSlot,
    encoded_word_spaces: bool,
) -> (Vec<(Style, String)>, bool) {
    let mut line_y = baseline(glyphs[0]);
    let shifts: Vec<_> = glyphs.iter().map(|g| {
        let y = baseline(g);
        if (line_y - y).abs() > 0.8 {
            line_y = y;
        }
        y - line_y
    }).collect();
    let read_style = |i| {
        let mut style = Style::read(glyphs[i]);
        style.baseline_shift = shifts[i];
        if slot.alignment == Alignment::Justified {
            style.word_spacing = 0.0;
        }
        style
    };
    let mut runs: Vec<(Style, String)> = Vec::new();
    let mut append = |i, text: &str, space: bool| {
        if space {
            if let Some((_, last)) = runs.last_mut() {
                if !last.ends_with(char::is_whitespace) && !text.starts_with(char::is_whitespace) {
                    last.push(' ');
                }
            }
        }
        if text.is_empty() {
            return;
        }
        let style = read_style(i);
        if let Some((_, last)) = runs.last_mut().filter(|(previous, _)| *previous == style) {
            last.push_str(text);
        } else {
            runs.push((style, text.to_owned()));
        }
    };
    let mut mixed = false;
    let mut cursor = 0;
    let public_text = |g: &TraceGlyph| -> std::sync::Arc<str> {
        if encoded_word_spaces && g.glyph.unicode.as_ref() == "\u{a0}" {
            return " ".into();
        }
        g.glyph.unicode.clone()
    };
    for &(start, end, index) in spans {
        for i in cursor..start {
            let g = glyphs[i];
            let space = i > 0 && (different_line(glyphs[i - 1], g)
                || (i > cursor && public_gap(&glyphs[i - 1].glyph, &g.glyph)));
            append(i, &public_text(g), space);
        }
        let first = glyphs[start];
        let style = read_style(start);
        mixed |= (start + 1..end).any(|i| read_style(i) != style);
        append(start, &input[index].fake,
            start > 0 && different_line(glyphs[start - 1], first));
        cursor = end;
    }
    for i in cursor..glyphs.len() {
        let g = glyphs[i];
        let space = i > 0 && (different_line(glyphs[i - 1], g)
            || (i > cursor && public_gap(&glyphs[i - 1].glyph, &g.glyph)));
        append(i, &public_text(g), space);
    }
    (runs, mixed)
}

fn baseline(g: &TraceGlyph) -> f32 {
    g.glyph.line_matrix.multiply(&g.ctm).f
}

fn different_line(previous: &TraceGlyph, next: &TraceGlyph) -> bool {
    // Compare vertical anchors, which are unaffected by horizontal glyph advances.
    (baseline(previous) - baseline(next)).abs() > 0.8
}

fn public_gap(previous: &GlyphRecord, next: &GlyphRecord) -> bool {
    next.rendering_matrix.e - previous.rendering_matrix.e - previous.advance.x
        > next.rendering_matrix.a.abs() * 0.22
}

fn extend_open_rail(
    slot: &mut LayoutSlot,
    trace: &PageTrace,
    first: &TraceGlyph,
    affected_units: &HashSet<GlyphId>,
    edited_anchors: &[&TraceGlyph],
) {
    let bordered = slot.provenance == ContainerProvenance::StrokedGridCell;
    if !matches!(slot.provenance, ContainerProvenance::FilledCell | ContainerProvenance::Clip | ContainerProvenance::FormBBox
        | ContainerProvenance::PublicRowRail | ContainerProvenance::PageMargin
        | ContainerProvenance::StrokedGridCell)
        || !matches!(slot.alignment, Alignment::Start | Alignment::Justified)
    {
        return;
    }
    let inferred_right = slot.container[1];
    let (_, _, width, height) = trace.page_geometry.rect;
    let mut right = [(0.0, 0.0), (width, 0.0), (width, height), (0.0, height)]
        .into_iter().map(|(x, y)| trace.page_geometry.page_to_user.transform_point(x, y).x)
        .fold(f32::NEG_INFINITY, f32::max);
    let mut clip = first.clip;
    while let Some(index) = clip {
        let frame = &trace.clips[index];
        let [subpath] = frame.path.as_slice() else { return };
        let Some([a, b, c, d]) = subpath.rectangle else { return };
        if !((a.x == d.x && b.x == c.x && a.y == b.y && c.y == d.y)
            || (a.x == b.x && c.x == d.x && a.y == d.y && b.y == c.y))
        {
            return;
        }
        right = right.min(a.x.max(c.x));
        clip = frame.parent;
    }
    if right <= inferred_right + 0.25 {
        return;
    }

    let y = baseline(first);
    let em = first.glyph.rendering_matrix.d.abs();
    let x = first.glyph.line_matrix.multiply(&first.ctm).e;
    let panel = trace.geometry.iter().filter_map(|paint| {
        let [left, bottom, edge, top] = paint.bounds;
        let [shape] = paint.path.as_slice() else { return None };
        shape.rectangle?;
        // Only a rectangle enclosing the authored start can supply its
        // panel width. Leave symmetric padding when an inset is present.
        (paint.source.path == first.glyph.id.path && paint.visibility == first.visibility
            && left <= x && x - left <= em * 2.0
            && bottom < y && y < top && top - bottom >= em * 2.0
            && edge > inferred_right && edge <= right)
            .then_some(edge - (x - left))
    }).min_by(f32::total_cmp);
    right = right.min(panel.unwrap_or(right));
    // A column inferred from distant rows can pass through an isolated heading
    // or footer. Keep physical separators and columns with nearby text.
    let separator = trace.geometry.iter().filter_map(|paint| {
        let [x0, bottom, x1, top] = paint.bounds;
        if !(bottom <= y && y <= top) || paint.visibility != first.visibility
            || paint.source.path != first.glyph.id.path
        {
            return None;
        }
        let x = if x1 - x0 <= 0.5 * em { x0 } else {
            paint.line_width?;
            let [path] = paint.path.as_slice() else { return None };
            path.rectangle?;
            x1
        };
        (x >= inferred_right - 0.5 * em && x <= right).then_some(x)
    }).min_by(f32::total_cmp);
    if (bordered || slot.provenance == ContainerProvenance::FilledCell) && separator.is_none() && panel.is_none() {
        // A painted cell needs a physical right edge before it can be
        // widened. A page edge alone cannot establish its width.
        return;
    }
    right = right.min(separator.unwrap_or(right));
    let neighbor = trace.glyphs.iter().filter(|g| !affected_units.contains(&g.glyph.id))
        .chain(edited_anchors.iter().copied())
        .filter_map(|g| {
            let x = g.glyph.line_matrix.multiply(&g.ctm).e;
            (g.glyph.id.path == first.glyph.id.path && default_paint_state(trace, g)
                && x >= inferred_right - 0.25 && x < right && (baseline(g) - y).abs() < em)
                .then_some(x)
        }).min_by(f32::total_cmp);
    if let Some(neighbor) = neighbor {
        right = right.min(neighbor - 0.5 * em);
    }
    if right > inferred_right + 0.5 * em {
        slot.container[1] = right;
        slot.padding_right = 0.0;
    }
}

fn public_justification(
    slot: &LayoutSlot,
    trace: &PageTrace,
    first: &TraceGlyph,
    positions: &[TextAnchor],
    affected_units: &HashSet<GlyphId>,
) -> Option<bool> {
    let start = slot.container[0] + slot.padding_left;
    let right = slot.container[1] - slot.padding_right;
    let em = first.glyph.rendering_matrix.d.abs();
    let mut shows = BTreeMap::<(usize, usize), (usize, usize, usize, f32)>::new();
    for pair in trace.glyphs.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        if a.glyph.id.path != first.glyph.id.path || b.glyph.id.path != a.glyph.id.path
            || a.glyph.id.operator != b.glyph.id.operator || a.glyph.line_matrix != b.glyph.line_matrix
            || a.glyph.font_object != first.glyph.font_object || a.glyph.font_resource != first.glyph.font_resource
            || a.glyph.font_size != first.glyph.font_size || a.glyph.fill != first.glyph.fill
            || affected_units.contains(&a.glyph.id) || affected_units.contains(&b.glyph.id)
            || (a.glyph.line_matrix.multiply(&a.ctm).e - start).abs() > 0.5
            || !a.paint_enabled
        {
            continue;
        }
        let Some(absolute) = positions[a.glyph.id.operator].absolute else { continue };
        let row = shows.entry((absolute, a.glyph.id.operator)).or_insert((0, 0, 0, f32::NEG_INFINITY));
        row.3 = row.3.max(b.glyph.rendering_matrix.e + b.glyph.advance.x);
        if matches!(a.glyph.unicode.as_ref(), " " | "\u{a0}") {
            row.0 += 1;
            // A TJ operand can follow the space code in the preceding string.
            if a.applied_word_spacing > 0.01 || b.tj_before.iter().any(|a| a.displacement.x > 0.01) {
                row.1 += 1;
                row.2 += usize::from(a.glyph.unicode.as_ref() == "\u{a0}");
            }
        }
    }
    let mut paragraphs = HashSet::new();
    let mut encoded_spaces = HashSet::new();
    for ((absolute, _), (spaces, stretched, nbsp, end)) in shows {
        if stretched >= 2 && stretched * 2 >= spaces && (end - right).abs() <= em * 0.5 {
            paragraphs.insert(absolute);
            // Some PDFs encode ordinary, stretched word separators as NBSP.
            // Require the mapping in separate public paragraphs before treating
            // those source codes as ordinary spaces during reflow.
            if nbsp >= 2 && nbsp * 2 >= stretched {
                encoded_spaces.insert(absolute);
            }
        }
    }
    (paragraphs.len() >= 2).then_some(encoded_spaces.len() >= 2)
}

fn public_encoded_spaces(
    trace: &PageTrace,
    first: &TraceGlyph,
    affected_units: &HashSet<GlyphId>,
) -> bool {
    let mut shows = BTreeMap::<usize, (usize, usize)>::new();
    for g in &trace.glyphs {
        let glyph = &g.glyph;
        if glyph.id.path != first.glyph.id.path || glyph.font_resource != first.glyph.font_resource
            || glyph.font_object != first.glyph.font_object || affected_units.contains(&glyph.id)
            || !default_paint_state(trace, g)
        {
            continue;
        }
        match glyph.unicode.as_ref() {
            "\u{a0}" => shows.entry(glyph.id.operator).or_default().0 += 1,
            " " => shows.entry(glyph.id.operator).or_default().1 += 1,
            _ => {},
        }
    }
    let total: usize = shows.values().map(|&(encoded, ordinary)| encoded + ordinary).sum();
    let encoded: usize = shows.values().map(|&(encoded, _)| encoded).sum();
    // Require repeated public shows and predominant use of the same code.
    // Preserve intentional NBSP in a font that also uses ordinary spaces.
    shows.values().filter(|&&(encoded, ordinary)| encoded >= 2 && ordinary == 0).count() >= 2
        && encoded >= total - total / 10
}

fn writing_frame<'a>(
    slot: &'a LayoutSlot,
    trace: &PageTrace,
    first: &TraceGlyph,
    affected_units: &HashSet<GlyphId>,
    edited_anchors: &[&TraceGlyph],
    positions: &[TextAnchor],
) -> reflow::Frame<'a> {
    let [left, right, top, bottom] = slot.container;
    // The first authored line anchor stays fixed as the value grows across
    // lines. Do not derive the start from the first selected glyph's line.
    let anchor = baseline(first);
    let size = first.glyph.font_size * first.glyph.text_matrix.multiply(&first.ctm).d;
    let path = first.glyph.id.path.as_ref();
    let lead = positions[first.glyph.id.operator].leading
        .map(|lead| lead * first.glyph.line_matrix.multiply(&first.ctm).d.abs()).filter(|pitch| *pitch >= size);
    let observed_pitch = || {
        let mut counts = BTreeMap::<i32, usize>::new();
        for pair in trace.glyphs.windows(2) {
            let [a, b] = [&pair[0], &pair[1]];
            if a.glyph.id.path.as_ref() != path || b.glyph.id.path.as_ref() != path
                || a.glyph.id.operator == b.glyph.id.operator
                || affected_units.contains(&a.glyph.id) || affected_units.contains(&b.glyph.id)
                || a.glyph.font_size != first.glyph.font_size || b.glyph.font_size != first.glyph.font_size
                || positions[a.glyph.id.operator].absolute != positions[b.glyph.id.operator].absolute
            {
                continue;
            }
            let pitch = baseline(a) - baseline(b);
            if (size..=size * 1.6).contains(&pitch) {
                *counts.entry((pitch * 100.0).round() as i32).or_default() += 1;
            }
        }
        counts.into_iter().max_by_key(|&(_, n)| n).map(|(pitch, _)| pitch as f32 / 100.0)
    };
    let pitch = lead.or_else(observed_pitch).or(slot.line_pitch).unwrap_or(size * 1.2).max(size);
    let next_public = trace.glyphs.iter().filter(|g| !affected_units.contains(&g.glyph.id))
        .chain(edited_anchors.iter().copied())
        .filter(|g| {
        let x = g.glyph.line_matrix.multiply(&g.ctm).e;
        g.glyph.id.path == first.glyph.id.path && g.paint_enabled
            && x >= left - 0.25 && x < right
            && baseline(g) < anchor - 0.8
    }).map(|g| baseline(g) + g.glyph.rendering_matrix.d.abs() * 0.8)
        .fold(bottom, f32::max);
    // Fixed typographic allowance. A subset's descriptor bounds can reflect
    // the private glyphs it contained, so do not use its descent as a fit knob.
    let descent = 0.25;
    let bottom = bottom.max(next_public.min(anchor - size * descent));
    let can_wrap = anchor - pitch - size * descent >= bottom - 0.01;
    let box_slot = matches!(slot.provenance, ContainerProvenance::FilledCell | ContainerProvenance::StrokedGridCell
        | ContainerProvenance::AcroForm | ContainerProvenance::FreeText);
    let paragraph = slot.alignment == Alignment::Justified || (can_wrap
        && (slot.baselines.len() > 1
            || (!box_slot && slot.alignment == Alignment::Start)
            || (box_slot && top - slot.container[3] >= 3.0 * pitch)));
    reflow::Frame { slot, first_baseline: anchor, pitch, bottom, descent, paragraph, can_wrap }
}

impl PagePlan {
    pub(super) fn emit(
        mut self,
        document: &PdfDocument,
        content: &ContentStream,
        staged: &[Option<StagedFont>],
    ) -> Result<BTreeMap<Vec<usize>, StreamEmission>> {
        self.streams.into_iter().map(|(path, lines)| {
            let owner = form_stream(content, &path)
                .ok_or_else(|| invalid("replacement Form invocation is missing"))?;
            let mut emission = emit_stream(lines, document, owner, staged)?;
            emission.anchors = self.anchors.remove(&path).unwrap_or_default();
            Ok((path, emission))
        }).collect()
    }
}

fn emit_stream(
    lines: Vec<Line>,
    document: &PdfDocument,
    content: &ContentStream,
    staged: &[Option<StagedFont>],
) -> Result<StreamEmission> {
    let taken = match content.resources.get("Font") {
        Some(value) => match resolve(document, value)?.0 {
            Object::Dictionary(dict) => dict,
            _ => return Err(invalid("invalid font resource dictionary")),
        },
        None => HashMap::new(),
    };
    let mut emission = StreamEmission::default();
    let mut names = HashMap::new();
    let mut next = 0;
    for line in lines {
        if line.text.is_empty() {
            continue;
        }
        let (name, cids) = if let Some(id) = line.font.fresh {
            let font = staged.get(id).and_then(Option::as_ref)
                .ok_or_else(|| invalid("missing staged replacement font"))?;
            let name = names.entry(id).or_insert_with(|| loop {
                next += 1;
                let name = format!("MayaReplacement{next}");
                if !taken.contains_key(&name) {
                    emission.fonts.insert(name.clone(), font.reference);
                    break name;
                }
            });
            (name.as_str(), Some(&font.cids))
        } else {
            (line.style.resource.as_deref().ok_or_else(|| invalid("missing embedded resource"))?, None)
        };
        let style = &line.style;
        let [a, b, c, d] = style.matrix;
        let mut operators = vec![Operator::SaveState];
        if let Some(form) = &line.form {
            operators.push(Operator::BeginMarkedContent { tag: form.marker.clone() });
        }
        if let Some([left, right, top, bottom]) = line.clip {
            let corner = |x, y| line.form.as_ref().map_or_else(
                || crate::geometry::Point { x, y },
                |form| form.inverse.transform_point(x, y),
            );
            for (index, point) in [corner(left, bottom), corner(right, bottom),
                corner(right, top), corner(left, top)].into_iter().enumerate()
            {
                let (x, y) = (point.x, point.y);
                operators.push(if index == 0 { Operator::MoveTo { x, y } } else { Operator::LineTo { x, y } });
            }
            operators.extend([Operator::ClosePath, Operator::ClipNonZero, Operator::EndPath]);
        }
        operators.extend(color_operators(&style.fill, false));
        operators.extend(color_operators(&style.stroke, true));
        if style.render != 0 {
            let width = line.form.as_ref().map_or(style.stroke_width, |form| {
                style.stroke_width / form.stroke_scale
            });
            operators.push(Operator::SetLineWidth { width });
        }
        operators.extend([
            Operator::BeginText,
            Operator::Tf { font: name.to_owned(), size: style.size },
            Operator::Tc { char_space: style.spacing },
            Operator::Tw { word_space: style.word_spacing },
            Operator::Tz { scale: style.horizontal * 100.0 },
            Operator::Ts { rise: style.rise },
            Operator::Tr { render: style.render },
        ]);
        let mut run = Vec::new();
        let mut pen_x = None;
        let mut baseline = line.baseline;
        for (glyph, (x, y)) in line.font.glyphs.iter().zip(line.positions) {
            let bytes = if let Some(cids) = cids {
                let cid = char::from_u32(glyph.code).and_then(|ch| cids.get(&ch))
                    .ok_or_else(fonts::missing_cid)?;
                cid.to_be_bytes().to_vec()
            } else {
                glyph.code.to_be_bytes()[4 - glyph.len..].to_vec()
            };
            let y = line.baseline + y;
            if let Some(pen) = pen_x.filter(|_| y == baseline && line.pen.is_none()) {
                let displacement = x - pen;
                if f32::abs(displacement) > 0.0001 {
                    let adjust = -1000.0 * displacement / style.distance(style.size);
                    run.push(TextElement::Offset(adjust));
                }
            } else {
                if !run.is_empty() {
                    operators.push(Operator::TJ { array: std::mem::take(&mut run) });
                }
                baseline = y;
                let (e, f) = line.pen.map_or((x, y), |[e, f]| (e + a * x + c * y, f + b * x + d * y));
                let matrix = Matrix { a, b, c, d, e, f };
                let Matrix { a, b, c, d, e, f } = line.form.as_ref()
                    .map_or(matrix, |form| matrix.multiply(&form.inverse));
                operators.push(Operator::Tm { a, b, c, d, e, f });
            }
            if let Some(TextElement::String(previous)) = run.last_mut() {
                previous.extend(bytes);
            } else {
                run.push(TextElement::String(bytes));
            }
            let applied_tw = if cids.is_none() && glyph.end_space { style.word_spacing } else { 0.0 };
            pen_x = Some(x + style.distance(glyph.width * style.size + style.spacing + applied_tw));
        }
        if !run.is_empty() {
            operators.push(Operator::TJ { array: run });
        }
        operators.push(Operator::EndText);
        let bytes = if let Some(form) = line.form {
            operators.push(Operator::EndMarkedContent);
            emission.marked_text.entry(form.marker).or_default().push_str(&line.text);
            emission.insertions.entry(form.end_text).or_default()
        } else {
            emission.text.push_str(&line.text);
            emission.operators += operators.len() + 1;
            &mut emission.bytes
        };
        operators.push(Operator::RestoreState);
        for operator in &operators {
            serialize_operator(bytes, operator);
        }
    }
    Ok(emission)
}

fn device_color(color: &Color) -> bool {
    matches!((color.space.as_str(), color.components.len()),
        ("DeviceGray" | "G", 1) | ("DeviceRGB" | "RGB", 3) | ("DeviceCMYK" | "CMYK", 4))
}

fn color_operators(color: &Color, stroke: bool) -> [Operator; 2] {
    if stroke {
        [
            Operator::SetStrokeColorSpace { name: color.space.clone() },
            Operator::SetStrokeColor { components: color.components.clone() },
        ]
    } else {
        [
            Operator::SetFillColorSpace { name: color.space.clone() },
            Operator::SetFillColor { components: color.components.clone() },
        ]
    }
}

fn invalid(message: &str) -> Error {
    Error::InvalidOperation(message.to_owned())
}

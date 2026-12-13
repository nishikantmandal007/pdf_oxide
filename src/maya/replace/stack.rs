//! Stack independently anchored text in a column without using a private last line.

use std::collections::{BTreeMap, HashSet};
use std::ops::Range;

use crate::content::Operator;
use crate::redaction::image_prune::invert_affine;

use super::{
    baseline, form_stream, supported_glyph, ContentStream, GlyphId, PageTrace, ReplacementEntry,
    ReplacementKind, TextAnchor, TextAnchors, TraceGlyph,
};

pub(super) struct Edit {
    pub(super) anchor: usize,
    pub(super) runs: Range<usize>,
    pub(super) lines: usize,
    pub(super) pitch: f32,
    pub(super) right: f32,
    pub(super) fixed_bottom: f32,
    pub(super) top: f32,
    pub(super) report: ReplacementEntry,
}

struct Block<'a> {
    anchor: usize,
    glyphs: Vec<&'a TraceGlyph>,
    x: f32,
    y: f32,
    top: f32,
    bottom: f32,
    right: f32,
    can_move: bool,
    edit: Option<&'a Edit>,
}

fn axis_y(g: &TraceGlyph) -> f32 {
    g.glyph.rendering_matrix.d.abs()
}

fn horizontal(g: &TraceGlyph) -> bool {
    let m = g.glyph.text_matrix.multiply(&g.ctm);
    m.a > 0.0 && m.d > 0.0 && m.b.abs() < 1e-5 && m.c.abs() < 1e-5
}

/// Find the first painted edge below a baseline intersecting this column.
/// Vertical dividers constrain wrapping. They don't separate stacked blocks.
fn floor(trace: &PageTrace, first: &TraceGlyph, x: f32, y: f32, right: f32) -> f32 {
    let (_, _, w, h) = trace.page_geometry.rect;
    let inverse = trace.page_geometry.page_to_user;
    let page = [(0.0, 0.0), (w, 0.0), (0.0, h), (w, h)].into_iter()
        .map(|(x, y)| inverse.transform_point(x, y).y).fold(f32::INFINITY, f32::min);
    trace.geometry.iter().filter(|paint| {
        paint.source.path == first.glyph.id.path && paint.visibility == first.visibility
    }).flat_map(|paint| {
        let [left, bottom, edge, top] = paint.bounds;
        let width = right - x;
        let covers_column = left < right - width * 0.1 && edge > x + width * 0.1;
        let is_rule = top - bottom <= axis_y(first) * 0.35;
        let is_box = paint.path.iter().any(|p| p.rectangle.is_some());
        let stroke = paint.line_width.unwrap_or(0.0) * paint.source.ctm.c.hypot(paint.source.ctm.d);
        [
            (covers_column && (is_box || is_rule)).then_some(top + stroke / 2.0),
            (covers_column && is_box).then_some(bottom + stroke / 2.0),
        ].into_iter().flatten()
    }).filter(|edge| *edge < y - 0.5).fold(page, f32::max)
}

// Image and shading bounds aren't included in the path trace. Do not move
// a column in a stream with paint whose position we cannot check.
pub(super) fn has_only_located_paint(content: &ContentStream, path: &[usize]) -> bool {
    (0..=path.len()).filter_map(|depth| form_stream(content, &path[..depth]))
        .all(|stream| stream.operators.iter().enumerate().all(|(i, op)| {
            match op.operator {
                Operator::InlineImage { .. } | Operator::PaintShading { .. } => false,
                Operator::Do { .. } => stream.forms.iter().any(|form| {
                    form.operator_index == i && matches!(form.kind, super::SurfaceKind::Form)
                }),
                _ => true,
            }
        }))
}

pub(super) fn has_successor(
    trace: &PageTrace,
    first: &TraceGlyph,
    anchors: &[TextAnchor],
    right: f32,
) -> bool {
    let origin = first.glyph.line_matrix.multiply(&first.ctm);
    let limit = floor(trace, first, origin.e, origin.f, right);
    let absolute = anchors[first.glyph.id.operator].absolute;
    trace.glyphs.iter().any(|g| {
        if g.glyph.id.path != first.glyph.id.path || g.clip != first.clip
            || !horizontal(g) || !supported_glyph(trace, g)
        {
            return false;
        }
        let m = g.glyph.line_matrix.multiply(&g.ctm);
        (m.e - origin.e).abs() <= 0.8 && limit < m.f && m.f < origin.f - 0.8
            && anchors.get(g.glyph.id.operator).and_then(|p| p.absolute)
                .is_some_and(|a| Some(a) > absolute)
    })
}

/// Rewrite only the absolute placement of wholly public text blocks. Their
/// original shows stay in the same paint order and retain their own styling.
pub(super) fn apply(
    trace: &PageTrace,
    content: &ContentStream,
    anchors: &TextAnchors,
    occupied: &HashSet<GlyphId>,
    edits: BTreeMap<Vec<usize>, Vec<Edit>>,
    page: &mut super::PagePlan,
    entries: &mut Vec<ReplacementEntry>,
) {
    for (path, edits) in edits {
        let Some(owner) = form_stream(content, &path) else { continue };
        let anchors = &anchors[&path];
        let by_anchor: BTreeMap<_, _> = edits.iter().map(|edit| (edit.anchor, edit)).collect();
        let mut groups = BTreeMap::<usize, Vec<&TraceGlyph>>::new();
        for glyph in trace.glyphs.iter().filter(|g| g.glyph.id.path.as_ref() == path) {
            if let Some(anchor) = anchors.get(glyph.glyph.id.operator).and_then(|p| p.absolute) {
                groups.entry(anchor).or_default().push(glyph);
            }
        }
        let mut blocks = Vec::new();
        for (anchor, glyphs) in groups {
            let first = glyphs[0];
            let origin = first.glyph.line_matrix.multiply(&first.ctm);
            let edit = by_anchor.get(&anchor).copied();
            if edit.is_none() && glyphs.iter().all(|glyph| occupied.contains(&glyph.glyph.id)) {
                continue;
            }
            let can_move = glyphs.iter().all(|glyph| {
                glyph.ctm == first.ctm && glyph.clip == first.clip && horizontal(glyph)
                    && supported_glyph(trace, glyph) && (edit.is_some() || !occupied.contains(&glyph.glyph.id))
            });
            // For a regenerated block, every height and width input below
            // comes from the fake and the public container.
            let (top, bottom, right) = if let Some(edit) = edit {
                (origin.f + axis_y(first) * 0.8,
                    origin.f - edit.lines.saturating_sub(1) as f32 * edit.pitch - axis_y(first) * 0.25,
                    edit.right)
            } else {
                glyphs.iter().fold((f32::NEG_INFINITY, f32::INFINITY, origin.e), |acc, g| {
                    let y = baseline(g);
                    let end = g.glyph.rendering_matrix.e + g.glyph.advance.x;
                    (acc.0.max(y + axis_y(g) * 0.8), acc.1.min(y - axis_y(g) * 0.25), acc.2.max(end))
                })
            };
            blocks.push(Block { anchor, glyphs, x: origin.e, y: origin.f, top, bottom, right, can_move, edit });
        }
        blocks.sort_by(|a, b| b.y.total_cmp(&a.y).then(a.anchor.cmp(&b.anchor)));

        let mut accounted = HashSet::new();
        for (index, start) in blocks.iter().enumerate() {
            if accounted.contains(&index) || !start.can_move || start.edit.is_none() {
                continue;
            }
            let mut chain = vec![index];
            let Some(edit) = start.edit else { continue };
            let mut limit = floor(trace, start.glyphs[0], start.x, start.y, start.right)
                .max(edit.report.container[3]);
            let mut last = start;
            for (i, next) in blocks.iter().enumerate().skip(index + 1) {
                if next.y >= last.y - 0.8 || next.right <= start.x || next.x >= start.right {
                    continue;
                }
                if next.y <= limit {
                    break;
                }
                let shares_column = (next.x - start.x).abs() <= 0.8
                    && next.glyphs[0].clip == start.glyphs[0].clip;
                let has_fixed_paint = if last.anchor < next.anchor {
                    owner.operators[last.anchor + 1..next.anchor].iter().any(|op| {
                        matches!(op.operator, Operator::Do { .. } | Operator::InlineImage { .. })
                    })
                } else {
                    true
                };
                if !next.can_move || !shares_column || has_fixed_paint || accounted.contains(&i)
                    || next.right > start.right + 0.8
                {
                    limit = limit.max(next.top);
                    break;
                }
                chain.push(i);
                last = next;
            }
            let mut positions = vec![start.y];
            for pair in chain.windows(2) {
                let a = &blocks[pair[0]];
                let b = &blocks[pair[1]];
                let previous = positions[positions.len() - 1];
                let y = if let Some(edit) = a.edit {
                    let minimum = axis_y(b.glyphs[0]) * 0.8 + axis_y(a.glyphs[0]) * 0.25;
                    // The distance between authored first-line anchors contains
                    // whole leading steps. Remove those steps without inspecting
                    // the source's affected lines or their extent.
                    let extra = (a.y - b.y - minimum).rem_euclid(edit.pitch);
                    let extra = if edit.pitch - extra < 0.01 { 0.0 } else { extra };
                    let gap = ((minimum + extra) * 100.0).round() / 100.0;
                    previous - edit.lines.saturating_sub(1) as f32 * edit.pitch - gap
                } else {
                    previous - (a.y - b.y)
                };
                positions.push(y);
            }
            let overflow = chain.iter().zip(&positions).any(|(&i, &y)| {
                blocks[i].bottom + y - blocks[i].y < limit - 0.01
            });
            for (&i, &y) in chain.iter().zip(&positions) {
                let block = &blocks[i];
                accounted.insert(i);
                if let Some(edit) = block.edit {
                    let Some(lines) = page.streams.get_mut(&path)
                        .and_then(|lines| lines.get_mut(edit.runs.clone())) else { continue };
                    if overflow {
                        let mut entry = edit.report.clone();
                        entry.kind = ReplacementKind::StackOverflow;
                        entries.push(entry);
                        for line in lines {
                            let [left, right, _, _] = edit.report.container;
                            line.clip = Some([left, right, edit.top, edit.fixed_bottom]);
                        }
                    } else {
                        for line in lines {
                            line.baseline += y - block.y;
                        }
                    }
                } else if !overflow {
                    let first = block.glyphs[0];
                    let Some(inverse) = invert_affine(&first.ctm) else { continue };
                    let shift = y - block.y;
                    page.anchors.entry(path.clone()).or_default().insert(block.anchor, [inverse.c * shift, inverse.d * shift]);
                    page.moved.extend(block.glyphs.iter().map(|g| (g.glyph.id.clone(), shift)));
                }
            }
        }
    }
}

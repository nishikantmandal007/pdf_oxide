//! Recover rectangular faces from axis-aligned, painted boundaries.

use super::{invalid, Bounds, ContainerProvenance, EPS};
use crate::geometry::Point;
use crate::maya::stream::SurfaceKind;
use crate::maya::trace::{PageTrace, PathSegment, Subpath};
use crate::Result;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Clone, Copy, Debug)]
pub(super) struct Cell {
    pub bounds: Bounds,
    pub interior: Bounds,
    pub provenance: ContainerProvenance,
}

#[derive(Clone, Copy)]
struct Edge {
    at: f32,
    lo: f32,
    hi: f32,
    half_width: f32,
}

fn rectangle(path: &Subpath, scale: f32) -> Option<Bounds> {
    let points = vertices(path, scale)?;
    let bounds = Bounds::of(&points)?;
    let mut mask = 0;
    for point in &points {
        let x = if close(point.x, bounds.l) { 0 } else if close(point.x, bounds.r) { 1 } else { return None };
        let y = if close(point.y, bounds.b) { 0 } else if close(point.y, bounds.t) { 2 } else { return None };
        mask |= 1 << (x + y);
    }
    (mask == 15 && points.windows(2).all(|v| axis(v[0], v[1]))
        && axis(*points.first()?, *points.last()?)).then_some(bounds)
}

fn vertices(path: &Subpath, scale: f32) -> Option<Vec<Point>> {
    let unscale = |p: Point| Point { x: p.x / scale, y: p.y / scale };
    if let Some(quad) = path.rectangle {
        return Some(quad.into_iter().chain([quad[0]]).map(unscale).collect());
    }
    let mut points = vec![unscale(path.start)];
    for segment in &path.segments {
        let PathSegment::Line(point) = segment else { return None };
        points.push(unscale(*point));
    }
    if path.closed {
        points.push(points[0]);
    }
    Some(points)
}

fn axis(a: Point, b: Point) -> bool {
    close(a.x, b.x) || close(a.y, b.y)
}

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() <= EPS
}

// None means the exact intersection is not a single supported rectangle.
pub(super) fn clip_boxes(trace: &PageTrace, page: Bounds, scale: f32) -> Result<Vec<Option<Bounds>>> {
    let mut result: Vec<Option<Bounds>> = Vec::with_capacity(trace.clips.len());
    for (index, clip) in trace.clips.iter().enumerate() {
        let parent = match clip.parent {
            Some(parent) if parent < index => result[parent],
            Some(_) => return Err(invalid("invalid clip ancestry")),
            None => Some(page),
        };
        let bounds = match clip.path.as_slice() {
            [path] => rectangle(path, scale),
            _ => None,
        };
        result.push(parent.zip(bounds).and_then(|(a, b)| a.intersection(b)));
    }
    Ok(result)
}

pub(super) fn cells(
    trace: &PageTrace,
    page: Bounds,
    clips: &[Option<Bounds>],
    scale: f32,
) -> Result<Vec<Cell>> {
    let side_paths: BTreeSet<&[usize]> = trace.surfaces.iter()
        .filter(|surface| !matches!(surface.kind, SurfaceKind::Form))
        .map(|surface| surface.path.as_ref()).collect();
    let mut fills = Vec::new();
    let mut horizontal = Vec::new();
    let mut vertical = Vec::new();
    for paint in &trace.geometry {
        let visibility = trace.visibility.get(paint.visibility)
            .ok_or_else(|| invalid("invalid path visibility index"))?;
        if !visibility.default_visible || visibility.soft_mask
            || (1..=paint.source.path.len()).any(|i| side_paths.contains(&paint.source.path[..i]))
        {
            continue;
        }
        let clip = match paint.clip {
            Some(index) => *clips.get(index).ok_or_else(|| invalid("invalid path clip index"))?,
            None => Some(page),
        };
        let Some(clip) = clip else { continue };
        for path in &paint.path {
            let fill = if paint.fill.is_some() && visibility.fill_alpha > 0.0 {
                rectangle(path, scale).and_then(|rect| clip.intersection(rect))
            } else {
                None
            };
            if let Some(rect) = fill {
                let (w, h) = (rect.width(), rect.height());
                if w >= 4.0 && h >= 4.0 && rect.area() < 0.9 * page.area() {
                    fills.push(Cell {
                        bounds: rect,
                        interior: rect,
                        provenance: ContainerProvenance::FilledCell,
                    });
                } else if h <= 2.0 && w >= 4.0 {
                    horizontal.push(Edge { at: rect.b + h / 2.0, lo: rect.l, hi: rect.r, half_width: h / 2.0 });
                } else if w <= 2.0 && h >= 4.0 {
                    vertical.push(Edge { at: rect.l + w / 2.0, lo: rect.b, hi: rect.t, half_width: w / 2.0 });
                }
            }
            let Some(width) = paint.line_width.filter(|_| visibility.stroke_alpha > 0.0) else { continue };
            let Some(points) = vertices(path, scale) else { continue };
            // Perpendicular half-width is the support of the transformed pen.
            let m = paint.source.ctm;
            let (hx, hy) = (width.abs() / 2.0 * m.a.hypot(m.c) / scale, width.abs() / 2.0 * m.b.hypot(m.d) / scale);
            for edge in points.windows(2) {
                let (a, b) = (edge[0], edge[1]);
                if close(a.y, b.y) && a.y >= clip.b - EPS && a.y <= clip.t + EPS {
                    push(&mut horizontal, a.y, a.x, b.x, clip.l, clip.r, hy);
                } else if close(a.x, b.x) && a.x >= clip.l - EPS && a.x <= clip.r + EPS {
                    push(&mut vertical, a.x, a.y, b.y, clip.b, clip.t, hx);
                }
            }
        }
    }

    if !horizontal.is_empty() || !vertical.is_empty() {
        for fill in &fills {
            let b = fill.bounds;
            for at in [b.b, b.t] {
                horizontal.push(Edge { at, lo: b.l, hi: b.r, half_width: 0.0 });
            }
            for at in [b.l, b.r] {
                vertical.push(Edge { at, lo: b.b, hi: b.t, half_width: 0.0 });
            }
        }
    }
    let mut cells = faces(merge(horizontal), merge(vertical))?;
    cells.retain(|cell| !fills.iter().any(|fill| {
        let a = cell.bounds;
        let b = fill.bounds;
        (a.l - b.l).abs() < 0.8 && (a.r - b.r).abs() < 0.8
            && (a.b - b.b).abs() < 0.8 && (a.t - b.t).abs() < 0.8
    }));
    cells.append(&mut fills);
    cells.sort_by(|a, b| a.bounds.area().total_cmp(&b.bounds.area())
        .then_with(|| a.provenance.cmp(&b.provenance))
        .then_with(|| a.bounds.cmp(b.bounds)));
    cells.dedup_by(|a, b| a.provenance == b.provenance && a.bounds == b.bounds);
    Ok(cells)
}

fn push(edges: &mut Vec<Edge>, at: f32, a: f32, b: f32, min: f32, max: f32, half_width: f32) {
    let (lo, hi) = (a.min(b).max(min), a.max(b).min(max));
    if hi - lo > EPS && half_width.is_finite() {
        edges.push(Edge { at, lo, hi, half_width });
    }
}

fn merge(mut edges: Vec<Edge>) -> Vec<Edge> {
    edges.sort_by(|a, b| a.at.total_cmp(&b.at));
    let mut merged: Vec<Edge> = Vec::new();
    let mut rest = edges.as_mut_slice();
    while let Some(first) = rest.first() {
        let at = first.at;
        let end = rest.partition_point(|edge| close(edge.at, at));
        let (group, remaining) = rest.split_at_mut(end);
        group.sort_by(|a, b| a.lo.total_cmp(&b.lo));
        for edge in group {
            if let Some(last) = merged.last_mut().filter(|last| last.at == at && edge.lo <= last.hi + EPS) {
                last.hi = last.hi.max(edge.hi);
                last.half_width = last.half_width.max(edge.half_width);
            } else {
                merged.push(Edge { at, ..*edge });
            }
        }
        rest = remaining;
    }
    merged
}

// Each vertex has an outgoing half-edge in each compass direction. A bounded
// face is walked counterclockwise by taking the first clockwise turn from the
// incoming edge's reverse. Degree-one edges simply turn back.
fn faces(horizontal: Vec<Edge>, vertical: Vec<Edge>) -> Result<Vec<Cell>> {
    if horizontal.len().saturating_mul(vertical.len()) > 8_000_000 {
        return Err(invalid("painted grid exceeds the intersection budget"));
    }
    type Links = [Option<(usize, f32)>; 4];
    let mut points = Vec::new();
    let mut links: Vec<Links> = Vec::new();
    let mut last_vertical = BTreeMap::new();
    for h in horizontal {
        let mut last_horizontal = None;
        for (index, v) in vertical.iter().enumerate() {
            if h.lo - EPS > v.at || h.hi + EPS < v.at || v.lo - EPS > h.at || v.hi + EPS < h.at {
                continue;
            }
            if points.len() >= 250_000 {
                return Err(invalid("painted grid exceeds the vertex budget"));
            }
            let id = points.len();
            points.push(Point { x: v.at, y: h.at });
            links.push([None; 4]);
            for (prior, dir, width) in [
                (last_horizontal.replace(id), 0, h.half_width),
                (last_vertical.insert(index, id), 1, v.half_width),
            ] {
                if let Some(prior) = prior {
                    links[prior][dir] = Some((id, width));
                    links[id][dir + 2] = Some((prior, width));
                }
            }
        }
    }

    let mut cells = Vec::new();
    let mut seen = vec![[false; 4]; points.len()];
    for start in 0..points.len() {
        for direction in 0..4 {
            let (mut vertex, mut dir) = (start, direction);
            let mut polygon: VecDeque<(Point, usize, f32)> = VecDeque::new();
            while let Some((next, width)) = links[vertex][dir].filter(|_| !seen[vertex][dir]) {
                seen[vertex][dir] = true;
                if polygon.back().is_some_and(|(_, prior, _)| (*prior + 2) % 4 == dir) {
                    polygon.pop_back();
                } else {
                    polygon.push_back((points[vertex], dir, width));
                }
                vertex = next;
                let reverse = (dir + 2) % 4;
                let Some(turn) = (1..=4).map(|i| (reverse + 4 - i) % 4)
                    .find(|&d| links[vertex][d].is_some()) else { break };
                dir = turn;
            }
            while polygon.front().zip(polygon.back()).is_some_and(|(a, b)| (a.1 + 2) % 4 == b.1) {
                polygon.pop_front();
                polygon.pop_back();
            }
            if (vertex, dir) != (start, direction) || polygon.len() < 4 {
                continue;
            }
            let mut widths = [0.0_f32; 4];
            let mut twice_area = 0.0;
            let mut corners = 0;
            let origin = polygon[0].0;
            for i in 0..polygon.len() {
                let (p, dir, width) = polygon[i];
                let (q, next_dir, _) = polygon[(i + 1) % polygon.len()];
                corners += usize::from(dir != next_dir);
                widths[dir] = widths[dir].max(width);
                twice_area += (p.x - origin.x) * (q.y - origin.y) - (q.x - origin.x) * (p.y - origin.y);
            }
            if corners != 4 || twice_area <= 0.0 {
                continue;
            }
            let vertices: Vec<_> = polygon.into_iter().map(|(p, _, _)| p).collect();
            if let Some(bounds) = Bounds::of(&vertices) {
                let interior = Bounds {
                    l: bounds.l + widths[3], r: bounds.r - widths[1],
                    t: bounds.t - widths[2], b: bounds.b + widths[0],
                };
                if interior.width() >= 4.0 && interior.height() >= 4.0 {
                    cells.push(Cell { bounds, interior, provenance: ContainerProvenance::StrokedGridCell });
                }
            }
        }
    }
    Ok(cells)
}

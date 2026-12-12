use super::{Clip, FillRule, PageTrace, PaintedPath, PathSegment, Subpath, TraceSource};
use crate::{content::{Matrix, Operator}, geometry::Point, Error, Result};

/// The PDF current path is stream-local and independent of q/Q.
#[derive(Default)]
pub(in crate::maya) struct CurrentPath {
    subpaths: Vec<Subpath>,
    pending_clip: Option<(FillRule, TraceSource)>,
}

impl Subpath {
    pub(in crate::maya) fn rect(corners: [Point; 4]) -> Self {
        Self { start: corners[0], segments: Vec::new(), closed: true, rectangle: Some(corners) }
    }

    /// Four corners of a rectangle constructed by `re` or by a surface BBox.
    pub fn rectangle_corners(&self) -> Option<[Point; 4]> {
        self.rectangle
    }

    pub(in crate::maya) fn has_edges(&self) -> bool {
        self.rectangle.is_some() || !self.segments.is_empty()
    }

}

impl CurrentPath {
    pub(in crate::maya) fn apply(
        &mut self,
        operator: &Operator,
        ctm: Matrix,
        source: impl Fn() -> TraceSource,
        trace: &mut PageTrace,
        clip: &mut Option<usize>,
        visibility: usize,
        line_width: f32,
        text_outline: bool,
    ) -> Result<Option<[Point; 4]>> {
        use Operator::*;
        let point = |x, y| {
            let p = ctm.transform_point(x, y);
            if p.x.is_finite() && p.y.is_finite() {
                Ok(p)
            } else {
                Err(Error::InvalidPdf("nonfinite transformed path point".into()))
            }
        };
        let (fill, stroke, close) = match operator {
            MoveTo { x, y } => {
                self.move_to(point(*x, *y)?);
                return Ok(None);
            },
            LineTo { x, y } => {
                self.segment(PathSegment::Line(point(*x, *y)?))?;
                return Ok(None);
            },
            CurveTo { x1, y1, x2, y2, x3, y3 } => {
                self.segment(PathSegment::Cubic([point(*x1, *y1)?, point(*x2, *y2)?, point(*x3, *y3)?]))?;
                return Ok(None);
            },
            CurveToV { x2, y2, x3, y3 } => {
                let start = self.current_point()?;
                self.segment(PathSegment::Cubic([start, point(*x2, *y2)?, point(*x3, *y3)?]))?;
                return Ok(None);
            },
            CurveToY { x1, y1, x3, y3 } => {
                let end = point(*x3, *y3)?;
                self.segment(PathSegment::Cubic([point(*x1, *y1)?, end, end]))?;
                return Ok(None);
            },
            Rectangle { x, y, width, height } => {
                let corners = [
                    point(*x, *y)?,
                    point(x + width, *y)?,
                    point(x + width, y + height)?,
                    point(*x, y + height)?,
                ];
                self.subpaths.push(Subpath::rect(corners));
                return Ok(None);
            },
            ClosePath => {
                self.close();
                return Ok(None);
            },
            ClipNonZero | ClipEvenOdd => {
                let rule = if matches!(operator, ClipNonZero) { FillRule::NonZero } else { FillRule::EvenOdd };
                if self.pending_clip.replace((rule, source())).is_some() {
                    return Err(Error::InvalidPdf("duplicate W/W* on the current path".into()));
                }
                return Ok(None);
            },
            Stroke => (None, true, false),
            CloseAndStroke => (None, true, true),
            Fill => (Some(FillRule::NonZero), false, false),
            FillEvenOdd => (Some(FillRule::EvenOdd), false, false),
            FillStroke => (Some(FillRule::NonZero), true, false),
            FillStrokeEvenOdd => (Some(FillRule::EvenOdd), true, false),
            CloseFillStroke => (Some(FillRule::NonZero), true, true),
            CloseFillStrokeEvenOdd => (Some(FillRule::EvenOdd), true, true),
            EndPath => (None, false, false),
            _ => return Ok(None),
        };
        if close {
            self.close();
        }
        let path = std::mem::take(&mut self.subpaths);
        let pending = self.pending_clip.take();
        let painted = !text_outline && (fill.is_some() || stroke) && path.iter().any(Subpath::has_edges);
        if painted {
            let (polylines, bounds) = match path.as_slice() {
                [subpath] if !stroke => match subpath.rectangle {
                    Some(corners) => (Vec::new(), rectangle_bounds(corners)),
                    None => polylines(&path, true)?,
                },
                _ => polylines(&path, fill.is_some() && !stroke)?,
            };
            let path_for_clip = pending.as_ref().map(|_| path.clone());
            trace.geometry.push(PaintedPath {
                source: source(),
                order: trace.geometry.len() + trace.glyphs.len(),
                clip: *clip,
                visibility,
                fill,
                line_width: stroke.then_some(line_width),
                path,
                polylines,
                bounds,
            });
            return Ok(path_for_clip.and_then(|path| Self::install_clip(trace, clip, pending, path)));
        }
        Ok(Self::install_clip(trace, clip, pending, path))
    }

    fn install_clip(
        trace: &mut PageTrace,
        clip: &mut Option<usize>,
        pending: Option<(FillRule, TraceSource)>,
        path: Vec<Subpath>,
    ) -> Option<[Point; 4]> {
        let (rule, source) = pending?;
        let rectangle = match path.as_slice() {
            [subpath] => subpath.rectangle_corners(),
            _ => None,
        };
        let parent = *clip;
        *clip = Some(trace.clips.len());
        trace.clips.push(Clip { parent, source, rule, path, implicit_bbox: false });
        rectangle
    }

    pub(in crate::maya) fn finish(self) -> Result<()> {
        if self.pending_clip.is_some() {
            return Err(Error::InvalidPdf("unterminated W/W* at end of stream".into()));
        }
        Ok(())
    }

    fn move_to(&mut self, start: Point) {
        self.subpaths.push(Subpath { start, segments: Vec::new(), closed: false, rectangle: None });
    }

    fn current_point(&self) -> Result<Point> {
        let subpath = self.subpaths.last().ok_or_else(|| Error::InvalidPdf("path has no current point".into()))?;
        Ok(match (subpath.closed, subpath.segments.last()) {
            (false, Some(PathSegment::Line(end) | PathSegment::Cubic([_, _, end]))) => *end,
            _ => subpath.start,
        })
    }

    fn segment(&mut self, segment: PathSegment) -> Result<()> {
        if let Some(subpath) = self.subpaths.last() {
            if subpath.closed {
                self.move_to(subpath.start);
            }
        }
        self.subpaths.last_mut().ok_or_else(|| Error::InvalidPdf("path has no current point".into()))?.segments.push(segment);
        Ok(())
    }

    fn close(&mut self) {
        if let Some(subpath) = self.subpaths.last_mut() {
            subpath.closed = true;
        }
    }
}

fn polylines(path: &[Subpath], fill: bool) -> Result<(Vec<Vec<Point>>, [f32; 4])> {
    let mut bounds = [f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY];
    let mut include = |p: Point| extend_bounds(&mut bounds, p);
    let mut result = Vec::with_capacity(path.len());
    let mut budget = 1_000_000usize;
    for subpath in path {
        if let Some(corners) = subpath.rectangle {
            corners.into_iter().for_each(&mut include);
            result.push([corners[0], corners[1], corners[2], corners[3], corners[0]].to_vec());
            continue;
        }
        let mut points = vec![subpath.start];
        let mut start = subpath.start;
        include(start);
        for &segment in &subpath.segments {
            match segment {
                PathSegment::Line(end) => {
                    points.push(end);
                    include(end);
                    start = end;
                },
                PathSegment::Cubic([a, b, end]) => {
                    // The control hull is a conservative bound for the exact curve.
                    for p in [a, b, end] {
                        include(p);
                    }
                    flatten([start, a, b, end], &mut points, &mut budget, 0)?;
                    start = end;
                },
            }
        }
        if (fill || subpath.closed) && start != subpath.start {
            points.push(subpath.start);
        }
        result.push(points);
    }
    Ok((result, bounds))
}

fn extend_bounds(bounds: &mut [f32; 4], p: Point) {
    *bounds = [bounds[0].min(p.x), bounds[1].min(p.y), bounds[2].max(p.x), bounds[3].max(p.y)];
}

fn rectangle_bounds([start, a, b, c]: [Point; 4]) -> [f32; 4] {
    let mut bounds = [start.x, start.y, start.x, start.y];
    for point in [a, b, c] {
        extend_bounds(&mut bounds, point);
    }
    bounds
}

fn flatten([p, a, b, q]: [Point; 4], points: &mut Vec<Point>, budget: &mut usize, depth: usize) -> Result<()> {
    let delta = |p: Point, a: Point, b: Point| {
        let (dx, dy) = (f64::from(b.x) - f64::from(a.x), f64::from(b.y) - f64::from(a.y));
        let (px, py) = (f64::from(p.x) - f64::from(a.x), f64::from(p.y) - f64::from(a.y));
        let len = dx * dx + dy * dy;
        let t = if len == 0.0 { 0.0 } else { ((px * dx + py * dy) / len).clamp(0.0, 1.0) };
        (px - t * dx).hypot(py - t * dy)
    };
    if depth == 20 || *budget == 0 {
        return Err(Error::Unsupported("trace curve subdivision limit".into()));
    }
    if delta(a, p, q).max(delta(b, p, q)) <= 0.01 {
        *budget -= 1;
        points.push(q);
        return Ok(());
    }
    let mid = |p: Point, q: Point| Point { x: p.x * 0.5 + q.x * 0.5, y: p.y * 0.5 + q.y * 0.5 };
    let (pa, ab, bq) = (mid(p, a), mid(a, b), mid(b, q));
    let (left, right) = (mid(pa, ab), mid(ab, bq));
    let center = mid(left, right);
    flatten([p, pa, left, center], points, budget, depth + 1)?;
    flatten([center, right, bq, q], points, budget, depth + 1)
}

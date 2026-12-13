//! Find column gutters supported by public rows, each valid inside a band.
//!
//! A gutter is a vertical strip that no public run crosses, with public runs
//! on both sides, over a band of consecutive rows. The band ends at the first
//! public row that crosses the strip, so a header or key/value block never
//! cuts the prose below it. Every distance is measured in the median public
//! text size, which keeps the result the same at any page scale. A run marked
//! tainted is open on the right: its ink can veto a gutter it crosses, but
//! its right end is never evidence for one.

use super::{Bounds, Line, EPS};

#[derive(Clone, Copy, Debug)]
pub(super) struct Cut {
    pub x: f32,
    pub top: f32,
    pub bottom: f32,
}

impl Cut {
    pub fn active(&self, y: f32) -> bool {
        y <= self.top + EPS && y >= self.bottom - EPS
    }
}

pub(super) fn split<'a>(bounds: Bounds, rows: impl Iterator<Item = &'a [Line]>) -> Vec<Cut> {
    let rows: Vec<&[Line]> = rows
        .filter(|runs| !runs.is_empty() && runs.iter().all(|run| !run.affected))
        .collect();
    let mut sizes: Vec<f32> = rows.iter().flat_map(|runs| runs.iter().map(|run| run.size))
        .filter(|size| *size > 0.0).collect();
    if rows.len() < 2 || sizes.is_empty() {
        return Vec::new();
    }
    sizes.sort_by(f32::total_cmp);
    let em = sizes[sizes.len() / 2];

    let mut candidates: Vec<(f32, f32)> = rows.iter().flat_map(|runs| runs.windows(2)
        .filter(|pair| !pair[0].tainted && pair[1].left - pair[0].right >= 1.1 * em)
        .map(|pair| (pair[0].right, pair[1].left))).collect();
    candidates.extend(projection_gaps(&rows, 1.2 * em));
    candidates.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));

    let mut cuts: Vec<Cut> = Vec::new();
    for (gap_left, gap_right) in candidates {
        for cut in bands(&rows, gap_left, gap_right, em) {
            if cut.x - bounds.l < 1.25 * em || bounds.r - cut.x < 1.25 * em {
                continue;
            }
            let duplicate = cuts.iter().any(|other| (other.x - cut.x).abs() < 0.5 * em
                && other.bottom <= cut.top && cut.bottom <= other.top);
            if !duplicate {
                cuts.push(cut);
            }
        }
    }
    cuts.sort_by(|a, b| a.x.total_cmp(&b.x).then(b.top.total_cmp(&a.top)));
    cuts
}

// Empty intervals in the x-projection of all public runs. They catch
// staggered columns whose rows never share a baseline.
fn projection_gaps(rows: &[&[Line]], min_width: f32) -> Vec<(f32, f32)> {
    let mut spans: Vec<(f32, f32)> = rows.iter().flat_map(|runs| runs.iter().enumerate().map(|(i, run)| {
        let end = if run.tainted { runs.get(i + 1).map_or(f32::INFINITY, |next| next.left) } else { run.right };
        (run.left, end)
    })).collect();
    spans.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut gaps = Vec::new();
    let mut right = f32::NEG_INFINITY;
    for (left, end) in spans {
        if right.is_finite() && left - right >= min_width {
            gaps.push((right, left));
        }
        right = right.max(end);
    }
    gaps
}

// Bands of consecutive rows in which the strip [gap_left, gap_right] stays
// empty. A crossing public row closes the band; the band reaches halfway to
// the crossing rows around it, or to the container edge when none exists.
fn bands(rows: &[&[Line]], gap_left: f32, gap_right: f32, em: f32) -> Vec<Cut> {
    let mut result = Vec::new();
    let mut band: Vec<&[Line]> = Vec::new();
    let mut above = f32::INFINITY;
    for runs in rows.iter().copied().map(Some).chain(std::iter::once(None)) {
        let crossing = match runs {
            Some(runs) => runs.iter().any(|run| run.left < gap_right - EPS && run.right > gap_left + EPS),
            None => true,
        };
        if !crossing {
            band.extend(runs);
            continue;
        }
        let below = runs.map_or(f32::NEG_INFINITY, |runs| runs[0].y);
        if let Some(mut cut) = band_cut(&band, (gap_left + gap_right) / 2.0, em) {
            let highest = band[0][0].y;
            let lowest = band[band.len() - 1][0].y;
            cut.top = if above.is_finite() { (above + highest) / 2.0 } else { f32::INFINITY };
            cut.bottom = if below.is_finite() { (below + lowest) / 2.0 } else { f32::NEG_INFINITY };
            result.push(cut);
        }
        band.clear();
        above = below;
    }
    result
}

fn band_cut(band: &[&[Line]], center: f32, em: f32) -> Option<Cut> {
    let runs = || band.iter().flat_map(|runs| runs.iter()).filter(|run| !run.tainted);
    let left_edge = runs().filter(|run| run.right <= center).map(|run| run.right).fold(f32::NEG_INFINITY, f32::max);
    let right_edge = runs().filter(|run| run.left >= center).map(|run| run.left).fold(f32::INFINITY, f32::min);
    let width = right_edge - left_edge;
    if !width.is_finite() {
        return None;
    }
    let paired = band.iter().filter(|runs| runs.iter().any(|run| !run.tainted && run.right <= center)
        && runs.iter().any(|run| run.left >= center)).count();
    let left_count = runs().filter(|run| run.right <= center).count();
    let right_count = runs().filter(|run| run.left >= center).count();
    let supported = (paired >= 2 && width >= 0.75 * em)
        || (left_count >= 3 && right_count >= 3 && width >= 1.2 * em);
    if !supported {
        return None;
    }
    // Keep most of the gutter for a ragged side, so a longer replacement
    // still fits; a side with aligned edges needs no slack.
    let tolerance = 0.1 * em;
    let aligned = |values: Vec<f32>| values.iter().all(|v| (v - values[0]).abs() <= tolerance);
    let right_aligned = aligned(runs().filter(|run| run.left >= center).map(|run| run.left).collect());
    let left_aligned = aligned(runs().filter(|run| run.right <= center).map(|run| run.right).collect());
    let slack = (0.35 * em).min(width / 2.0);
    let x = if right_aligned && !left_aligned {
        right_edge - slack
    } else if left_aligned && !right_aligned {
        left_edge + slack
    } else {
        (left_edge + right_edge) / 2.0
    };
    Some(Cut { x, top: f32::INFINITY, bottom: f32::NEG_INFINITY })
}

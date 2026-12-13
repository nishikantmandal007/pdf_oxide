//! Measure and place clean runs using the slot's public writing frame.

use std::ops::Range;

use unicode_linebreak::linebreaks;

use super::{Alignment, FontCatalog, FontChoice, FontRun, LayoutSlot, ReplacementKind, Style};

pub(super) struct Run {
    pub(super) style: Style,
    pub(super) text: String,
    pub(super) font: FontRun,
    pub(super) choice: FontChoice,
}

pub(super) struct PaintRun {
    pub(super) run: Run,
    pub(super) positions: Vec<(f32, f32)>,
    pub(super) baseline: f32,
}

pub(super) struct Flow {
    pub(super) runs: Vec<PaintRun>,
    pub(super) lines: usize,
    pub(super) flags: Vec<ReplacementKind>,
    pub(super) clip: Option<[f32; 4]>,
}

pub(super) struct Frame<'a> {
    pub(super) slot: &'a LayoutSlot,
    pub(super) first_baseline: f32,
    pub(super) pitch: f32,
    pub(super) bottom: f32,
    pub(super) descent: f32,
    pub(super) paragraph: bool,
    pub(super) can_wrap: bool,
}

struct Paragraph {
    text: String,
    runs: Vec<(Range<usize>, Run)>,
}

impl Paragraph {
    fn new(runs: Vec<Run>) -> Self {
        let mut text = String::new();
        let runs = runs.into_iter().map(|run| {
            let start = text.len();
            text.push_str(&run.text);
            (start..text.len(), run)
        }).collect();
        Self { text, runs }
    }

    fn shape(&self, fonts: &FontCatalog, line: Range<usize>) -> Vec<Run> {
        self.runs.iter().filter_map(|(span, run)| {
            let lo = line.start.max(span.start);
            let hi = line.end.min(span.end);
            if lo >= hi {
                return None;
            }
            let range = lo - span.start..hi - span.start;
            Some(Run {
                font: fonts.slice(&run.font, &run.text, range.clone()),
                text: run.text[range].to_owned(),
                style: run.style.clone(),
                choice: run.choice,
            })
        }).collect()
    }

    fn trim_end(&self, range: Range<usize>, encoded_spaces: bool) -> Range<usize> {
        let text = self.text[range.clone()].trim_end_matches(|ch| {
            ch == ' ' || (encoded_spaces && ch == '\u{a0}')
        });
        range.start..range.start + text.len()
    }

    fn wrap(&self, fonts: &FontCatalog, width: f32, encoded_spaces: bool) -> Vec<Vec<Run>> {
        // UAX #14 sees ordinary separators when the public font uses NBSP
        // codes for them. Position and emit the original clean characters.
        let mut offsets = Vec::new();
        let break_text = if encoded_spaces {
            let mut text = String::with_capacity(self.text.len());
            offsets.resize(self.text.len() + 1, 0);
            for (offset, ch) in self.text.char_indices() {
                text.push(if ch == '\u{a0}' { ' ' } else { ch });
                offsets[text.len()] = offset + ch.len_utf8();
            }
            text
        } else {
            self.text.clone()
        };
        let mut lines = Vec::new();
        let mut start = 0;
        let mut pending: Option<(usize, Vec<Run>)> = None;
        for (offset, _) in linebreaks(&break_text) {
            let end = if encoded_spaces { offsets[offset] } else { offset };
            let mut candidate = self.shape(fonts, self.trim_end(start..end, encoded_spaces));
            if advance(&candidate, 1.0, 1.0) > width {
                if let Some((break_at, previous)) = pending.take() {
                    lines.push(previous);
                    start = break_at;
                    candidate = self.shape(fonts, self.trim_end(start..end, encoded_spaces));
                }
            }
            pending = Some((end, candidate));
        }
        if let Some((_, line)) = pending {
            lines.push(line);
        }
        lines
    }
}

pub(super) fn fit(
    runs: Vec<Run>,
    fonts: &FontCatalog,
    frame: Frame<'_>,
    encoded_spaces: bool,
) -> Flow {
    use ReplacementKind as K;

    let mut flow = Flow { runs: Vec::new(), lines: 0, flags: Vec::new(), clip: None };
    if runs.is_empty() {
        return flow;
    }

    let [left, right, top, _] = frame.slot.container;
    let left = left + frame.slot.padding_left;
    let right = right - frame.slot.padding_right;
    let rail = Rail { left, right, alignment: &frame.slot.alignment };
    let width = (right - left).max(0.0);
    let mut lines = vec![runs];
    let mut wrap = frame.paragraph;
    if !wrap && !rail.fits(&lines[0], 1.0, 1.0) {
        if rail.fits(&lines[0], 0.85, 1.0) {
            let scale = largest_fit(0.85, |scale| rail.fits(&lines[0], scale, 1.0));
            for run in &mut lines[0] {
                run.style.horizontal *= scale;
            }
            flow.flags.push(K::HorizontalCompression);
        } else if rail.fits(&lines[0], 0.85, 0.80) {
            let scale = largest_fit(0.80, |scale| rail.fits(&lines[0], 0.85, scale));
            for run in &mut lines[0] {
                run.style.horizontal *= 0.85;
                run.style.size *= scale;
            }
            flow.flags.extend([K::HorizontalCompression, K::FontSizeReduction]);
        } else if frame.can_wrap {
            wrap = true;
        }
    }
    if wrap {
        let paragraph = Paragraph::new(lines.remove(0));
        lines = paragraph.wrap(fonts, width, encoded_spaces);
        if !frame.paragraph && lines.len() > 1 {
            flow.flags.push(K::WrappedToFit);
        }
    }

    let last = lines.len().saturating_sub(1);
    let mut overflow = false;
    for (index, mut runs) in lines.into_iter().enumerate() {
        let baseline = frame.first_baseline - index as f32 * frame.pitch;
        if runs.is_empty() {
            continue;
        }
        let justify = matches!(rail.alignment, Alignment::Justified) && index < last;
        let natural = advance(&runs, 1.0, 1.0);
        let spaces = if justify {
            runs.iter().flat_map(|run| run.font.glyphs.iter().filter(|g| run.text[g.byte_start..].starts_with(' '))).count()
        } else {
            0
        };
        let stretch = if spaces > 0 { (width - natural).max(0.0) / spaces as f32 } else { 0.0 };
        let mut pen = rail.start(&runs, 1.0, 1.0);
        overflow |= pen < left - 0.01 || pen + natural > right + 0.01;
        let descent = runs.iter().map(|run| run.style.size * run.style.matrix[3] * frame.descent)
            .fold(0.0, f32::max);
        overflow |= baseline - descent < frame.bottom - 0.01;
        for mut run in runs.drain(..) {
            let style = &mut run.style;
            let positions = run.font.glyphs.iter().map(|g| {
                let x = pen + style.distance(g.offset[0] * style.size);
                let y = style.baseline_shift + g.offset[1] * style.size * style.matrix[3];
                pen += glyph_advance(style, g, 1.0, 1.0);
                if run.text[g.byte_start..].starts_with(' ') {
                    pen += stretch;
                }
                (x, y)
            }).collect();
            if run.font.glyphs.iter().any(|g| g.len == 1 && g.code == 32) {
                // PDF Tw applies to a single-byte 0x20. Other stretchable
                // spaces are represented by the emitter's TJ displacement.
                style.word_spacing += stretch / style.distance(1.0);
            }
            flow.runs.push(PaintRun { run, positions, baseline });
        }
        flow.lines += 1;
    }
    if overflow {
        flow.flags.push(K::FakeOverflow);
        flow.clip = Some([frame.slot.container[0], frame.slot.container[1], top, frame.bottom]);
    }
    flow
}

fn largest_fit(floor: f32, fits: impl Fn(f32) -> bool) -> f32 {
    let (mut lo, mut hi) = (floor, 1.0);
    for _ in 0..16 {
        let scale = (lo + hi) / 2.0;
        if fits(scale) {
            lo = scale;
        } else {
            hi = scale;
        }
    }
    lo
}

fn glyph_advance(style: &Style, g: &super::EncodedGlyph, horizontal: f32, size: f32) -> f32 {
    let word_spacing = if g.end_space { style.word_spacing } else { 0.0 };
    style.distance(g.advance * style.size * size + style.spacing + word_spacing) * horizontal
}

fn advance(runs: &[Run], horizontal: f32, size: f32) -> f32 {
    runs.iter().flat_map(|run| run.font.glyphs.iter().map(|g| {
        glyph_advance(&run.style, g, horizontal, size)
    })).sum()
}

struct Rail<'a> {
    left: f32,
    right: f32,
    alignment: &'a Alignment,
}

impl Rail<'_> {
    fn fits(&self, runs: &[Run], horizontal: f32, size: f32) -> bool {
        let start = self.start(runs, horizontal, size);
        start >= self.left - 0.001 && start + advance(runs, horizontal, size) <= self.right + 0.001
    }

    fn start(&self, runs: &[Run], horizontal: f32, size: f32) -> f32 {
        let width = || advance(runs, horizontal, size);
        match self.alignment {
            Alignment::Center => (self.left + self.right - width()) / 2.0,
            Alignment::End => self.right - width(),
            Alignment::Decimal { pivot } => {
                let mut pen = 0.0;
                let mut decimal = None;
                for run in runs {
                    for g in &run.font.glyphs {
                        if run.text[g.byte_start..].starts_with('.') {
                            decimal = Some(pen);
                        }
                        pen += glyph_advance(&run.style, g, horizontal, size);
                    }
                }
                pivot - decimal.unwrap_or(pen)
            }
            Alignment::SplitAnchorAccounting { right_pivot, .. } => right_pivot - width(),
            _ => self.left,
        }
    }
}

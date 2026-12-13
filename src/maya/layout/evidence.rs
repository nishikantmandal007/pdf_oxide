//! Fit models using only complete public units.

use super::{line_entry, line_start, occupied, Alignment, Bounds, LayoutStyle, Line, Region, RegionMap, Unit, EPS};
use crate::maya::trace::{PageTrace, TraceValue};
use std::collections::{BTreeMap, BTreeSet};

const TOLERANCE: f32 = 0.35;

fn quantize(value: f32) -> f32 {
    (value * 4.0).round() / 4.0
}

fn bin(value: f32) -> i64 {
    (value * 4.0).round() as i64
}

fn median(mut values: Vec<f32>) -> Option<f32> {
    values.sort_by(f32::total_cmp);
    values.get(values.len() / 2).copied()
}

#[derive(Clone, Copy)]
pub(super) struct Sample<'a> {
    pub line: &'a Line,
    bounds: Bounds,
    offset: usize,
    left: f32,
    right: f32,
}

impl Sample<'_> {
    pub fn span(&self) -> [f32; 2] {
        [self.left, self.right]
    }

    pub fn is_continuation(&self) -> bool {
        self.offset > 0
    }

    pub fn comparable_height(&self, bounds: Bounds) -> bool {
        let a = self.bounds.height();
        let b = bounds.height();
        (a - b).abs() <= a.min(b) * 0.25
    }

    pub fn left_inset(&self) -> f32 {
        self.left - self.bounds.l
    }
}

pub(super) struct Rail {
    pub bounds: Bounds,
    alignment: Alignment,
}

pub(super) fn rails<'a>(page: Bounds, lines: impl Iterator<Item = &'a Line>) -> Vec<Rail> {
    let mut anchors = BTreeMap::<(u8, i64), Vec<&Line>>::new();
    for line in lines {
        for (model, anchor) in [
            (0, line.left), (1, line.right), (2, (line.left + line.right) / 2.0),
        ] {
            // Overlapping buckets retain samples on either side of a bin boundary.
            let key = bin(anchor);
            for key in key - 1..=key + 1 {
                anchors.entry((model, key)).or_default().push(line);
            }
        }
    }
    let mut result: Vec<Rail> = Vec::new();
    let mut candidates: Vec<_> = anchors.into_iter().collect();
    candidates.sort_by_key(|(k, lines)| (std::cmp::Reverse(lines.len()), *k));
    for ((model, _), lines) in candidates {
        if lines.len() < 3 {
            break;
        }
        let widths: BTreeSet<_> = lines.iter().map(|line| bin(line.right - line.left) / 4).collect();
        let rows: BTreeSet<_> = lines.iter().map(|line| bin(line.y)).collect();
        if widths.len() < 3 || rows.len() < 3 || lines.len() != rows.len() {
            continue;
        }
        let l = lines.iter().map(|line| line.left).fold(f32::INFINITY, f32::min);
        let r = lines.iter().map(|line| line.right).fold(f32::NEG_INFINITY, f32::max);
        let Some(t) = rows.last().map(|k| *k as f32 / 4.0) else { continue };
        let Some(b) = rows.first().map(|k| *k as f32 / 4.0) else { continue };
        let pitches = rows.iter().zip(rows.iter().skip(1)).map(|(a, b)| (b - a) as f32 / 4.0);
        let Some(pitch) = median(pitches.collect()) else { continue };
        if pitch > 48.0 || t - b > pitch * rows.len() as f32 * 2.0 {
            continue;
        }
        let bounds = Bounds {
            l: quantize(l), r: quantize(r), t: (t + pitch).min(page.t), b: (b - pitch).max(page.b),
        };
        if result.iter().any(|rail| rail.bounds.intersection(bounds).is_some_and(|overlap| {
            overlap.width() >= rail.bounds.width().min(bounds.width()) * 0.6
                && overlap.height() >= rail.bounds.height().min(bounds.height()) * 0.5
        })) {
            continue;
        }
        let alignment = match model {
            0 => Alignment::Start,
            1 => Alignment::End,
            _ => Alignment::Center,
        };
        result.push(Rail { bounds, alignment });
    }

    // The rail itself is the anchor. For the unanchored edge, use the
    // neighboring public column boundary when available.
    let original: Vec<_> = result.iter().map(|rail| rail.bounds).collect();
    for (i, rail) in result.iter_mut().enumerate() {
        let bounds = original[i];
        let neighbors = original.iter().filter(|b| bounds.b < b.t && b.b < bounds.t);
        match rail.alignment {
            Alignment::Start => {
                rail.bounds.r = neighbors.filter(|b| b.l > bounds.r + 1.0)
                    .map(|b| b.l - 2.0).fold(page.r, f32::min).max(bounds.r);
            }
            Alignment::End => {
                rail.bounds.l = neighbors.filter(|b| b.r < bounds.l - 1.0)
                    .map(|b| b.r + 2.0).fold(page.l, f32::max).min(bounds.l);
            }
            _ => {}
        }
    }
    result
}

impl Rail {
    pub fn start_edge(&self) -> Option<f32> {
        (self.alignment == Alignment::Start).then_some(self.bounds.l)
    }
}

pub(super) fn rail_for(rails: &[Rail], line: &Line) -> Option<usize> {
    rails.iter().enumerate().filter_map(|(i, rail)| {
        let b = rail.bounds;
        if line.y > b.t || line.y < b.b {
            return None;
        }
        let distance = match rail.alignment {
            Alignment::Start => (line.left - b.l).abs(),
            Alignment::End => (line.right - b.r).abs(),
            _ => ((line.left + line.right) - (b.l + b.r)).abs() / 2.0,
        };
        (distance <= 2.0).then_some((i, distance))
    }).min_by(|a, b| a.1.total_cmp(&b.1)).map(|(i, _)| i)
}

pub(super) struct AlignmentFit<'a> {
    pub alignment: Alignment,
    pub models: Vec<Alignment>,
    pub evidence: Vec<Sample<'a>>,
    pub padding: [f32; 2],
    pub inconsistent: bool,
    pub tagged: bool,
    pub local: bool,
}

pub(super) struct Evidence<'a> {
    map: &'a RegionMap<'a>,
    rails: &'a [Rail],
    regions: BTreeMap<Region, Vec<Sample<'a>>>,
    prefixes: BTreeMap<Region, Vec<(f32, f32)>>,
    entries: BTreeMap<usize, Vec<f32>>,
    table: Vec<usize>,
    table_pads: BTreeMap<usize, [f32; 2]>,
}

impl<'a> Evidence<'a> {
    pub fn new(
        map: &'a RegionMap<'a>, units: &'a [Unit], rails: &'a [Rail], hits: &[bool], anchored: &[bool],
    ) -> Self {
        let mut regions = BTreeMap::<Region, Vec<Sample>>::new();
        let mut prefixes = BTreeMap::<Region, Vec<(f32, f32)>>::new();
        let mut entries = BTreeMap::<usize, Vec<f32>>::new();
        for unit in units.iter().filter(|unit| unit.affected()) {
            let unit_hit = unit.lines.iter().flat_map(|line| &line.glyphs).copied().filter(|&i| hits[i]).min();
            let Some(line) = unit.lines.iter().find(|line| !line.shadowed && occupied(map.trace, line, hits)) else { continue };
            if let Region::Cell(index) = unit.region {
                if let Some(x) = line_entry(map, line, hits) {
                    entries.entry(index).or_default().push(x - map.cells[index].interior.l);
                }
            }
            if let Some(x) = (line.affected || !line.tainted).then(|| line_start(map, line, unit_hit, hits, anchored)).flatten() {
                prefixes.entry(unit.region).or_default().push((line.y, x));
            }
        }
        // Lines shown completely before a unit's first affected glyph are
        // public evidence even inside an affected unit: nothing about them
        // follows an affected advance.
        for unit in units {
            let first_hit = unit.lines.iter().flat_map(|line| &line.glyphs).copied().filter(|&i| hits[i]).min();
            let bounds = match unit.region {
                Region::Cell(i) => map.cells[i].interior,
                Region::Field(i) => map.fields[i],
                Region::Clip(i) => map.clips[i].unwrap_or(map.page),
                Region::Rail(i) => rails[i].bounds,
                Region::Column(i) => map.columns[i].1,
                Region::Page | Region::Side(_) => map.page,
            };
            let lines = unit.lines.iter().filter(|line| !line.shadowed && occupied(map.trace, line, hits));
            for (offset, line) in lines.enumerate() {
                if line.tainted || line.affected
                    || first_hit.is_some_and(|hit| line.glyphs.iter().any(|&i| i > hit))
                {
                    continue;
                }
                let mut left = f32::INFINITY;
                let mut right = f32::NEG_INFINITY;
                for &index in &line.glyphs {
                    let g = &map.trace.glyphs[index].glyph;
                    if !g.unicode.trim().is_empty() {
                        let x = map.x(index);
                        let last_spacing = map.scale(index) * g.character_spacing
                            / g.font_size.abs().max(f32::EPSILON);
                        let end = x + map.advance(index) - last_spacing;
                        left = left.min(x.min(end));
                        right = right.max(x.max(end));
                    }
                }
                if right > left {
                    regions.entry(unit.region).or_default().push(Sample { line, bounds, offset, left, right });
                }
            }
        }

        let table = table_components(map);
        let mut result = Self { map, regions, prefixes, rails, entries, table, table_pads: BTreeMap::new() };
        result.table_pads = result.table_padding();
        result
    }

    pub fn nearby_start(&self, region: Region, bounds: Bounds, baseline: f32) -> Option<f32> {
        let mut anchors = self.pooled_prefixes(region, bounds, baseline, true);
        anchors.sort_by(|a, b| (a.0 - baseline).abs().total_cmp(&(b.0 - baseline).abs()));
        anchors.truncate(6);
        anchors.iter().map(|&(_, x)| x).find(|&x| {
            anchors.iter().filter(|&&(_, anchor)| (anchor - x).abs() <= TOLERANCE).count() >= 2
        })
    }

    // Leading prefixes of other lines in the same column, each shown before
    // its own secret.
    pub fn pooled_prefixes(
        &self, region: Region, bounds: Bounds, baseline: f32, include_same_cell: bool,
    ) -> Vec<(f32, f32)> {
        let mut anchors = Vec::new();
        for (&other, prefixes) in &self.prefixes {
            let same_column = match (region, other) {
                (Region::Cell(a), Region::Cell(b)) => {
                    let (a_bounds, b_bounds) = (self.map.cells[a].bounds, self.map.cells[b].bounds);
                    // Starts inside one cell can be part of the same block.
                    (include_same_cell || a != b)
                        && self.table[a] == self.table[b] && (a_bounds.l - b_bounds.l).abs() <= 0.5
                        && (a_bounds.r - b_bounds.r).abs() <= 0.5
                }
                (Region::Clip(a), Region::Clip(b)) => match (self.map.clips[a], self.map.clips[b]) {
                    (Some(x), Some(y)) => (x.l - y.l).abs() <= 0.5 && (x.r - y.r).abs() <= 0.5
                        && self.map.trace.clips[a].implicit_bbox == self.map.trace.clips[b].implicit_bbox,
                    _ => a == b,
                },
                (Region::Column(a), Region::Column(b)) => {
                    let ((a_parent, a), (b_parent, b)) = (self.map.columns[a], self.map.columns[b]);
                    a_parent == b_parent && (a.l - b.l).abs() <= 0.5 && (a.r - b.r).abs() <= 0.5
                }
                _ => region == other,
            };
            if same_column {
                anchors.extend(prefixes.iter().copied().filter(|&(y, x)| {
                    y != baseline && x >= bounds.l - EPS && x <= bounds.r
                }));
            }
        }
        anchors
    }

    // Starts that at least two other rows of the same table column pin with
    // their own leading prefixes, agreeing within 0.7 pt.
    pub fn peer_start(&self, region: Region, bounds: Bounds, baseline: f32) -> Option<f32> {
        let Region::Cell(index) = region else { return None };
        let cell = self.map.cells[index].bounds;
        let insets: Vec<f32> = self.prefixes.iter().filter_map(|(other, rows)| {
            let Region::Cell(other) = *other else { return None };
            let peer = self.map.cells[other].bounds;
            (other != index && (peer.l - cell.l).abs() <= 0.5 && (peer.r - cell.r).abs() <= 0.5).then_some(rows)
        }).flatten().filter(|&&(y, x)| (y - baseline).abs() > 0.8 && x >= bounds.l - EPS && x <= bounds.r)
            .map(|&(_, x)| x - bounds.l).collect();
        let low = insets.iter().copied().fold(f32::INFINITY, f32::min);
        let high = insets.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        (insets.len() >= 2 && high - low <= 0.7).then(|| median(insets).map(|v| quantize(v.max(0.0)))).flatten()
    }

    pub fn samples(&self, region: Region) -> Vec<Sample<'a>> {
        let same_column = |a: Bounds, b: Bounds| (a.l - b.l).abs() <= 0.5 && (a.r - b.r).abs() <= 0.5;
        let mut result: Vec<_> = match region {
            Region::Cell(index) => self.regions.iter().filter_map(|(key, rows)| {
                let Region::Cell(other) = *key else { return None };
                let (a, b) = (self.map.cells[index].bounds, self.map.cells[other].bounds);
                let gap = (a.b - b.t).max(b.b - a.t);
                let neighboring = (0.0..=2.0).contains(&gap)
                    && (a.height() - b.height()).abs() <= a.height().min(b.height()) * 0.25;
                (same_column(a, b) && (self.table[index] == self.table[other] || neighboring))
                    .then_some(rows.as_slice())
            }).flatten().copied().collect(),
            // Widget defaults take priority. Public siblings can supply style
            // and vertical metrics when their field kind matches.
            Region::Field(index) => self.regions.iter().filter_map(|(other, rows)| {
                let Region::Field(other) = *other else { return None };
                let (a, b) = (&self.map.trace.containers[index], &self.map.trace.containers[other]);
                (a.kind == b.kind && a.field_flags == b.field_flags).then_some(rows.as_slice())
            }).flatten().copied().collect(),
            // Row-clipped tables clip every row separately; rows sharing the
            // clip's left and right edges form one column.
            Region::Clip(index) => self.regions.iter().filter_map(|(other, rows)| {
                let Region::Clip(other) = *other else { return None };
                let (Some(a), Some(b)) = (self.map.clips[index], self.map.clips[other]) else {
                    return (self.map.clips[index] == self.map.clips[other]).then_some(rows.as_slice());
                };
                (same_column(a, b)
                    && self.map.trace.clips[index].implicit_bbox == self.map.trace.clips[other].implicit_bbox)
                    .then_some(rows.as_slice())
            }).flatten().copied().collect(),
            Region::Side(_) => Vec::new(),
            _ => self.regions.get(&region).cloned().unwrap_or_default(),
        };
        result.sort_by(|a, b| b.line.y.total_cmp(&a.line.y).then(a.left.total_cmp(&b.left)));
        result
    }

    pub fn possible_autofit(&self, bounds: Bounds, padding: [f32; 2], samples: &[Sample<'a>]) -> bool {
        let available = bounds.width() - padding[0] - padding[1];
        if samples.iter().any(|s| s.right - s.left >= available - 1.0) {
            return true;
        }

        let mut first = None;
        for &index in samples.iter().flat_map(|s| &s.line.glyphs) {
            let glyph = &self.map.trace.glyphs[index].glyph;
            if glyph.unicode.trim().is_empty() {
                continue;
            }
            let size = glyph.rendering_matrix.c.hypot(glyph.rendering_matrix.d) / self.map.frame.scale;
            let scaling = glyph.horizontal_scaling;
            let (initial_size, initial_scaling) = *first.get_or_insert((size, scaling));
            if (size - initial_size).abs() > EPS || scaling != initial_scaling {
                return true;
            }
        }
        false
    }

    pub fn has_right_neighbor(
        &self, bounds: Bounds, baselines: &[f32], padding_left: f32, samples: &[Sample<'a>],
    ) -> bool {
        // Project the public rows' rightmost extent into the selected container.
        let public_right = samples.iter().map(|s| bounds.l + s.right - s.bounds.l)
            .fold(bounds.l + padding_left, f32::max);
        baselines.iter().any(|&y| {
            self.regions.values().flatten().any(|s| {
                (s.line.y - y).abs() <= 0.8 && s.left > public_right + EPS
                    && s.left < bounds.r - EPS
                    && !self.has_edge_between(y, public_right, s.left)
            })
        })
    }

    fn has_edge_between(&self, y: f32, left: f32, right: f32) -> bool {
        self.map.cells.iter().map(|cell| cell.bounds)
            .chain(self.map.fields.iter().copied())
            .chain(self.map.clips.iter().flatten().copied())
            .chain(self.rails.iter().map(|rail| rail.bounds))
            .any(|b| y >= b.b - EPS && y <= b.t + EPS
                && [b.l, b.r].into_iter().any(|x| x > left + EPS && x <= right + EPS))
    }

    fn table_samples(&self, table: usize) -> impl Iterator<Item = Sample<'a>> + '_ {
        self.regions.iter().filter_map(move |(region, rows)| {
            let Region::Cell(index) = *region else { return None };
            (self.table[index] == table).then_some(rows)
        }).flatten().copied()
    }

    fn table_padding(&self) -> BTreeMap<usize, [f32; 2]> {
        let mut columns = BTreeMap::<(usize, i64, i64), Vec<Sample>>::new();
        for (region, rows) in &self.regions {
            if let Region::Cell(index) = *region {
                let cell = self.map.cells[index];
                columns.entry((self.table[index], bin(cell.bounds.l), bin(cell.bounds.r)))
                    .or_default().extend(rows.iter().copied().filter(|s| s.offset == 0));
            }
        }

        let mut votes = BTreeMap::<usize, [BTreeMap<i64, usize>; 2]>::new();
        for ((table, _, _), rows) in columns {
            if rows.len() < 2 || !width_diverse(&rows) {
                continue;
            }
            let candidates = [
                common(rows.iter().map(|s| s.left - s.bounds.l)),
                common(rows.iter().map(|s| s.bounds.r - s.right)),
            ];
            for (i, value) in candidates.into_iter().enumerate() {
                if let Some(value) = value.filter(|v| *v >= -EPS) {
                    *votes.entry(table).or_default()[i].entry(bin(value.max(0.0))).or_default() += 1;
                }
            }
        }

        votes.into_iter().map(|(id, sides)| {
            let [left, right] = sides.map(|hist| hist.into_iter()
                .max_by_key(|(value, count)| (*count, -*value))
                .map(|(value, _)| value as f32 / 4.0));
            (id, [left.or(right).unwrap_or(0.0), right.or(left).unwrap_or(0.0)])
        }).collect()
    }

    // A table whose public columns all start at one padding, with at least
    // two width-diverse columns agreeing and none fitting only End or Center.
    pub fn start_table_padding(&self, region: Region) -> Option<f32> {
        let Region::Cell(index) = region else { return None };
        let table = self.table[index];
        let mut columns = BTreeMap::<(i64, i64), Vec<Sample>>::new();
        for (region, rows) in &self.regions {
            if let Region::Cell(i) = *region {
                if self.table[i] == table {
                    let cell = self.map.cells[i].bounds;
                    columns.entry((bin(cell.l), bin(cell.r))).or_default()
                        .extend(rows.iter().copied().filter(|s| s.offset == 0));
                }
            }
        }
        let mut starts = Vec::new();
        for rows in columns.values().filter(|rows| rows.len() >= 2 && width_diverse(rows)) {
            match common(rows.iter().map(|s| s.left - s.bounds.l)) {
                Some(left) => starts.push(left),
                None => return None,
            }
        }
        let first = *starts.first()?;
        (starts.len() >= 2 && starts.iter().all(|left| (left - first).abs() <= 2.0 * TOLERANCE))
            .then_some(quantize(first.max(0.0)))
    }

    fn peer_cells(&self, index: usize) -> impl Iterator<Item = usize> + '_ {
        let cell = self.map.cells[index].bounds;
        self.map.cells.iter().enumerate().filter_map(move |(other, peer)| {
            (other != index && self.table[other] == self.table[index]
                && (peer.bounds.l - cell.l).abs() <= 0.5 && (peer.bounds.r - cell.r).abs() <= 0.5)
                .then_some(other)
        })
    }

    pub fn column_starts_at(&self, region: Region, padding: f32, entry: Option<f32>) -> bool {
        let Region::Cell(index) = region else { return false };
        let agrees = |left: f32| (left - padding).abs() <= TOLERANCE;
        // An entry-only column can confirm the table's public padding when
        // this row and two peers expose their first pens at that inset.
        let entry_agrees = entry.is_some_and(agrees);
        self.peer_cells(index).filter(|&other| {
            self.regions.get(&Region::Cell(other)).is_some_and(|rows| {
                rows.iter().any(|s| s.offset == 0 && agrees(s.left_inset()))
            }) || (entry_agrees && self.entries.get(&other).is_some_and(|entries| {
                entries.iter().copied().any(agrees)
            }))
        }).take(2).count() == 2
    }

    pub fn style(&self, region: Region, samples: &[Sample<'a>]) -> Option<LayoutStyle> {
        self.modal_style(samples.iter().copied()).or_else(|| {
            let table = match region {
                Region::Cell(i) => Some(self.table[i]),
                _ => None,
            };
            table.and_then(|id| self.modal_style(self.table_samples(id)))
        }).or_else(|| {
            self.modal_style(self.regions.iter().filter(|(k, _)| !matches!(k, Region::Side(_) | Region::Field(_)))
                .flat_map(|(_, samples)| samples.iter().copied()))
        })
    }

    fn modal_style(&self, samples: impl Iterator<Item = Sample<'a>>) -> Option<LayoutStyle> {
        let mut votes = BTreeMap::new();
        let mut unexpanded = BTreeMap::new();
        for s in samples {
            let mut seen = BTreeSet::new();
            for &i in &s.line.glyphs {
                let g = &self.map.trace.glyphs[i].glyph;
                if g.unicode.trim().is_empty() {
                    continue;
                }
                let name = g.base_font.as_ref();
                let family = name.split_once('+').filter(|(prefix, _)| {
                    prefix.len() == 6 && prefix.bytes().all(|ch| ch.is_ascii_uppercase())
                }).map_or(name, |(_, base)| base);
                let expanded = family.rfind(['+', '-']).filter(|&at| {
                    family[..at].ends_with(|c: char| c.is_ascii_digit())
                        && !family[at + 1..].is_empty()
                        && family[at + 1..].bytes().all(|ch| ch.is_ascii_digit())
                });
                let base = expanded.map_or(family, |i| &family[..i]);
                let key = (
                    base, bin(g.rendering_matrix.c.hypot(g.rendering_matrix.d) / self.map.frame.scale), g.render_mode,
                    g.fill.space.as_str(), g.fill.components.iter().map(|x| x.to_bits()).collect::<Vec<_>>(),
                );
                if expanded.is_none() {
                    unexpanded.entry(base).or_insert(g);
                }
                if seen.insert(key.clone()) {
                    let entry = votes.entry(key).or_insert((0, g, base));
                    entry.0 += 1;
                }
            }
        }
        let ((_, size, mode, _, _), (_, glyph, base)) = votes.into_iter().max_by_key(|(_, (n, _, _))| *n)?;
        let resource = unexpanded.get(base).copied().unwrap_or(glyph);
        Some(LayoutStyle {
            font_resource: resource.font_resource.as_deref().map(str::to_owned),
            font_object: resource.font_object,
            size: size as f32 / 4.0,
            fill: glyph.fill.as_ref().clone(),
            render_mode: mode,
        })
    }

    pub fn vertical(
        &self, region: Region, bounds: Bounds, samples: &[Sample<'a>], style: Option<&LayoutStyle>,
    ) -> (Vec<f32>, Option<f32>) {
        let table = match region {
            Region::Cell(i) => Some(self.table[i]),
            _ => None,
        };
        let relatives: Vec<_> = if let Some(table) = table {
            self.table_samples(table).collect()
        } else {
            samples.to_vec()
        };
        let is_local_box = matches!(region, Region::Cell(_) | Region::Field(_) | Region::Clip(_));
        let inset = |rows: &[Sample<'_>], offset| median(rows.iter()
            .filter(|s| s.offset == offset && (offset == 0 || (s.bounds.height() - bounds.height()).abs() <= 0.75))
            .map(|s| s.bounds.t - s.line.y).filter(|y| *y >= 0.0 && *y < bounds.height())
            .collect());
        let size = style.map(|s| s.size).filter(|size| *size > 0.0);
        let mut baselines = Vec::new();
        if is_local_box {
            if let Some(first) = inset(samples, 0).or_else(|| inset(&relatives, 0))
                .or_else(|| size.map(|size| size.min(bounds.height() / 2.0)))
            {
                baselines.push(quantize(bounds.t - first));
            }
            let offsets = samples.iter().map(|s| s.offset).max().unwrap_or(0);
            for offset in 1..=offsets {
                let Some(next) = inset(samples, offset).map(|v| quantize(bounds.t - v)) else { break };
                if !baselines.last().is_some_and(|last| *last > next) {
                    break;
                }
                baselines.push(next);
            }
        }
        let pitches = baselines.windows(2).map(|pair| pair[0] - pair[1]).collect();
        let observed = median(pitches).or_else(|| median(samples.windows(2).filter_map(|pair| {
            let delta = pair[0].line.y - pair[1].line.y;
            (pair[0].bounds == pair[1].bounds && pair[1].offset == pair[0].offset + 1
                && delta > 0.8).then_some(delta)
        }).collect()));
        let pitch = observed.or_else(|| size.map(|s| s * 1.2)).map(quantize);
        (baselines, pitch)
    }

    pub fn fit(&self, region: Region, bounds: Bounds, baseline: f32, samples: &[Sample<'a>]) -> AlignmentFit<'a> {
        let first: Vec<_> = samples.iter().copied().filter(|s| s.offset == 0).collect();
        let fit_samples = if matches!(region, Region::Page | Region::Side(_)) {
            first.iter().copied().map(|s| Sample { bounds, ..s }).collect()
        } else {
            first
        };
        let table_padding = if let Region::Cell(i) = region {
            self.table_pads.get(&self.table[i]).copied()
        } else { None };
        let left_inset = |s: &Sample<'_>| s.left - s.bounds.l;
        let right_inset = |s: &Sample<'_>| s.bounds.r - s.right;
        let [left, right] = [
            common(fit_samples.iter().map(left_inset)),
            common(fit_samples.iter().map(right_inset)),
        ];
        let mut models = models(self.map, bounds, &fit_samples, left, right);
        if let Some([padding_left, padding_right]) = table_padding {
            let agrees = |value: Option<f32>, pad: f32| value.is_some_and(|v| (v - pad).abs() <= 0.75);
            let consistent: Vec<_> = models.iter().filter(|model| match **model {
                Alignment::Start => agrees(left, padding_left),
                Alignment::End => agrees(right, padding_right),
                _ => true,
            }).cloned().collect();
            if !consistent.is_empty() {
                models = consistent;
            }
        }
        let tagged = explicit_tag(self.map.trace, &fit_samples);
        let consistent_tag = tagged.and_then(|tag| models.iter().find(|model| **model == tag)).cloned();
        let rail = match region {
            Region::Rail(i) => Some(self.rails[i].alignment.clone()),
            _ => None,
        };
        let tagged = consistent_tag.is_some();
        let mut alignment = consistent_tag
            .or_else(|| rail.clone())
            .or_else(|| models.first().cloned())
            .unwrap_or(Alignment::Start);
        // Equal-width cell rows fit Start, End and Center alike; when every
        // public row sits centred in its own cell, Center is the reading.
        if !tagged && matches!(region, Region::Cell(_))
            && [Alignment::Start, Alignment::End, Alignment::Center].iter().all(|m| models.contains(m))
            && fit_samples.iter().all(|s| ((s.left + s.right) - (s.bounds.l + s.bounds.r)).abs() / 2.0 <= 0.7)
        {
            alignment = Alignment::Center;
        }
        if let Some(rail) = rail {
            if !models.contains(&rail) {
                models.insert(0, rail);
            }
        }
        let inset = |value: Option<f32>| value.map_or(0.0, |v| quantize(v.max(0.0)));
        let mut padding = match alignment {
            Alignment::Center => {
                let offset = center(&fit_samples).unwrap_or_default() * 2.0;
                [inset(Some(offset)), inset(Some(-offset))]
            }
            _ if fit_samples.len() == 1 => {
                let [default_left, default_right] = table_padding.unwrap_or_default();
                [left.map_or(default_left, |v| inset(Some(v))), default_right]
            }
            _ => {
                let [default_left, default_right] = table_padding.unwrap_or_default();
                [left.map_or(default_left, |v| inset(Some(v))),
                 right.map_or(default_right, |v| inset(Some(v)))]
            }
        };
        let inconsistent = models.is_empty();
        let mut local = false;
        if inconsistent {
            // A mixed block can contain an independently repeated local edge.
            // Keep the mixed fit auditable even when the local edge is useful.
            let mut nearest = fit_samples.clone();
            nearest.sort_by(|a, b| (a.line.y - baseline).abs().total_cmp(&(b.line.y - baseline).abs()));
            nearest.truncate(9);
            let center_inset = |s: &Sample<'_>| (s.left + s.right - s.bounds.l - s.bounds.r) / 2.0;
            let mut best = None;
            for (kind, anchor) in [
                (Alignment::Start, left_inset as fn(&Sample<'_>) -> f32),
                (Alignment::End, right_inset),
                (Alignment::Center, center_inset),
            ] {
                for sample in &nearest {
                    let value = anchor(sample);
                    let mut agreeing = nearest.iter().filter(|s| (anchor(s) - value).abs() <= 2.0 * TOLERANCE);
                    let Some(first) = agreeing.next() else { continue };
                    let distance = (first.line.y - baseline).abs();
                    let count = 1 + agreeing.count();
                    if count >= 2 && best.as_ref().is_none_or(|(n, d, _, _)| count > *n || (count == *n && distance < *d)) {
                        best = Some((count, distance, kind.clone(), value));
                    }
                }
            }
            if let Some((_, _, kind, value)) = best {
                local = true;
                alignment = kind;
                padding = match alignment {
                    Alignment::End => [0.0, inset(Some(value))],
                    Alignment::Center => [inset(Some(2.0 * value)), inset(Some(-2.0 * value))],
                    _ => [inset(Some(value)), 0.0],
                };
            }
        }
        AlignmentFit { alignment, models, evidence: fit_samples, padding, inconsistent, tagged, local }
    }
}

// Connected components of adjacent rectangular cells. Only edges sharing an
// overlapping interval join two cells; corner contact alone is insufficient.
fn table_components(map: &RegionMap<'_>) -> Vec<usize> {
    let mut parent: Vec<_> = (0..map.cells.len()).collect();
    let mut edges = BTreeMap::<(u8, i64), Vec<(usize, bool, f32, f32)>>::new();
    for (i, cell) in map.cells.iter().enumerate() {
        let b = cell.bounds;
        for (axis, coordinate, side, a, b) in [
            (0, b.l, false, b.b, b.t), (0, b.r, true, b.b, b.t),
            (1, b.b, false, b.l, b.r), (1, b.t, true, b.l, b.r),
        ] {
            edges.entry((axis, bin(coordinate))).or_default().push((i, side, a, b));
        }
    }
    fn root(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    for group in edges.values_mut() {
        group.sort_by(|a, b| a.2.total_cmp(&b.2));
        for (index, &(i, side, start, end)) in group.iter().enumerate() {
            for &(j, other, a, b) in &group[index + 1..] {
                if a >= end - EPS {
                    break;
                }
                if other != side && b > start + EPS {
                    let (i, j) = (root(&mut parent, i), root(&mut parent, j));
                    parent[i.max(j)] = i.min(j);
                }
            }
        }
    }
    // Producers that draw each cell as its own rectangle leave a hairline
    // gap between neighbours. Cells overlapping along one axis by at least
    // half their extent, with a gap under a quarter of the row height, still
    // belong to one table.
    let cells: Vec<Bounds> = map.cells.iter().map(|cell| cell.bounds).collect();
    for i in 0..cells.len() {
        for j in i + 1..cells.len() {
            let (a, b) = (cells[i], cells[j]);
            let height = a.height().min(b.height());
            let width = a.width().min(b.width());
            let vertical = a.t.min(b.t) - a.b.max(b.b);
            let horizontal = a.r.min(b.r) - a.l.max(b.l);
            let side_gap = (b.l - a.r).max(a.l - b.r);
            let stack_gap = (b.b - a.t).max(a.b - b.t);
            if (vertical >= height * 0.5 && (-EPS..=height * 0.25).contains(&side_gap))
                || (horizontal >= width * 0.5 && (-EPS..=height * 0.25).contains(&stack_gap))
            {
                let (i, j) = (root(&mut parent, i), root(&mut parent, j));
                parent[i.max(j)] = i.min(j);
            }
        }
    }
    (0..parent.len()).map(|i| root(&mut parent, i)).collect()
}

fn width_diverse(rows: &[Sample<'_>]) -> bool {
    let Some(first) = rows.first() else { return false };
    let width = first.right - first.left;
    rows.iter().any(|s| (s.right - s.left - width).abs() >= 2.0 * TOLERANCE)
}

// Intersection of the feasible measurement intervals for one parameter.
fn common(values: impl Iterator<Item = f32>) -> Option<f32> {
    let mut min = f32::INFINITY;
    let mut max = f32::NEG_INFINITY;
    for value in values {
        min = min.min(value);
        max = max.max(value);
    }
    (min.is_finite() && max - min <= 2.0 * TOLERANCE).then_some((min + max) / 2.0)
}

fn center(rows: &[Sample<'_>]) -> Option<f32> {
    common(rows.iter().map(|s| (s.left + s.right - s.bounds.l - s.bounds.r) / 2.0))
}

fn models(
    map: &RegionMap<'_>, bounds: Bounds, rows: &[Sample<'_>], left: Option<f32>, right: Option<f32>,
) -> Vec<Alignment> {
    let trace = map.trace;
    if rows.len() < 2 {
        return Vec::new();
    }
    let mut result = Vec::new();
    let glyph = |i: usize| &trace.glyphs[i].glyph;
    let segments: Vec<_> = rows.iter().map(|s| {
        let mut previous_end = None;
        let mut gap = None;
        let mut pivot = None;
        let mut accounting = false;
        let mut spaces = 0;
        let mut adjusted = 0;
        for (order, &i) in s.line.glyphs.iter().enumerate() {
            let g = glyph(i);
            let x = map.x(i);
            if order == 0 {
                accounting = matches!(g.unicode.as_ref(), "$" | "€" | "£" | "¥" | "₹");
            }
            if previous_end.is_some_and(|end| x - end > (s.line.size * 0.85).max(6.0)) {
                gap = Some(x - s.bounds.l);
            }
            if matches!(g.unicode.as_ref(), "." | ",")
                && order > 0 && order + 1 < s.line.glyphs.len()
                && [s.line.glyphs[order - 1], s.line.glyphs[order + 1]].iter()
                    .all(|&j| glyph(j).unicode.bytes().all(|b| b.is_ascii_digit()))
            {
                pivot = Some(x - s.bounds.l);
            }
            if g.unicode.as_ref() == " " {
                spaces += 1;
                adjusted += usize::from(g.word_spacing.abs() > EPS || trace.glyphs[i].tj_before.iter()
                    .any(|a| a.displacement.x / map.frame.scale > EPS));
            }
            previous_end = Some(x + map.advance(i));
        }
        (accounting, pivot, gap, spaces > 0 && adjusted * 2 >= spaces)
    }).collect();

    if rows.len() >= 2 && segments.iter().all(|(currency, _, gap, _)| *currency && gap.is_some()) {
        if let (Some(l), Some(r)) = (left, right) {
            return vec![Alignment::SplitAnchorAccounting {
                left_symbol: bounds.l + quantize(l),
                right_pivot: bounds.r - quantize(r),
            }];
        }
    }
    if left.is_some() && right.is_some() && rows.len() >= 2 && segments.iter().all(|s| s.3) {
        return vec![Alignment::Justified];
    }
    if rows.len() >= 2 && segments.iter().all(|s| s.2.is_some()) {
        if let Some(stop) = common(segments.iter().filter_map(|s| s.2)) {
            result.push(Alignment::Tab { stop: bounds.l + quantize(stop) });
        }
    }
    if left.is_some() {
        result.push(Alignment::Start);
    }
    if right.is_some() {
        result.push(Alignment::End);
    }
    if center(rows).is_some() {
        result.push(Alignment::Center);
    }
    if rows.len() >= 2 && segments.iter().all(|s| s.1.is_some()) {
        if let Some(pivot) = common(segments.iter().filter_map(|s| s.1)) {
            result.push(Alignment::Decimal { pivot: bounds.l + quantize(pivot) });
        }
    }
    result
}

fn explicit_tag(trace: &PageTrace, samples: &[Sample<'_>]) -> Option<Alignment> {
    let mut tags = Vec::new();
    for sample in samples {
        for &i in &sample.line.glyphs {
            let mut current = trace.glyphs[i].marked_content;
            while let Some(frame) = current.and_then(|i| trace.marked_content.get(i)) {
                if let Some(structure) = &frame.structure {
                    if matches!(structure.element_type.as_str(), "TD" | "TH" | "P") {
                        for attrs in &structure.attributes {
                            if attrs.get("WritingMode").is_some_and(|mode| !matches!(mode, TraceValue::Name(name) if name == "LrTb")) {
                                continue;
                            }
                            if let Some(TraceValue::Name(name)) = attrs.get("TextAlign") {
                                let tag = match name.as_str() {
                                    "Start" => Alignment::Start,
                                    "End" => Alignment::End,
                                    "Center" => Alignment::Center,
                                    "Justify" => Alignment::Justified,
                                    _ => continue,
                                };
                                if !tags.contains(&tag) {
                                    tags.push(tag);
                                }
                            }
                        }
                    }
                }
                current = frame.parent;
            }
        }
    }
    (tags.len() == 1).then(|| tags.remove(0))
}

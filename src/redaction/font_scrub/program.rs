use std::collections::{BTreeSet, HashMap};

use ttf_parser::{cff, cmap, Face, GlyphId, OutlineBuilder, Rect, Tag};

use crate::fonts::{
    cff_encoding::{parse_cff_font_matrix_scale, rebuild_cff},
    cmap_injector::{format4_subtable, replace_sfnt_tables},
    FontInfo,
};
use crate::{Error, Result};

use super::UsedCodes;

pub(super) struct ScrubbedProgram {
    pub(super) bytes: Vec<u8>,
    pub(super) bbox_1000: Option<[i64; 4]>,
    pub(super) glyph_names: Vec<String>,
}

pub(super) fn scrub_program(data: &[u8], info: &FontInfo, used: &UsedCodes) -> Result<ScrubbedProgram> {
    if data.first() == Some(&1) {
        let kept = kept_glyphs(info, used, None)?;
        scrub_cff(data, &kept, None)
    } else if let Ok(face) = Face::parse(data, 0) {
        let kept = kept_glyphs(info, used, Some(&face))?;
        scrub_sfnt(data, &face, kept)
    } else {
        Err(unsupported("unrecognized embedded font format"))
    }
}

fn kept_glyphs(info: &FontInfo, used: &UsedCodes, face: Option<&Face<'_>>) -> Result<BTreeSet<u16>> {
    let mut kept = BTreeSet::from([0]);
    if info.subtype == "Type0" {
        for &cid in &used.cids {
            let cid = u16::try_from(cid).map_err(|_| unsupported("CID is out of range"))?;
            let gid = if let Some(map) = &info.cff_cid_to_gid {
                *map.get(&cid).unwrap_or(&0)
            } else {
                info.cid_to_gid_map.as_ref().map_or(cid, |map| map.get_gid(cid))
            };
            kept.insert(gid);
        }
    } else {
        for &(code, _) in &used.codes {
            let byte = u8::try_from(code).map_err(|_| unsupported("simple font code is out of range"))?;
            let mut matched = false;
            if let Some(gid) = info.cff_gid_map.as_ref().and_then(|map| map.get(&byte)) {
                kept.insert(*gid);
                matched = true;
            }
            if let Some(face) = face {
                if let Some(gid) = info.diff_glyph_names.get(&byte).and_then(|name| face.glyph_index_by_name(name)) {
                    kept.insert(gid.0);
                    matched = true;
                }
                let unicode = info.char_to_unicode(code);
                if let Some(subtables) = face.tables().cmap.map(|table| table.subtables) {
                    for subtable in subtables {
                        use ttf_parser::PlatformId;
                        let gid = match (subtable.platform_id, subtable.encoding_id) {
                            (PlatformId::Macintosh, 0) => subtable.glyph_index(code),
                            (PlatformId::Windows, 0) => subtable.glyph_index(code)
                                .or_else(|| subtable.glyph_index(0xF000 + code)),
                            _ if subtable.is_unicode() => {
                                for ch in unicode.iter().flat_map(|text| text.chars()) {
                                    if let Some(gid) = subtable.glyph_index(u32::from(ch)) {
                                        kept.insert(gid.0);
                                        matched = true;
                                    }
                                }
                                None
                            },
                            _ => None,
                        };
                        if let Some(gid) = gid {
                            kept.insert(gid.0);
                            matched = true;
                        }
                    }
                }
            }
            if !matched {
                return Err(unsupported("could not resolve every surviving code to an embedded glyph"));
            }
        }
    }
    Ok(kept)
}

fn scrub_sfnt(data: &[u8], face: &Face<'_>, mut kept: BTreeSet<u16>) -> Result<ScrubbedProgram> {
    let raw = face.raw_face();
    if !matches!(data.get(..4), Some(b"OTTO" | b"\0\x01\0\0"))
        || [b"fvar", b"CFF2", b"COLR", b"SVG ", b"CBDT", b"sbix"]
            .into_iter().any(|tag| raw.table(Tag::from_bytes(tag)).is_some())
    {
        return Err(unsupported("embedded collection, variable, or color font"));
    }
    let glyphs = face.number_of_glyphs();
    if kept.last().is_some_and(|&gid| gid >= glyphs) {
        return Err(unsupported("surviving glyph ID is out of range"));
    }
    let mut tables: HashMap<u32, Option<Vec<u8>>> = HashMap::new();
    const RENDERING_TABLES: [&[u8; 4]; 16] = [
        b"cmap", b"glyf", b"loca", b"head", b"hhea", b"hmtx", b"vhea", b"vmtx", b"maxp", b"post", b"name", b"OS/2",
        b"cvt ", b"fpgm", b"prep", b"CFF ",
    ];
    let table_count = usize::from(word(data, 4).ok_or_else(|| unsupported("invalid sfnt header"))?);
    for index in 0..table_count {
        let record = 12 + index * 16;
        let tag: [u8; 4] = data
            .get(record..record + 4)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(|| unsupported("invalid sfnt table directory"))?;
        if !RENDERING_TABLES.contains(&&tag) {
            tables.insert(u32::from_be_bytes(tag), None);
        }
    }

    if let Some(cff) = raw.table(Tag::from_bytes(b"CFF ")) {
        let scrubbed_cff = scrub_cff(cff, &kept, Some(usize::from(glyphs)))?;
        tables.insert(u32::from_be_bytes(*b"CFF "), Some(scrubbed_cff.bytes));
    } else {
        let (glyf, loca) = scrub_glyf(face, &mut kept).ok_or_else(|| unsupported("invalid TrueType glyph data"))?;
        tables.insert(u32::from_be_bytes(*b"glyf"), Some(glyf));
        tables.insert(u32::from_be_bytes(*b"loca"), Some(loca));
    }

    let mut glyph_bboxes: HashMap<u16, Rect> = HashMap::new();
    let mut union_bbox: Option<Rect> = None;
    for &gid in &kept {
        if let Some(bb) = face.glyph_bounding_box(GlyphId(gid)) {
            glyph_bboxes.insert(gid, bb);
            union_bbox = Some(match union_bbox {
                None => bb,
                Some(acc) => Rect {
                    x_min: acc.x_min.min(bb.x_min),
                    y_min: acc.y_min.min(bb.y_min),
                    x_max: acc.x_max.max(bb.x_max),
                    y_max: acc.y_max.max(bb.y_max),
                },
            });
        }
    }
    let head_bbox = union_bbox.map_or([0i16; 4], |r| [r.x_min, r.y_min, r.x_max, r.y_max]);
    if let Some(head) = raw.table(Tag::from_bytes(b"head")) {
        let mut head = head.to_vec();
        if head.len() < 44 {
            return Err(unsupported("invalid embedded head table"));
        }
        head[36..38].copy_from_slice(&head_bbox[0].to_be_bytes());
        head[38..40].copy_from_slice(&head_bbox[1].to_be_bytes());
        head[40..42].copy_from_slice(&head_bbox[2].to_be_bytes());
        head[42..44].copy_from_slice(&head_bbox[3].to_be_bytes());
        tables.insert(u32::from_be_bytes(*b"head"), Some(head));
    }

    let mut avg_char_width: i16 = 0;
    for (header_key, metric_key, vertical) in [(b"hhea", b"hmtx", false), (b"vhea", b"vmtx", true)] {
        let Some(header) = raw.table(Tag::from_bytes(header_key)) else { continue };
        let mut header = header.to_vec();
        if header.len() < 36 {
            return Err(unsupported("invalid embedded metrics header"));
        }
        let mut metrics = Vec::with_capacity(usize::from(glyphs) * 4);
        let mut advance_max: u16 = 0;
        let mut min_lsb: Option<i32> = None;
        let mut min_rsb: Option<i32> = None;
        let mut max_extent: Option<i32> = None;
        let mut adv_sum: u64 = 0;
        let mut adv_count: u64 = 0;
        for gid in 0..glyphs {
            let id = GlyphId(gid);
            let (advance, bearing) = if !kept.contains(&gid) {
                (0, 0)
            } else if vertical {
                (face.glyph_ver_advance(id).unwrap_or(0), face.glyph_ver_side_bearing(id).unwrap_or(0))
            } else {
                (face.glyph_hor_advance(id).unwrap_or(0), face.glyph_hor_side_bearing(id).unwrap_or(0))
            };
            if kept.contains(&gid) {
                advance_max = advance_max.max(advance);
                if !vertical && advance > 0 {
                    adv_sum += u64::from(advance);
                    adv_count += 1;
                }
                if let Some(bb) = glyph_bboxes.get(&gid) {
                    let span = if vertical {
                        i32::from(bb.y_max) - i32::from(bb.y_min)
                    } else {
                        i32::from(bb.x_max) - i32::from(bb.x_min)
                    };
                    let lsb = i32::from(bearing);
                    let extent = lsb + span;
                    let rsb = i32::from(advance) - extent;
                    min_lsb = Some(min_lsb.map_or(lsb, |v| v.min(lsb)));
                    min_rsb = Some(min_rsb.map_or(rsb, |v| v.min(rsb)));
                    max_extent = Some(max_extent.map_or(extent, |v| v.max(extent)));
                }
            }
            metrics.extend_from_slice(&advance.to_be_bytes());
            metrics.extend_from_slice(&bearing.to_be_bytes());
        }
        if !vertical && adv_count > 0 {
            avg_char_width = (adv_sum / adv_count).min(i16::MAX as u64) as i16;
        }
        let clamp_i16 = |v: Option<i32>| -> i16 {
            v.unwrap_or(0).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
        };
        header[10..12].copy_from_slice(&advance_max.to_be_bytes());
        header[12..14].copy_from_slice(&clamp_i16(min_lsb).to_be_bytes());
        header[14..16].copy_from_slice(&clamp_i16(min_rsb).to_be_bytes());
        header[16..18].copy_from_slice(&clamp_i16(max_extent).to_be_bytes());
        header[34..36].copy_from_slice(&glyphs.to_be_bytes());
        tables.insert(u32::from_be_bytes(*header_key), Some(header));
        tables.insert(u32::from_be_bytes(*metric_key), Some(metrics));
    }
    let mut unicode_range: Option<(u16, u16)> = None;
    if let Some(cmap) = raw.table(Tag::from_bytes(b"cmap")) {
        let (cmap, range) = scrub_cmap(cmap, &kept).ok_or_else(|| unsupported("unsupported embedded cmap"))?;
        unicode_range = range;
        tables.insert(u32::from_be_bytes(*b"cmap"), Some(cmap));
    }
    if let Some(os2) = raw.table(Tag::from_bytes(b"OS/2")) {
        let mut os2 = os2.to_vec();
        if os2.len() >= 4 {
            os2[2..4].copy_from_slice(&avg_char_width.to_be_bytes());
        }
        if os2.len() >= 68 {
            let (first, last) = unicode_range.unwrap_or((0, 0));
            os2[64..66].copy_from_slice(&first.to_be_bytes());
            os2[66..68].copy_from_slice(&last.to_be_bytes());
        }
        tables.insert(u32::from_be_bytes(*b"OS/2"), Some(os2));
    }
    if let Some(post) = raw.table(Tag::from_bytes(b"post")) {
        let post = scrub_post(post, &kept).ok_or_else(|| unsupported("unsupported embedded glyph names"))?;
        tables.insert(u32::from_be_bytes(*b"post"), Some(post));
    }
    let output = replace_sfnt_tables(data, tables).ok_or_else(|| unsupported("could not rewrite embedded font tables"))?;
    let after = Face::parse(&output, 0).map_err(|_| unsupported("rewritten font could not be parsed"))?;
    let mut glyph_names = Vec::new();
    for &gid in &kept {
        let id = GlyphId(gid);
        if !same_outline(|pen| face.outline_glyph(id, pen), |pen| after.outline_glyph(id, pen)) {
            return Err(unsupported("rewriting the font changed a surviving outline"));
        }
        if gid != 0 {
            if let Some(name) = after.glyph_name(id).filter(|n| !n.is_empty() && *n != ".notdef") {
                glyph_names.push(name.to_string());
            }
        }
    }
    let upem = f64::from(after.units_per_em().max(1));
    let scale = 1000.0 / upem;
    let bbox_1000 = Some([
        (f64::from(head_bbox[0]) * scale).floor() as i64,
        (f64::from(head_bbox[1]) * scale).floor() as i64,
        (f64::from(head_bbox[2]) * scale).ceil() as i64,
        (f64::from(head_bbox[3]) * scale).ceil() as i64,
    ]);
    Ok(ScrubbedProgram { bytes: output, bbox_1000, glyph_names })
}

fn scrub_cmap(data: &[u8], kept: &BTreeSet<u16>) -> Option<(Vec<u8>, Option<(u16, u16)>)> {
    let table = cmap::Table::parse(data)?;
    let count = word(data, 2)?;
    let mut output = data.get(..4 + usize::from(count) * 8)?.to_vec();
    let mut built = HashMap::<u32, u32>::new();
    let mut unicode_range: Option<(u16, u16)> = None;
    for index in 0..count {
        let record = 4 + usize::from(index) * 8;
        let old_offset = u32::from_be_bytes(data.get(record + 4..record + 8)?.try_into().ok()?);
        let subtable = table.subtables.get(index)?;
        let offset = if let Some(&offset) = built.get(&old_offset) {
            if subtable.is_unicode() {
                subtable.codepoints(|code| {
                    if subtable.glyph_index(code).is_some_and(|gid| kept.contains(&gid.0)) {
                        let c = code.min(0xFFFF) as u16;
                        unicode_range = Some(unicode_range.map_or((c, c), |(lo, hi)| (lo.min(c), hi.max(c))));
                    }
                });
            }
            offset
        } else {
            if matches!(subtable.format, cmap::Format::MixedCoverage | cmap::Format::UnicodeVariationSequences(_)) {
                return None;
            }
            if matches!(subtable.format, cmap::Format::SegmentedCoverage(_) | cmap::Format::ManyToOneRangeMappings(_)) {
                let start = usize::try_from(old_offset).ok()?;
                let groups = u32::from_be_bytes(data.get(start + 12..start + 16)?.try_into().ok()?) as usize;
                let records = data.get(start + 16..start + 16 + groups.checked_mul(12)?)?;
                let mut total = 0usize;
                for group in records.chunks_exact(12) {
                    let first = u32::from_be_bytes(group[..4].try_into().ok()?);
                    let last = u32::from_be_bytes(group[4..8].try_into().ok()?);
                    total = total.checked_add(last.checked_sub(first)? as usize + 1)?;
                }
                if total > 0x110000 {
                    return None;
                }
            }
            let is_unicode = subtable.is_unicode();
            let mut map = HashMap::new();
            subtable.codepoints(|code| {
                if let Some(gid) = subtable.glyph_index(code).filter(|gid| kept.contains(&gid.0)) {
                    map.insert(code, gid.0);
                    if is_unicode {
                        let c = code.min(0xFFFF) as u16;
                        unicode_range = Some(unicode_range.map_or((c, c), |(lo, hi)| (lo.min(c), hi.max(c))));
                    }
                }
            });
            let bytes = if matches!(subtable.format, cmap::Format::ByteEncodingTable(_)) {
                let mut bytes = vec![0, 0, 1, 6, 0, 0];
                bytes.extend((0..256).map(|code| map.get(&code).copied().unwrap_or(0) as u8));
                bytes
            } else if matches!(subtable.format, cmap::Format::TrimmedArray(_) | cmap::Format::SegmentedCoverage(_) | cmap::Format::ManyToOneRangeMappings(_)) {
                format12(&map)?
            } else {
                format4_subtable(&map)?
            };
            let offset = u32::try_from(output.len()).ok()?;
            output.extend(bytes);
            built.insert(old_offset, offset);
            offset
        };
        output[record + 4..record + 8].copy_from_slice(&offset.to_be_bytes());
    }
    Some((output, unicode_range))
}

fn format12(map: &HashMap<u32, u16>) -> Option<Vec<u8>> {
    let mut pairs: Vec<_> = map.iter().map(|(&code, &glyph)| (code, u32::from(glyph))).collect();
    pairs.sort_unstable();
    let mut groups: Vec<(u32, u32, u32)> = Vec::new();
    for (code, glyph) in pairs {
        match groups.last_mut() {
            Some((first, last, start_gid)) if last.checked_add(1) == Some(code)
                && start_gid.checked_add(code - *first) == Some(glyph) => *last = code,
            _ => groups.push((code, code, glyph)),
        }
    }
    let length = u32::try_from(16 + groups.len() * 12).ok()?;
    let mut output = vec![0, 12, 0, 0];
    output.extend(length.to_be_bytes());
    output.extend(0u32.to_be_bytes());
    output.extend((groups.len() as u32).to_be_bytes());
    for (first, last, glyph) in groups {
        output.extend(first.to_be_bytes());
        output.extend(last.to_be_bytes());
        output.extend(glyph.to_be_bytes());
    }
    Some(output)
}

fn scrub_post(data: &[u8], kept: &BTreeSet<u16>) -> Option<Vec<u8>> {
    match data.get(..4)? {
        [0, 1 | 3, 0, 0] => Some(data.to_vec()),
        [0, 2, 0, 0] => {
            let count = usize::from(word(data, 32)?);
            let names_at = 34 + count * 2;
            let mut names = Vec::new();
            let mut tail = data.get(names_at..)?;
            while let Some(&size) = tail.first() {
                let end = 1 + usize::from(size);
                names.push(tail.get(..end)?);
                tail = tail.get(end..)?;
            }
            let mut output = data.get(..names_at)?.to_vec();
            let mut remapped = HashMap::new();
            for index in 0..count {
                let position = 34 + index * 2;
                let old = word(data, position)?;
                let new = if !kept.contains(&(index as u16)) {
                    0
                } else if old < 258 {
                    old
                } else if let Some(&new) = remapped.get(&old) {
                    new
                } else {
                    let new = u16::try_from(258 + remapped.len()).ok()?;
                    output.extend_from_slice(names.get(usize::from(old - 258))?);
                    remapped.insert(old, new);
                    new
                };
                output[position..position + 2].copy_from_slice(&new.to_be_bytes());
            }
            Some(output)
        },
        _ => None,
    }
}

fn scrub_glyf(face: &Face<'_>, kept: &mut BTreeSet<u16>) -> Option<(Vec<u8>, Vec<u8>)> {
    let raw = face.raw_face();
    let head = raw.table(Tag::from_bytes(b"head"))?;
    let glyf = raw.table(Tag::from_bytes(b"glyf"))?;
    let loca = raw.table(Tag::from_bytes(b"loca"))?;
    let short = match head.get(50..52)? {
        [0, 0] => true,
        [0, 1] => false,
        _ => return None,
    };
    let count = usize::from(face.number_of_glyphs()) + 1;
    let offsets: Vec<usize> = if short {
        loca.chunks_exact(2).take(count).map(|chunk| {
            usize::from(u16::from_be_bytes([chunk[0], chunk[1]])) * 2
        }).collect()
    } else {
        loca.chunks_exact(4).take(count).map(|chunk| {
            u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as usize
        }).collect()
    };
    if offsets.len() != count || offsets.windows(2).any(|w| w[0] > w[1] || w[1] > glyf.len()) {
        return None;
    }
    let mut pending: Vec<_> = kept.iter().copied().collect();
    while let Some(gid) = pending.pop() {
        let i = usize::from(gid);
        let glyph = glyf.get(*offsets.get(i)?..*offsets.get(i + 1)?)?;
        if glyph.is_empty() || i16::from_be_bytes(glyph.get(..2)?.try_into().ok()?) >= 0 {
            continue;
        }
        let mut position = 10;
        loop {
            let flags = word(glyph, position)?;
            let component = word(glyph, position + 2)?;
            if kept.insert(component) {
                pending.push(component);
            }
            position += 4 + if flags & 1 == 0 { 2 } else { 4 };
            position += match flags & 0xC8 {
                0 => 0,
                0x08 => 2,
                0x40 => 4,
                0x80 => 8,
                _ => return None,
            };
            if flags & 0x20 == 0 {
                break;
            }
        }
    }
    let mut new_glyf = Vec::new();
    let mut new_loca = Vec::with_capacity(count * if short { 2 } else { 4 });
    for (gid, offset) in offsets.iter().enumerate() {
        if short {
            new_loca.extend_from_slice(&u16::try_from(new_glyf.len() / 2).ok()?.to_be_bytes());
        } else {
            new_loca.extend_from_slice(&u32::try_from(new_glyf.len()).ok()?.to_be_bytes());
        }
        if kept.contains(&(gid as u16)) && gid + 1 < count {
            new_glyf.extend_from_slice(glyf.get(*offset..offsets[gid + 1])?);
        }
    }
    Some((new_glyf, new_loca))
}

fn word(data: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_be_bytes(data.get(offset..offset + 2)?.try_into().ok()?))
}

fn scrub_cff(data: &[u8], kept: &BTreeSet<u16>, glyph_count: Option<usize>) -> Result<ScrubbedProgram> {
    let original = cff::Table::parse(data).ok_or_else(|| unsupported("invalid embedded CFF"))?;
    let mut union_bbox: Option<Rect> = None;
    for &gid in kept {
        let mut pen = Outline::default();
        if let Ok(bb) = original.outline(GlyphId(gid), &mut pen) {
            if !pen.0.is_empty() {
                union_bbox = Some(match union_bbox {
                    None => bb,
                    Some(acc) => Rect {
                        x_min: acc.x_min.min(bb.x_min),
                        y_min: acc.y_min.min(bb.y_min),
                        x_max: acc.x_max.max(bb.x_max),
                        y_max: acc.y_max.max(bb.y_max),
                    },
                });
            }
        }
    }
    let cff_bbox = union_bbox.map_or([0i32; 4], |r| {
        [i32::from(r.x_min), i32::from(r.y_min), i32::from(r.x_max), i32::from(r.y_max)]
    });
    let glyphs = glyph_count.unwrap_or_else(|| kept.last().map_or(1, |&gid| usize::from(gid) + 1));
    let charstrings = (0..glyphs)
        .map(|gid| {
            let id = GlyphId(u16::try_from(gid).ok()?);
            let mut pen = Outline::default();
            if gid == 0 || kept.contains(&id.0) {
                let _ = original.outline(id, &mut pen);
            }
            pen.charstring()
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| unsupported("could not re-encode a surviving CFF outline"))?;
    let output = rebuild_cff(data, kept, &charstrings, cff_bbox)
        .ok_or_else(|| unsupported("could not rebuild the embedded CFF"))?;
    let after = cff::Table::parse(&output).ok_or_else(|| unsupported("rewritten CFF could not be parsed"))?;
    let mut glyph_names = Vec::new();
    for &gid in kept {
        let id = GlyphId(gid);
        if !same_outline(|pen| original.outline(id, pen).ok(), |pen| after.outline(id, pen).ok()) {
            return Err(unsupported("rewriting the CFF changed a surviving outline"));
        }
        if gid != 0 {
            if let Some(name) = after.glyph_name(id).filter(|n| !n.is_empty() && *n != ".notdef") {
                glyph_names.push(name.to_string());
            }
        }
    }
    let scale = parse_cff_font_matrix_scale(&output).unwrap_or(0.001) * 1000.0;
    let bbox_1000 = Some([
        (f64::from(cff_bbox[0]) * scale).floor() as i64,
        (f64::from(cff_bbox[1]) * scale).floor() as i64,
        (f64::from(cff_bbox[2]) * scale).ceil() as i64,
        (f64::from(cff_bbox[3]) * scale).ceil() as i64,
    ]);
    Ok(ScrubbedProgram { bytes: output, bbox_1000, glyph_names })
}

#[derive(Default, PartialEq)]
struct Outline(Vec<(u8, [f32; 6])>);

impl OutlineBuilder for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0.push((0, [x, y, 0.0, 0.0, 0.0, 0.0]));
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.0.push((1, [x, y, 0.0, 0.0, 0.0, 0.0]));
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.0.push((2, [x1, y1, x, y, 0.0, 0.0]));
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.0.push((3, [x1, y1, x2, y2, x, y]));
    }

    fn close(&mut self) {
        self.0.push((4, [0.0; 6]));
    }
}

impl Outline {
    fn charstring(&self) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        let (mut x, mut y) = (0f32, 0f32);
        for (kind, p) in &self.0 {
            let (points, op): (&[f32], u8) = match kind {
                0 => (&p[..2], 21),
                1 => (&p[..2], 5),
                3 => (&p[..6], 8),
                4 => continue,
                _ => return None,
            };
            for pair in points.chunks(2) {
                put_number(pair[0] - x, &mut out)?;
                put_number(pair[1] - y, &mut out)?;
                (x, y) = (pair[0], pair[1]);
            }
            out.push(op);
        }
        out.push(14);
        Some(out)
    }
}

fn put_number(value: f32, out: &mut Vec<u8>) -> Option<()> {
    if value.fract() == 0.0 && (-32768.0..=32767.0).contains(&value) {
        let v = value as i32;
        match v {
            -107..=107 => out.push((v + 139) as u8),
            108..=1131 => out.extend_from_slice(&[((v - 108) / 256 + 247) as u8, ((v - 108) % 256) as u8]),
            -1131..=-108 => out.extend_from_slice(&[((-v - 108) / 256 + 251) as u8, ((-v - 108) % 256) as u8]),
            _ => {
                out.push(28);
                out.extend_from_slice(&(v as i16).to_be_bytes());
            },
        }
    } else {
        let fixed = (f64::from(value) * 65536.0).round();
        if !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&fixed) {
            return None;
        }
        out.push(255);
        out.extend_from_slice(&(fixed as i32).to_be_bytes());
    }
    Some(())
}

pub(crate) fn matching_outlines(
    source: &Face<'_>, source_glyph: GlyphId, target: &Face<'_>, target_glyph: GlyphId,
) -> bool {
    source.glyph_hor_advance(source_glyph) == target.glyph_hor_advance(target_glyph)
        && same_outline(
            |pen| source.outline_glyph(source_glyph, pen),
            |pen| target.outline_glyph(target_glyph, pen),
        )
}

fn same_outline(
    before: impl FnOnce(&mut Outline) -> Option<ttf_parser::Rect>,
    after: impl FnOnce(&mut Outline) -> Option<ttf_parser::Rect>,
) -> bool {
    let mut first = Outline::default();
    let mut second = Outline::default();
    before(&mut first) == after(&mut second) && first == second
}

fn unsupported(message: &str) -> Error {
    Error::Unsupported(message.into())
}

//! Scrub unused glyph data from fonts after destructive redaction.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write;

use sha2::{Digest, Sha256};

use crate::editor::DocumentEditor;
use crate::fonts::cmap::parse_tounicode_cmap;
use crate::fonts::FontInfo;
use crate::maya::standard_fonts;
use crate::maya::stream::{decode, resolve};
use crate::object::{Object, ObjectRef};
use crate::{Error, PdfDocument, Result};

mod program;
mod usage;

pub(crate) use program::matching_outlines;
pub(crate) use usage::FontUsage;
use usage::{FontKey, Location, Step, UsedCodes};

type Dictionary = HashMap<String, Object>;

/// Font data retained during glyph removal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontScrubFlag {
    /// PDF object number, or the enclosing object number for a direct font.
    pub font_id: u32,
    /// Why the data could not be scrubbed safely.
    pub reason: String,
}

/// Font data that could not be scrubbed during glyph removal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemovalReport {
    /// Fonts with data retained for the stated reason.
    pub flags: Vec<FontScrubFlag>,
}

impl RemovalReport {
    fn flag(&mut self, font_id: u32, reason: impl ToString) {
        let flag = FontScrubFlag { font_id, reason: reason.to_string() };
        if !self.flags.contains(&flag) {
            self.flags.push(flag);
        }
    }
}

/// One font's redaction-relevant state. `widths[i]` is the advance for
/// glyph code `first_char + i` (PDF `/Widths` semantics); codes outside
/// `first_char .. first_char + widths.len()` use `missing_width`.
#[derive(Debug, Clone, PartialEq)]
pub struct FontScrubInput {
    /// `/FirstChar` — code of `widths[0]`.
    pub first_char: u32,
    /// `/Widths` array (advances, glyph-space /1000 units as stored).
    pub widths: Vec<f32>,
    /// `/MissingWidth` (default `0.0`) — the neutral advance a scrubbed
    /// code is reset to so it no longer fingerprints the removed glyph.
    pub missing_width: f32,
    /// `/ToUnicode` mappings: glyph code → UTF-8 text.
    pub to_unicode: BTreeMap<u32, String>,
    /// Glyph codes removed by text pruning (this resource).
    pub removed_codes: BTreeSet<u32>,
    /// Glyph codes still used by at least one *surviving* run.
    pub surviving_codes: BTreeSet<u32>,
}

/// The scrubbed font metrics.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FontScrubResult {
    /// `/Widths` with redaction-only codes reset to `missing_width`.
    pub widths: Vec<f32>,
    /// `/ToUnicode` with redaction-only mappings dropped.
    pub to_unicode: BTreeMap<u32, String>,
    /// Distinct codes actually scrubbed (removed and not surviving).
    pub codes_scrubbed: usize,
}

/// A code is *redaction-only* — safe to scrub — iff it was removed and
/// no surviving run still uses it.
fn is_redaction_only(code: u32, input: &FontScrubInput) -> bool {
    input.removed_codes.contains(&code) && !input.surviving_codes.contains(&code)
}

/// Scrub one font: reset redaction-only `/Widths` entries to
/// `/MissingWidth` and drop their `/ToUnicode` mappings. Codes still
/// used by surviving text are left untouched (must not break visible
/// glyphs — G2 conservative on the *surviving* side).
pub fn scrub_font(input: &FontScrubInput) -> FontScrubResult {
    let mut scrubbed: BTreeSet<u32> = BTreeSet::new();

    let mut widths = input.widths.clone();
    for (i, w) in widths.iter_mut().enumerate() {
        let code = input.first_char + i as u32;
        if is_redaction_only(code, input) {
            *w = input.missing_width;
            scrubbed.insert(code);
        }
    }

    let mut to_unicode = BTreeMap::new();
    for (&code, text) in &input.to_unicode {
        if is_redaction_only(code, input) {
            scrubbed.insert(code);
        } else {
            to_unicode.insert(code, text.clone());
        }
    }

    FontScrubResult {
        widths,
        to_unicode,
        codes_scrubbed: scrubbed.len(),
    }
}

impl FontUsage {
    pub(crate) fn scrub_with_options(
        &self,
        document: &PdfDocument,
        editor: &mut DocumentEditor,
        replace_unused: bool,
    ) -> Result<(bool, RemovalReport)> {
        let mut report = RemovalReport::default();
        let mut scrubber = Scrubber { document, editor, usage: self, report: &mut report, replace_unused };
        let mut changed = false;
        for id in document.all_object_ids() {
            let reference = ObjectRef::new(id, 0);
            let Ok(mut value) = document.load_object(reference) else { continue };
            if scrubber.visit(&mut value, id, &Location::object(id), true)? {
                scrubber.editor.stage_object(id, document.decrypt_stream_for_copy(value, reference)?);
                changed = true;
            }
        }
        Ok((changed, report))
    }
}

struct Scrubber<'a> {
    document: &'a PdfDocument,
    editor: &'a mut DocumentEditor,
    usage: &'a FontUsage,
    report: &'a mut RemovalReport,
    replace_unused: bool,
}

impl Scrubber<'_> {
    fn visit(&mut self, value: &mut Object, owner: u32, location: &Location, indirect: bool) -> Result<bool> {
        let mut changed = false;
        if matches!(value, Object::Dictionary(_))
            && (entry(value, "Type").and_then(Object::as_name) == Some("Font")
                || entry(value, "Subtype").and_then(Object::as_name).is_some_and(|s| {
                    matches!(s, "Type0" | "Type1" | "MMType1" | "TrueType" | "Type3")
                }))
        {
            let key = if indirect {
                FontKey::Indirect(owner)
            } else {
                self.usage.direct_key(location.clone())
            };
            if let Some(used) = self.usage.fonts.get(&key) {
                if let Some(error) = &used.error {
                    self.report.flag(owner, error);
                } else if let Object::Dictionary(dict) = value {
                    return self.scrub_dictionary(dict, used, owner);
                }
            }
        }
        match value {
            Object::Array(items) => {
                for (index, item) in items.iter_mut().enumerate() {
                    changed |= self.visit(item, owner, &location.child(Step::Index(index)), false)?;
                }
            },
            Object::Dictionary(dict) | Object::Stream { dict, .. } => {
                let mut keys: Vec<_> = dict.keys().cloned().collect();
                keys.sort_unstable();
                for key in keys {
                    if let Some(child) = dict.get_mut(&key) {
                        changed |= self.visit(child, owner, &location.child(Step::Key(key)), false)?;
                    }
                }
            },
            _ => {},
        }
        Ok(changed)
    }

    fn scrub_dictionary(&mut self, dict: &mut Dictionary, used: &UsedCodes, owner: u32) -> Result<bool> {
        if self.replace_unused && used.codes.is_empty() {
            // An unused font resource needs no original encoding or program.
            *dict = Dictionary::from([
                ("Type".into(), Object::Name("Font".into())),
                ("Subtype".into(), Object::Name("Type1".into())),
                ("BaseFont".into(), Object::Name("Helvetica".into())),
            ]);
            return Ok(true);
        }
        let original = dict.clone();
        let font = Object::Dictionary(original.clone());
        let codes: BTreeSet<_> = used.codes.iter().map(|(code, _)| *code).collect();
        let mut input = FontScrubInput {
            first_char: 0,
            widths: Vec::new(),
            missing_width: 0.0,
            to_unicode: BTreeMap::new(),
            removed_codes: BTreeSet::new(),
            surviving_codes: codes.clone(),
        };
        let widths = self.array(dict, "Widths")?;
        let mut simple_missing_width = 0.0f32;
        if let Some(widths) = &widths {
            input.first_char = dict.get("FirstChar").map(|v| resolve(self.document, v)).transpose()?
                .and_then(|(v, _)| v.as_integer()).and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| invalid("invalid font /FirstChar"))?;
            if input.first_char > 255 || widths.len() > 256 {
                return Err(invalid("invalid simple font width range"));
            }
            if let Some(fd) = dict.get("FontDescriptor") {
                if let Ok(fd_dict) = self.dictionary(fd) {
                    if let Some(mw) = fd_dict.get("MissingWidth") {
                        if let Ok((val, _)) = resolve(self.document, mw) {
                            if let Some(v) = val.as_real().or_else(|| val.as_integer().map(|n| n as f64)) {
                                simple_missing_width = v as f32;
                            }
                        }
                    }
                }
            }
            for (index, width) in widths.iter().enumerate() {
                let value = resolve(self.document, width)?.0;
                let value = value.as_real().or_else(|| value.as_integer().map(|n| n as f64))
                    .ok_or_else(|| invalid("invalid font width"))?;
                input.widths.push(value as f32);
                input.removed_codes.insert(input.first_char + index as u32);
            }
        }
        let mut wmode = 0;
        if let Some(to_unicode) = dict.get("ToUnicode") {
            let (value, reference) = resolve(self.document, to_unicode)?;
            match value {
                value @ Object::Stream { .. } => {
                    let decoded = decode(self.document, value, reference)?;
                    let cmap = parse_tounicode_cmap(&decoded)?;
                    wmode = cmap.wmode;
                    input.to_unicode.extend(codes.iter().filter_map(|code| {
                        cmap.get(code).map(|unicode| (*code, unicode.into_owned()))
                    }));
                },
                Object::Name(name) if matches!(name.as_str(), "Identity-H" | "Identity-V") => {
                    wmode = u8::from(name == "Identity-V");
                    input.to_unicode.extend(codes.iter().filter_map(|&code| {
                        char::from_u32(code).filter(|ch| !ch.is_control()).map(|ch| (code, ch.to_string()))
                    }));
                },
                _ => self.report.flag(owner, "unsupported /ToUnicode entry"),
            }
        }
        let scrubbed = scrub_font(&input);
        if let Some(widths) = widths {
            let live: Vec<_> = (0..widths.len()).filter(|&i| codes.contains(&(input.first_char + i as u32))).collect();
            let (first, last, values) = match (live.first(), live.last()) {
                (Some(&first), Some(&last)) => {
                    let values = (first..=last).map(|i| {
                        if codes.contains(&(input.first_char + i as u32)) {
                            widths[i].clone()
                        } else {
                            Object::Integer(scrubbed.widths[i] as i64)
                        }
                    }).collect();
                    (input.first_char + first as u32, input.first_char + last as u32, values)
                },
                _ => (0, 0, vec![Object::Integer(0)]),
            };
            dict.insert("FirstChar".into(), Object::Integer(i64::from(first)));
            dict.insert("LastChar".into(), Object::Integer(i64::from(last)));
            dict.insert("Widths".into(), Object::Array(values));
        }
        if dict.contains_key("ToUnicode") {
            if scrubbed.to_unicode.is_empty() {
                dict.remove("ToUnicode");
            } else {
                let bytes = to_unicode_cmap(&used.codes, &scrubbed.to_unicode, wmode);
                dict.insert("ToUnicode".into(), self.new_stream(Dictionary::new(), bytes));
            }
        }

        match dict.get("Subtype").and_then(Object::as_name) {
            Some("Type0") => {
                let descendants = self.array(dict, "DescendantFonts")?
                    .ok_or_else(|| invalid("missing /DescendantFonts"))?;
                let [descendant] = descendants.as_slice() else {
                    return Err(invalid("expected a single descendant font"));
                };
                let mut descendant = self.dictionary(descendant)?;
                let original_descendant = descendant.clone();
                for (key, stride) in [("W", 1), ("W2", 3)] {
                    if let Some(items) = self.array(&descendant, key)? {
                        let widths = self.cid_widths(&items, &used.cids, stride)?;
                        descendant.insert(key.into(), Object::Array(widths));
                    }
                }
                let info = FontInfo::from_dict(&font, self.document)?;
                if let Some(map) = &info.cid_to_gid_map {
                    let last = used.cids.last().map_or(Ok(0), |&cid| u16::try_from(cid)).map_err(|_| invalid("CID out of range"))?;
                    let mut bytes = vec![0; (usize::from(last) + 1) * 2];
                    for &cid in &used.cids {
                        let code = u16::try_from(cid).map_err(|_| invalid("CID out of range"))?;
                        let offset = 2 * usize::from(code);
                        bytes[offset..offset + 2].copy_from_slice(&map.get_gid(code).to_be_bytes());
                    }
                    descendant.insert("CIDToGIDMap".into(), self.new_stream(Dictionary::new(), bytes));
                }
                let default_w = if info.has_explicit_dw { info.cid_default_width } else { 1000.0 };
                let surviving_widths: Vec<f32> = used.cids.iter().map(|&cid| {
                    u16::try_from(cid).ok()
                        .and_then(|c| info.cid_widths.as_ref().and_then(|m| m.get(&c)).copied())
                        .unwrap_or(default_w)
                }).collect();
                let tag = self.descriptor(
                    &mut descendant,
                    &info,
                    used,
                    &surviving_widths,
                    &[],
                    owner,
                    dict.get("BaseFont"),
                )?;
                if let Some(tag) = tag {
                    self.replace_prefix(dict, "BaseFont", &tag)?;
                    self.replace_prefix(&mut descendant, "BaseFont", &tag)?;
                }
                if descendant != original_descendant {
                    let descendant = self.editor.stage_new_object(Object::Dictionary(descendant));
                    dict.insert("DescendantFonts".into(), Object::Array(vec![Object::Reference(descendant)]));
                }
            },
            _ => {
                let fallback_names = self.simple_encoding(dict, &codes)?;
                let surviving_widths: Vec<f32> = if !input.widths.is_empty() {
                    codes.iter().map(|&code| {
                        code.checked_sub(input.first_char)
                            .and_then(|i| input.widths.get(i as usize).copied())
                            .unwrap_or(simple_missing_width)
                    }).collect()
                } else {
                    Vec::new()
                };
                if dict.contains_key("FontDescriptor") {
                    let info = FontInfo::from_dict(&font, self.document)?;
                    let tag = self.descriptor(
                        dict,
                        &info,
                        used,
                        &surviving_widths,
                        &fallback_names,
                        owner,
                        None,
                    )?;
                    if let Some(tag) = tag {
                        self.replace_prefix(dict, "BaseFont", &tag)?;
                    }
                } else if self.has_prefix(dict.get("BaseFont"))? {
                    let tag = fallback_subset_tag(used, &surviving_widths);
                    self.replace_prefix(dict, "BaseFont", &tag)?;
                }
            },
        }
        Ok(*dict != original)
    }

    fn simple_encoding(&self, dict: &mut Dictionary, codes: &BTreeSet<u32>) -> Result<Vec<String>> {
        let encoding = dict.get("Encoding").map(|value| resolve(self.document, value)).transpose()?;
        let mut differences = BTreeMap::new();
        if let Some((Object::Dictionary(mut encoding), _)) = encoding.clone() {
            if let Some(items) = self.array(&encoding, "Differences")? {
                let mut code = 0;
                for item in &items {
                    match resolve(self.document, item)?.0 {
                        Object::Integer(n) => code = u32::try_from(n).map_err(|_| invalid("invalid /Differences code"))?,
                        Object::Name(name) if code <= 255 => {
                            if codes.contains(&code) {
                                differences.insert(code, name);
                            }
                            code += 1;
                        },
                        _ => return Err(invalid("invalid /Differences glyph name")),
                    }
                }
                let items = differences.iter().flat_map(|(&code, name)| {
                    [Object::Integer(i64::from(code)), Object::Name(name.clone())]
                }).collect();
                encoding.insert("Differences".into(), Object::Array(items));
                dict.insert("Encoding".into(), Object::Dictionary(encoding));
            }
        }
        let base = encoding.as_ref().and_then(|(value, _)| {
            value.as_name().or_else(|| entry(value, "BaseEncoding").and_then(Object::as_name))
        }).unwrap_or("StandardEncoding");
        let resolved_names: Vec<String> = codes.iter().filter_map(|&code| {
            differences.get(&code).map(String::as_str)
                .or_else(|| standard_fonts::encoding(base, u8::try_from(code).ok()?))
                .filter(|name| !name.is_empty() && *name != ".notdef")
                .map(str::to_string)
        }).collect();
        if let Some(procedures) = dict.get("CharProcs") {
            let mut procedures = self.dictionary(procedures)?;
            let names: BTreeSet<_> = resolved_names.iter().map(String::as_str).collect();
            if codes.iter().any(|&code| !differences.contains_key(&code) && base == "MacExpertEncoding") {
                return Err(invalid("cannot resolve Type3 MacExpertEncoding glyph names"));
            }
            procedures.retain(|name, _| name == ".notdef" || names.contains(name.as_str()));
            dict.insert("CharProcs".into(), Object::Dictionary(procedures));
        }
        Ok(resolved_names)
    }

    fn descriptor(
        &mut self,
        dict: &mut Dictionary,
        info: &FontInfo,
        used: &UsedCodes,
        surviving_widths: &[f32],
        fallback_names: &[String],
        owner: u32,
        outer_base_font: Option<&Object>,
    ) -> Result<Option<String>> {
        let Some(value) = dict.get("FontDescriptor") else {
            if self.has_prefix(outer_base_font)? || self.has_prefix(dict.get("BaseFont"))? {
                return Ok(Some(fallback_subset_tag(used, surviving_widths)));
            }
            return Ok(None);
        };
        let mut descriptor = self.dictionary(value)?;
        let original = descriptor.clone();
        if descriptor.contains_key("CIDSet") {
            let last = used.cids.last().map_or(Ok(0), |&cid| u16::try_from(cid)).map_err(|_| invalid("CID out of range"))?;
            let mut bytes = vec![0; usize::from(last) / 8 + 1];
            for &cid in &used.cids {
                bytes[cid as usize / 8] |= 0x80 >> (cid % 8);
            }
            descriptor.insert("CIDSet".into(), self.new_stream(Dictionary::new(), bytes));
        }
        let mut scrubbed_program_bytes: Option<Vec<u8>> = None;
        let mut scrubbed_bbox: Option<[i64; 4]> = None;
        let mut program_names: Vec<String> = Vec::new();
        for key in ["FontFile", "FontFile2", "FontFile3"] {
            let Some(value) = descriptor.get(key) else { continue };
            if key == "FontFile" {
                self.report.flag(owner, "embedded Type 1 program uses an unsupported format");
                continue;
            }
            match self.program(key, value, info, used) {
                Ok((stream, scrubbed)) => {
                    if let Some(stream) = stream {
                        descriptor.insert(key.into(), Object::Reference(self.editor.stage_new_object(stream)));
                    }
                    scrubbed_program_bytes = Some(scrubbed.bytes);
                    scrubbed_bbox = scrubbed.bbox_1000;
                    program_names = scrubbed.glyph_names;
                },
                Err(error) => self.report.flag(owner, error),
            }
        }
        if let Some([llx, lly, urx, ury]) = scrubbed_bbox {
            if descriptor.contains_key("FontBBox") {
                descriptor.insert(
                    "FontBBox".into(),
                    Object::Array(vec![
                        Object::Integer(llx),
                        Object::Integer(lly),
                        Object::Integer(urx),
                        Object::Integer(ury),
                    ]),
                );
            }
        }
        if descriptor.contains_key("AvgWidth") || descriptor.contains_key("MaxWidth") {
            let (avg_w, max_w) = summary_widths(surviving_widths);
            if descriptor.contains_key("AvgWidth") {
                descriptor.insert("AvgWidth".into(), Object::Integer(avg_w));
            }
            if descriptor.contains_key("MaxWidth") {
                descriptor.insert("MaxWidth".into(), Object::Integer(max_w));
            }
        }
        if descriptor.contains_key("CharSet") {
            let mut names: BTreeSet<&str> = if !program_names.is_empty() {
                program_names.iter().map(String::as_str).collect()
            } else {
                fallback_names.iter().map(String::as_str).collect()
            };
            names.remove(".notdef");
            if names.is_empty() {
                descriptor.remove("CharSet");
            } else {
                let mut charset = String::new();
                for name in names {
                    charset.push('/');
                    charset.push_str(name);
                }
                descriptor.insert("CharSet".into(), Object::String(charset.into_bytes()));
            }
        }
        let needs_prefix = self.has_prefix(outer_base_font)?
            || self.has_prefix(dict.get("BaseFont"))?
            || self.has_prefix(descriptor.get("FontName"))?;
        let tag = if needs_prefix {
            let tag = match &scrubbed_program_bytes {
                Some(bytes) => subset_tag_from_bytes(bytes),
                None => fallback_subset_tag(used, surviving_widths),
            };
            self.replace_prefix(&mut descriptor, "FontName", &tag)?;
            Some(tag)
        } else {
            None
        };
        if descriptor != original {
            let reference = self.editor.stage_new_object(Object::Dictionary(descriptor));
            dict.insert("FontDescriptor".into(), Object::Reference(reference));
        }
        Ok(tag)
    }

    fn has_prefix(&self, value: Option<&Object>) -> Result<bool> {
        let Some(value) = value else { return Ok(false) };
        let (resolved, _) = resolve(self.document, value)?;
        Ok(resolved.as_name().is_some_and(has_subset_prefix))
    }

    fn replace_prefix(&self, dict: &mut Dictionary, key: &str, tag: &str) -> Result<()> {
        let Some(value) = dict.get(key) else { return Ok(()) };
        let (resolved, _) = resolve(self.document, value)?;
        if let Some(name) = resolved.as_name() {
            if has_subset_prefix(name) {
                dict.insert(key.into(), Object::Name(format!("{tag}+{}", &name[7..])));
            }
        }
        Ok(())
    }

    fn program(
        &self,
        key: &str,
        value: &Object,
        info: &FontInfo,
        used: &UsedCodes,
    ) -> Result<(Option<Object>, program::ScrubbedProgram)> {
        let (stream, reference) = resolve(self.document, value)?;
        let mut dict = stream.as_dict().ok_or_else(|| invalid("invalid embedded font stream"))?.clone();
        let data = decode(self.document, stream, reference)?;
        let scrubbed = program::scrub_program(&data, info, used)?;
        if data == scrubbed.bytes {
            return Ok((None, scrubbed));
        }
        if key == "FontFile2" || dict.contains_key("Length1") {
            dict.insert("Length1".into(), Object::Integer(scrubbed.bytes.len() as i64));
        }
        let stream = raw_stream(dict, scrubbed.bytes.clone());
        Ok((Some(stream), scrubbed))
    }

    fn new_stream(&mut self, dict: Dictionary, data: Vec<u8>) -> Object {
        Object::Reference(self.editor.stage_new_object(raw_stream(dict, data)))
    }

    fn array(&self, dict: &Dictionary, key: &str) -> Result<Option<Vec<Object>>> {
        dict.get(key).map(|value| match resolve(self.document, value)?.0 {
            Object::Array(items) => Ok(items),
            _ => Err(invalid(&format!("invalid font /{key} array"))),
        }).transpose()
    }

    fn dictionary(&self, value: &Object) -> Result<Dictionary> {
        match resolve(self.document, value)?.0 {
            Object::Dictionary(dict) => Ok(dict),
            _ => Err(invalid("invalid font dictionary")),
        }
    }

    fn cid_widths(&self, items: &[Object], used: &BTreeSet<u32>, stride: usize) -> Result<Vec<Object>> {
        let mut result = BTreeMap::new();
        let mut cursor = 0;
        while cursor < items.len() {
            let first = resolve(self.document, &items[cursor])?.0.as_integer()
                .and_then(|n| u32::try_from(n).ok()).ok_or_else(|| invalid("invalid CID width start"))?;
            let next = items.get(cursor + 1).ok_or_else(|| invalid("incomplete CID width entry"))?;
            match resolve(self.document, next)?.0 {
                Object::Array(widths) if widths.len() % stride == 0 => {
                    let end = first.checked_add((widths.len() / stride) as u32)
                        .ok_or_else(|| invalid("CID width range overflow"))?;
                    for &cid in used.range(first..end) {
                        let start = (cid - first) as usize * stride;
                        result.insert(cid, widths[start..start + stride].to_vec());
                    }
                    cursor += 2;
                },
                Object::Integer(last) if last >= i64::from(first) && last <= i64::from(u16::MAX) => {
                    let widths = items.get(cursor + 2..cursor + 2 + stride)
                        .ok_or_else(|| invalid("incomplete CID width range"))?;
                    for &cid in used.range(first..=last as u32) {
                        result.insert(cid, widths.to_vec());
                    }
                    cursor += 2 + stride;
                },
                _ => return Err(invalid("invalid CID width entry")),
            }
        }
        let mut widths = Vec::new();
        let mut previous = None;
        for (cid, values) in result {
            if previous != cid.checked_sub(1) || widths.is_empty() {
                widths.push(Object::Integer(i64::from(cid)));
                widths.push(Object::Array(Vec::new()));
            }
            if let Some(Object::Array(sequence)) = widths.last_mut() {
                sequence.extend(values);
            }
            previous = Some(cid);
        }
        Ok(widths)
    }
}

fn raw_stream(mut dict: Dictionary, data: Vec<u8>) -> Object {
    for key in ["Filter", "DecodeParms", "DL"] {
        dict.remove(key);
    }
    dict.insert("Length".into(), Object::Integer(data.len() as i64));
    Object::Stream { dict, data: data.into() }
}

pub(crate) fn to_unicode_cmap(codes: &BTreeSet<(u32, usize)>, mappings: &BTreeMap<u32, String>, wmode: u8) -> Vec<u8> {
    let lengths: BTreeSet<_> = codes.iter().map(|&(_, len)| len).collect();
    let mut cmap = format!("/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n/CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n/WMode {wmode} def\n{} begincodespacerange\n", lengths.len());
    for len in lengths {
        let _ = writeln!(cmap, "<{}> <{}>", "00".repeat(len), "FF".repeat(len));
    }
    cmap.push_str("endcodespacerange\n");
    let entries: Vec<_> = codes.iter().filter_map(|&(code, len)| {
        mappings.get(&code).map(|text| (code, len, text))
    }).collect();
    for chunk in entries.chunks(100) {
        let _ = writeln!(cmap, "{} beginbfchar", chunk.len());
        for &(code, len, text) in chunk {
            let _ = write!(cmap, "<{code:0width$X}> <", width = len * 2);
            for unit in text.encode_utf16() {
                let _ = write!(cmap, "{unit:04X}");
            }
            cmap.push_str(">\n");
        }
        cmap.push_str("endbfchar\n");
    }
    cmap.push_str("endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");
    cmap.into_bytes()
}

pub(crate) fn has_subset_prefix(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() > 7 && bytes[6] == b'+' && bytes[..6].iter().all(u8::is_ascii_uppercase)
}

fn subset_tag_from_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut h = u64::from_be_bytes(digest[..8].try_into().unwrap_or([0; 8]));
    let mut tag = String::with_capacity(6);
    for _ in 0..6 {
        tag.push((b'A' + (h % 26) as u8) as char);
        h /= 26;
    }
    tag
}

fn fallback_subset_tag(used: &UsedCodes, widths: &[f32]) -> String {
    let mut hasher = Sha256::new();
    for &(code, len) in &used.codes {
        hasher.update(code.to_be_bytes());
        hasher.update((len as u64).to_be_bytes());
    }
    for &cid in &used.cids {
        hasher.update(cid.to_be_bytes());
    }
    for &w in widths {
        hasher.update(w.to_bits().to_be_bytes());
    }
    let digest = hasher.finalize();
    let mut h = u64::from_be_bytes(digest[..8].try_into().unwrap_or([0; 8]));
    let mut tag = String::with_capacity(6);
    for _ in 0..6 {
        tag.push((b'A' + (h % 26) as u8) as char);
        h /= 26;
    }
    tag
}

fn summary_widths(widths: &[f32]) -> (i64, i64) {
    let max_w = widths.iter().copied().fold(0.0f32, f32::max).round() as i64;
    let mut sum = 0.0f64;
    let mut count = 0usize;
    for &w in widths {
        if w > 0.0 {
            sum += f64::from(w);
            count += 1;
        }
    }
    let avg_w = if count > 0 { (sum / count as f64).round() as i64 } else { 0 };
    (avg_w, max_w)
}

fn entry<'a>(object: &'a Object, key: &str) -> Option<&'a Object> {
    object.as_dict()?.get(key)
}

fn invalid(message: &str) -> Error {
    Error::InvalidPdf(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tu(pairs: &[(u32, &str)]) -> BTreeMap<u32, String> {
        pairs.iter().map(|(c, s)| (*c, (*s).to_string())).collect()
    }

    fn codes(cs: &[u32]) -> BTreeSet<u32> {
        cs.iter().copied().collect()
    }

    #[test]
    fn redaction_only_code_is_scrubbed() {
        // FirstChar 65 ('A'). Code 66 ('B') redacted and not surviving.
        let input = FontScrubInput {
            first_char: 65,
            widths: vec![500.0, 600.0, 700.0], // A=500 B=600 C=700
            missing_width: 0.0,
            to_unicode: tu(&[(65, "A"), (66, "B"), (67, "C")]),
            removed_codes: codes(&[66]),
            surviving_codes: codes(&[65, 67]),
        };
        let out = scrub_font(&input);
        assert_eq!(out.codes_scrubbed, 1);
        // B's width reset to MissingWidth; A,C intact
        assert_eq!(out.widths, vec![500.0, 0.0, 700.0]);
        // B's ToUnicode dropped; A,C kept
        assert_eq!(out.to_unicode, tu(&[(65, "A"), (67, "C")]));
    }

    #[test]
    fn code_removed_but_also_surviving_is_kept() {
        // Same code appears in a redacted run AND a surviving run — must
        // not break the visible occurrence.
        let input = FontScrubInput {
            first_char: 0,
            widths: vec![400.0, 450.0],
            missing_width: 0.0,
            to_unicode: tu(&[(0, "x"), (1, "y")]),
            removed_codes: codes(&[0, 1]),
            surviving_codes: codes(&[1]), // code 1 still used somewhere
        };
        let out = scrub_font(&input);
        assert_eq!(out.codes_scrubbed, 1); // only code 0
        assert_eq!(out.widths, vec![0.0, 450.0]);
        assert_eq!(out.to_unicode, tu(&[(1, "y")]));
    }

    #[test]
    fn untouched_when_nothing_removed() {
        let input = FontScrubInput {
            first_char: 32,
            widths: vec![250.0, 333.0],
            missing_width: 0.0,
            to_unicode: tu(&[(32, " "), (33, "!")]),
            removed_codes: codes(&[]),
            surviving_codes: codes(&[32, 33]),
        };
        let out = scrub_font(&input);
        assert_eq!(out.codes_scrubbed, 0);
        assert_eq!(out.widths, input.widths);
        assert_eq!(out.to_unicode, input.to_unicode);
    }

    #[test]
    fn missing_width_value_is_used_for_reset() {
        let input = FontScrubInput {
            first_char: 10,
            widths: vec![900.0],
            missing_width: 42.0, // non-zero MissingWidth
            to_unicode: tu(&[(10, "Z")]),
            removed_codes: codes(&[10]),
            surviving_codes: codes(&[]),
        };
        let out = scrub_font(&input);
        assert_eq!(out.codes_scrubbed, 1);
        assert_eq!(out.widths, vec![42.0]);
        assert!(out.to_unicode.is_empty());
    }

    #[test]
    fn tounicode_only_code_outside_widths_range_still_scrubbed() {
        // A redaction-only code present only in /ToUnicode (e.g. CID
        // font, no Widths entry for it) must still lose its mapping.
        let input = FontScrubInput {
            first_char: 0,
            widths: vec![300.0],
            missing_width: 0.0,
            to_unicode: tu(&[(0, "a"), (999, "secret")]),
            removed_codes: codes(&[999]),
            surviving_codes: codes(&[0]),
        };
        let out = scrub_font(&input);
        assert_eq!(out.codes_scrubbed, 1);
        assert_eq!(out.widths, vec![300.0]); // code 0 untouched
        assert_eq!(out.to_unicode, tu(&[(0, "a")]));
    }

    #[test]
    fn empty_input_is_empty_result() {
        let input = FontScrubInput {
            first_char: 0,
            widths: vec![],
            missing_width: 0.0,
            to_unicode: BTreeMap::new(),
            removed_codes: BTreeSet::new(),
            surviving_codes: BTreeSet::new(),
        };
        assert_eq!(scrub_font(&input), FontScrubResult::default());
    }

    #[test]
    fn scrubbed_count_dedups_widths_and_tounicode() {
        // Code 5 is redaction-only and appears in BOTH widths range and
        // ToUnicode — counted once.
        let input = FontScrubInput {
            first_char: 5,
            widths: vec![700.0],
            missing_width: 0.0,
            to_unicode: tu(&[(5, "s")]),
            removed_codes: codes(&[5]),
            surviving_codes: codes(&[]),
        };
        let out = scrub_font(&input);
        assert_eq!(out.codes_scrubbed, 1);
    }
}

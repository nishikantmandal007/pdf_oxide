//! Exact glyph removal by source identity.
//!
//! Only the text shows that hold a selected glyph are rewritten. Each run of
//! surviving glyphs is re-anchored with an absolute `Tm` taken from the
//! original execution, split at every `TJ` element so kerning is never lost,
//! and no numeric offset is emitted that could encode the removed width. The
//! line matrix is restored before any later relative line move. A Form whose
//! every use loses glyphs is rewritten in place, so no original survives;
//! otherwise each affected use gets its own copy and the unselected uses keep
//! the original.
//! Writing, serialisation and orphan removal are pdf_oxide's own
//! [`DocumentEditor`] and redaction serializer.

use std::collections::{HashMap, HashSet};

use super::glyphs::{GlyphId, GlyphRecord};
use super::stream::{named_resource, resolve, ContentStream};
use crate::content::{Matrix, Operator, TextElement};
use crate::editor::DocumentEditor;
use crate::object::{Object, ObjectRef};
use crate::redaction::serialize::serialize_operator;
use crate::redaction::text_engine::emit_runs;
use crate::redaction::text_prune::{PrunedRun, TextPruneResult};
use crate::{Error, PdfDocument, Result};

type Dictionary = HashMap<String, Object>;

/// Marked-content properties that can carry the text a span displays.
const ALTERNATE_TEXT: [&str; 3] = ["ActualText", "Alt", "E"];

/// How often each Form is drawn in the document, and how many of those uses lose glyphs.
#[derive(Default)]
pub(super) struct FormUses {
    total: HashMap<ObjectRef, usize>,
    affected: HashMap<ObjectRef, usize>,
    rewritten: HashSet<ObjectRef>,
    /// Objects reachable from annotations, patterns, graphics states, fonts
    /// and shadings: a Form among them is drawn outside page content too.
    elsewhere: HashSet<u32>,
}

impl FormUses {
    /// Count every Form use in a page's content tree, and note every object
    /// its non-XObject resources and the page's annotations can reach.
    pub(super) fn count(&mut self, document: &PdfDocument, page: &Dictionary, stream: &ContentStream) {
        if let Some(annots) = page.get("Annots") {
            self.reach(document, annots);
        }
        self.count_stream(document, stream);
    }

    fn count_stream(&mut self, document: &PdfDocument, stream: &ContentStream) {
        for kind in ["Pattern", "ExtGState", "Font", "Shading"] {
            if let Some(value) = stream.resources.get(kind) {
                self.reach(document, value);
            }
        }
        for form in &stream.forms {
            if let Some(object) = form.object {
                *self.total.entry(object).or_default() += 1;
            }
            self.count_stream(document, &form.stream);
        }
    }

    fn reach(&mut self, document: &PdfDocument, value: &Object) {
        let mut pending = vec![value.clone()];
        while let Some(value) = pending.pop() {
            match value {
                Object::Reference(r) => {
                    if self.elsewhere.insert(r.id) {
                        if let Ok(object) = document.load_object(r) {
                            pending.push(object);
                        }
                    }
                },
                Object::Array(items) => pending.extend(items),
                // Pages and back-links to them lead to every page's own
                // resources, which page content already counts.
                Object::Dictionary(dict) | Object::Stream { dict, .. }
                    if !matches!(dict.get("Type").and_then(Object::as_name), Some("Page" | "Pages")) =>
                {
                    pending.extend(dict.into_iter().filter(|(key, _)| !matches!(key.as_str(), "P" | "Parent")).map(|(_, value)| value));
                },
                _ => {},
            }
        }
    }

    /// Count the uses whose subtree holds a removed glyph.
    pub(super) fn count_affected(&mut self, stream: &ContentStream, removed: &HashSet<GlyphId>) {
        let touched = touched_paths(removed);
        self.affected_under(stream, &mut Vec::new(), &touched);
    }

    fn affected_under(&mut self, stream: &ContentStream, path: &mut Vec<usize>, touched: &HashSet<Vec<usize>>) {
        for form in &stream.forms {
            path.push(form.operator_index);
            if touched.contains(path.as_slice()) {
                if let Some(object) = form.object {
                    *self.affected.entry(object).or_default() += 1;
                }
                self.affected_under(&form.stream, path, touched);
            }
            path.pop();
        }
    }

    /// Whether this use may rewrite the original: every use of it loses
    /// glyphs and no other use has rewritten it yet.
    fn rewrite_in_place(&mut self, object: ObjectRef) -> bool {
        !self.elsewhere.contains(&object.id) && self.affected.get(&object) == self.total.get(&object) && self.rewritten.insert(object)
    }
}

fn touched_paths(removed: &HashSet<GlyphId>) -> HashSet<Vec<usize>> {
    removed.iter().flat_map(|id| (0..=id.path.len()).map(|depth| id.path[..depth].to_vec())).collect()
}

/// Remove `removed` from page `page`, staging every change in `editor`.
pub(super) fn remove_from_page(
    document: &PdfDocument,
    editor: &mut DocumentEditor,
    uses: &mut FormUses,
    page: usize,
    content: &ContentStream,
    glyphs: &[GlyphRecord],
    removed: &HashSet<GlyphId>,
) -> Result<()> {
    let mut removal = Removal::new(document, editor, uses, glyphs, removed);
    let Some((bytes, resources)) = removal.stream(content, &[])? else {
        return Ok(());
    };
    removal.editor.stage_redacted_page_content(page, bytes);
    if let Some(resources) = resources {
        let page_ref = document.get_page_ref(page)?;
        let Object::Dictionary(mut dict) = document.load_object(page_ref)? else {
            return Err(Error::InvalidPdf(format!("page {page} is not a dictionary")));
        };
        dict.insert("Resources".into(), Object::Dictionary(resources));
        removal.editor.stage_object(page_ref.id, Object::Dictionary(dict));
    }
    Ok(())
}

struct Removal<'a> {
    document: &'a PdfDocument,
    editor: &'a mut DocumentEditor,
    uses: &'a mut FormUses,
    removed: &'a HashSet<GlyphId>,
    shows: HashMap<(Vec<usize>, usize), Vec<&'a GlyphRecord>>,
    touched: HashSet<Vec<usize>>,
    hit: HashSet<(Vec<usize>, usize)>,
    names: usize,
}

impl<'a> Removal<'a> {
    fn new(
        document: &'a PdfDocument,
        editor: &'a mut DocumentEditor,
        uses: &'a mut FormUses,
        glyphs: &'a [GlyphRecord],
        removed: &'a HashSet<GlyphId>,
    ) -> Self {
        let mut shows: HashMap<_, Vec<_>> = HashMap::new();
        let mut hit = HashSet::new();
        for glyph in glyphs {
            let key = (glyph.id.path.to_vec(), glyph.id.operator);
            if removed.contains(&glyph.id) {
                hit.insert(key.clone());
            }
            shows.entry(key).or_default().push(glyph);
        }
        Self { document, editor, uses, removed, shows, touched: touched_paths(removed), hit, names: 0 }
    }

    /// The rewritten bytes and, when Forms were copied, the new resources.
    fn stream(&mut self, stream: &ContentStream, path: &[usize]) -> Result<Option<(Vec<u8>, Option<Dictionary>)>> {
        if !self.touched.contains(path) {
            return Ok(None);
        }
        let mut renames = HashMap::new();
        let mut added = Vec::new();
        for form in &stream.forms {
            let child: Vec<usize> = path.iter().copied().chain([form.operator_index]).collect();
            let Some((bytes, resources)) = self.stream(&form.stream, &child)? else {
                continue;
            };
            let reference = form.object
                .ok_or_else(|| Error::Unsupported("glyph removal in a Form that is not an indirect object".into()))?;
            let original = self.document.decrypt_stream_for_copy(self.document.load_object(reference)?, reference)?;
            let Object::Stream { mut dict, .. } = original else {
                return Err(Error::InvalidPdf(format!("Form {} {} R is not a stream", reference.id, reference.gen)));
            };
            for key in ["Filter", "DecodeParms", "Length", "DL"] {
                dict.remove(key);
            }
            if let Some(resources) = resources {
                dict.insert("Resources".into(), Object::Dictionary(resources));
            }
            let cleaned = Object::Stream { dict, data: bytes.into() };
            if self.uses.rewrite_in_place(reference) {
                self.editor.stage_object(reference.id, cleaned);
                continue;
            }
            let copy = self.editor.stage_new_object(cleaned);
            let name = self.fresh_name(&stream.resources)?;
            renames.insert(form.operator_index, name.clone());
            added.push((name, copy));
        }
        let stripped = self.marked_content(stream, path)?;
        let bytes = self.rewrite(stream, path, &renames, &stripped);
        let resources = if added.is_empty() { None } else { Some(self.with_forms(&stream.resources, added)?) };
        Ok(Some((bytes, resources)))
    }

    fn xobjects(&self, resources: &Dictionary) -> Result<Dictionary> {
        match resources.get("XObject") {
            None => Ok(Dictionary::new()),
            Some(value) => match resolve(self.document, value)?.0 {
                Object::Dictionary(dict) => Ok(dict),
                _ => Err(Error::InvalidPdf("/XObject resources must be a dictionary".into())),
            },
        }
    }

    fn fresh_name(&mut self, resources: &Dictionary) -> Result<String> {
        let taken = self.xobjects(resources)?;
        loop {
            self.names += 1;
            let name = format!("MayaForm{}", self.names);
            if !taken.contains_key(&name) {
                return Ok(name);
            }
        }
    }

    fn with_forms(&self, resources: &Dictionary, added: Vec<(String, ObjectRef)>) -> Result<Dictionary> {
        let mut xobjects = self.xobjects(resources)?;
        xobjects.extend(added.into_iter().map(|(name, reference)| (name, Object::Reference(reference))));
        let mut resources = resources.clone();
        resources.insert("XObject".into(), Object::Dictionary(xobjects));
        Ok(resources)
    }

    /// Marked-content spans around removed glyphs lose their alternate text,
    /// which would otherwise still spell out what was removed (§14.9.4).
    fn marked_content(&self, stream: &ContentStream, path: &[usize]) -> Result<HashMap<usize, Object>> {
        let mut open = Vec::new();
        let mut stripped = HashMap::new();
        for (index, spanned) in stream.operators.iter().enumerate() {
            match &spanned.operator {
                Operator::BeginMarkedContent { .. } | Operator::BeginMarkedContentDict { .. } => open.push(index),
                Operator::EndMarkedContent => {
                    open.pop();
                },
                _ => {},
            }
            let child: Vec<usize> = path.iter().copied().chain([index]).collect();
            if !self.hit.contains(&(path.to_vec(), index)) && !self.touched.contains(&child) {
                continue;
            }
            for &start in &open {
                let Operator::BeginMarkedContentDict { properties, .. } = &stream.operators[start].operator else {
                    continue;
                };
                let mut dict = match properties.as_ref() {
                    Object::Dictionary(dict) => dict.clone(),
                    Object::Name(name) => {
                        let (value, _) = named_resource(self.document, &stream.resources, "Properties", name)?;
                        if value.as_dict().is_some_and(|dict| ALTERNATE_TEXT.iter().any(|key| dict.contains_key(*key))) {
                            return Err(Error::Unsupported(format!("alternate text in shared property list /{name}")));
                        }
                        continue;
                    },
                    _ => continue,
                };
                if ALTERNATE_TEXT.iter().any(|key| dict.remove(*key).is_some()) {
                    stripped.insert(start, Object::Dictionary(dict));
                }
            }
        }
        Ok(stripped)
    }

    fn rewrite(&self, stream: &ContentStream, path: &[usize], renames: &HashMap<usize, String>, stripped: &HashMap<usize, Object>) -> Vec<u8> {
        let mut out = Vec::with_capacity(stream.bytes.len());
        // `Tm` is stale after a rewritten show; `line` holds the true `Tlm`
        // after an anchor overwrote it, until the next relative line move.
        let mut stale = false;
        let mut line: Option<Matrix> = None;
        for (index, spanned) in stream.operators.iter().enumerate() {
            let key = (path.to_vec(), index);
            let glyphs = self.shows.get(&key).map(Vec::as_slice).unwrap_or_default();
            let hit = self.hit.contains(&key);
            let mut ops = Vec::new();
            let mut verbatim = true;
            match &spanned.operator {
                Operator::BeginText | Operator::EndText | Operator::Tm { .. } => {
                    (stale, line) = (false, None);
                },
                Operator::Td { .. } | Operator::TD { .. } | Operator::TStar => {
                    restore_line(&mut ops, &mut line);
                    stale = false;
                },
                Operator::Quote { .. } | Operator::DoubleQuote { .. } => {
                    restore_line(&mut ops, &mut line);
                    stale = false;
                    if hit {
                        if let Operator::DoubleQuote { word_space, char_space, .. } = &spanned.operator {
                            ops.push(Operator::Tw { word_space: *word_space });
                            ops.push(Operator::Tc { char_space: *char_space });
                        }
                        ops.push(Operator::TStar);
                        verbatim = false;
                    }
                },
                Operator::Tj { .. } | Operator::TJ { .. } if !hit && stale => {
                    if let Some(first) = glyphs.first() {
                        let m = first.text_matrix;
                        ops.push(Operator::Tm { a: m.a, b: m.b, c: m.c, d: m.d, e: m.e, f: m.f });
                        // The anchor already includes any offsets before the first glyph.
                        if let Operator::TJ { array } = &spanned.operator {
                            ops.push(Operator::TJ { array: array[first.id.string..].to_vec() });
                            verbatim = false;
                        }
                        line = Some(first.line_matrix);
                        stale = false;
                    }
                },
                Operator::Tj { .. } | Operator::TJ { .. } if hit => verbatim = false,
                Operator::Do { .. } if renames.contains_key(&index) => {
                    ops.push(Operator::Do { name: renames[&index].clone() });
                    verbatim = false;
                },
                Operator::BeginMarkedContentDict { tag, .. } if stripped.contains_key(&index) => {
                    ops.push(Operator::BeginMarkedContentDict { tag: tag.clone(), properties: Box::new(stripped[&index].clone()) });
                    verbatim = false;
                },
                _ => {},
            }
            if hit {
                let runs = self.runs(&spanned.operator, glyphs);
                if let Some(first) = glyphs.iter().find(|glyph| !self.removed.contains(&glyph.id)) {
                    line = Some(first.line_matrix);
                }
                emit_runs(&mut ops, &runs);
                stale = true;
            }
            for op in &ops {
                serialize_operator(&mut out, op);
            }
            if verbatim {
                out.extend_from_slice(&stream.bytes[spanned.range.clone()]);
                out.push(b'\n');
            }
        }
        out
    }

    /// Maximal runs of surviving glyphs that are contiguous in one string.
    fn runs(&self, operator: &Operator, glyphs: &[&GlyphRecord]) -> TextPruneResult {
        let mut result = TextPruneResult::default();
        let mut previous: Option<&GlyphId> = None;
        for glyph in glyphs {
            let id = &glyph.id;
            if self.removed.contains(id) {
                result.glyphs_removed += 1;
                previous = None;
                continue;
            }
            let bytes = &shown(operator, id.string)[id.offset..id.offset + id.len];
            let joins = previous.is_some_and(|p| p.string == id.string && p.offset + p.len == id.offset);
            match result.runs.last_mut() {
                Some(run) if joins => run.bytes.extend_from_slice(bytes),
                _ => {
                    let m = glyph.text_matrix;
                    result.runs.push(PrunedRun { anchor: [m.a, m.b, m.c, m.d, m.e, m.f], bytes: bytes.to_vec() });
                },
            }
            previous = Some(id);
        }
        result
    }
}

fn restore_line(ops: &mut Vec<Operator>, line: &mut Option<Matrix>) {
    if let Some(m) = line.take() {
        ops.push(Operator::Tm { a: m.a, b: m.b, c: m.c, d: m.d, e: m.e, f: m.f });
    }
}

/// The string a glyph id's `string` index names within a show operator.
fn shown(operator: &Operator, element: usize) -> &[u8] {
    match operator {
        Operator::Tj { text } | Operator::Quote { text } | Operator::DoubleQuote { text, .. } => text,
        Operator::TJ { array } => match array.get(element) {
            Some(TextElement::String(text)) => text,
            _ => &[],
        },
        _ => &[],
    }
}

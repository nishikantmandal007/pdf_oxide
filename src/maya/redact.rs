//! Exact glyph removal by source identity.
//!
//! Only text shows that lose glyphs (plus the minimal absolute anchor a
//! following desynchronised show strictly needs) are rewritten; untouched
//! shows, including kerned `TJ` arrays, stay byte-identical where text state
//! allows. Empty `BT..ET` blocks, dead text-state/colour operators, and
//! empty `BDC`/`BMC..EMC` or `q..Q` shells left by removal are dropped while
//! preserving `q/Q` balance and any graphics-state effects that leak outside.
//!
//! Nested surfaces — Form XObjects, Tiling Patterns (`PatternType 1`),
//! soft-mask transparency groups (`ExtGState /SMask /G`), Type 3 `/CharProcs`,
//! and annotation `/AP` streams — all walk and rewrite through the same
//! copy-on-write path.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::glyphs::{GlyphId, GlyphRecord};
use super::stream::{named_resource, resolve, ContentStream, FormInvocation, SurfaceKind};
use crate::content::{Matrix, Operator, TextElement};
use crate::editor::DocumentEditor;
use crate::object::{Object, ObjectRef};
use crate::redaction::serialize::serialize_operator;
use crate::{Error, PdfDocument, Result};

type Dictionary = HashMap<String, Object>;

/// Marked-content properties that can carry the text a span displays.
const ALTERNATE_TEXT: [&str; 3] = ["ActualText", "Alt", "E"];

/// How often each nested stream object is drawn in the document, and how many
/// of those uses lose glyphs.
#[derive(Default)]
pub(super) struct FormUses {
    total: HashMap<ObjectRef, usize>,
    affected: HashMap<ObjectRef, usize>,
    rewritten: HashSet<ObjectRef>,
    pub(super) form_copies: Vec<(usize, ObjectRef, ObjectRef)>,
    /// Objects reachable from non-walked structures (shadings, non-AP
    /// annotation entries, etc.): a stream among them is referenced outside
    /// our walked execution sites and must be copied rather than rewritten in place.
    elsewhere: HashSet<u32>,
}

impl FormUses {
    /// Count every nested surface invocation in a page's content tree, and
    /// note every object reachable from non-walked resources and annotation entries.
    pub(super) fn count(&mut self, document: &PdfDocument, page: &Dictionary, stream: &ContentStream) {
        if let Some(annots) = page.get("Annots") {
            self.reach_annots(document, annots);
        }
        self.count_stream(document, stream);
    }

    fn count_stream(&mut self, document: &PdfDocument, stream: &ContentStream) {
        if let Some(shading) = stream.resources.get("Shading") {
            self.reach(document, shading);
        }
        if let Some(patterns) = stream.resources.get("Pattern") {
            if let Ok((Object::Dictionary(dict), _)) = resolve(document, patterns) {
                for val in dict.values() {
                    if let Ok((resolved @ Object::Dictionary(_), _)) = resolve(document, val) {
                        // PatternType 2 (Shading pattern) is not walked as a content stream.
                        self.reach(document, &resolved);
                    }
                }
            }
        }
        if let Some(states) = stream.resources.get("ExtGState") {
            if let Ok((Object::Dictionary(dict), _)) = resolve(document, states) {
                for val in dict.values() {
                    if let Ok((Object::Dictionary(gs), _)) = resolve(document, val) {
                        for (k, v) in gs {
                            if k == "SMask" {
                                if let Ok((Object::Dictionary(sm), _)) = resolve(document, &v) {
                                    for (sk, sv) in sm {
                                        if sk != "G" {
                                            self.reach(document, &sv);
                                        }
                                    }
                                }
                            } else if k != "Font" {
                                self.reach(document, &v);
                            }
                        }
                    }
                }
            }
        }
        if let Some(fonts) = stream.resources.get("Font") {
            if let Ok((Object::Dictionary(dict), _)) = resolve(document, fonts) {
                for val in dict.values() {
                    if let Ok((Object::Dictionary(font), _)) = resolve(document, val) {
                        for (k, v) in font {
                            if k != "CharProcs" {
                                self.reach(document, &v);
                            }
                        }
                    }
                }
            }
        }
        for form in &stream.forms {
            if let Some(object) = form.object {
                *self.total.entry(object).or_default() += 1;
            }
            self.count_stream(document, &form.stream);
        }
    }

    fn reach_annots(&mut self, document: &PdfDocument, annots: &Object) {
        let Ok((Object::Array(items), _)) = resolve(document, annots) else { return };
        for item in items {
            let Ok((Object::Dictionary(dict), _)) = resolve(document, &item) else { continue };
            for (key, value) in dict {
                if !matches!(key.as_str(), "AP" | "P" | "Parent") {
                    self.reach(document, &value);
                }
            }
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
                Object::Dictionary(dict) | Object::Stream { dict, .. }
                    if !matches!(dict.get("Type").and_then(Object::as_name), Some("Page" | "Pages")) =>
                {
                    pending.extend(
                        dict.into_iter()
                            .filter(|(key, _)| !matches!(key.as_str(), "P" | "Parent"))
                            .map(|(_, value)| value),
                    );
                },
                _ => {},
            }
        }
    }

    /// Count the uses whose subtree holds a removed glyph.
    pub(super) fn count_affected(&mut self, stream: &ContentStream, removed: &HashSet<GlyphId>) {
        let touched = touched_paths(removed);
        self.affected_under(stream, &mut Vec::new(), &touched, removed);
    }

    fn affected_under(
        &mut self,
        stream: &ContentStream,
        path: &mut Vec<usize>,
        touched: &HashSet<Vec<usize>>,
        removed: &HashSet<GlyphId>,
    ) {
        for form in &stream.forms {
            if outer_glyph_removed(path, form, removed) {
                continue;
            }
            form.push_path(path);
            if touched.contains(path.as_slice()) {
                if let Some(object) = form.object {
                    *self.affected.entry(object).or_default() += 1;
                }
                self.affected_under(&form.stream, path, touched, removed);
            }
            form.pop_path(path);
        }
    }

    /// Whether this use may rewrite the original: every use of it loses
    /// glyphs and no other use has rewritten it yet.
    fn rewrite_in_place(&mut self, object: ObjectRef) -> bool {
        !self.elsewhere.contains(&object.id)
            && self.affected.get(&object) == self.total.get(&object)
            && self.rewritten.insert(object)
    }
}

fn outer_glyph_removed(path: &[usize], inv: &FormInvocation, removed: &HashSet<GlyphId>) -> bool {
    let SurfaceKind::CharProc { string, offset, .. } = inv.kind else {
        return false;
    };
    removed.iter().any(|id| {
        id.path.as_ref() == path
            && id.operator == inv.operator_index
            && id.string == string
            && id.offset == offset
    })
}

pub(super) fn touched_paths(removed: &HashSet<GlyphId>) -> HashSet<Vec<usize>> {
    removed
        .iter()
        .flat_map(|id| (0..=id.path.len()).map(|depth| id.path[..depth].to_vec()))
        .collect()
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
    mut emissions: BTreeMap<Vec<usize>, super::replace::StreamEmission>,
) -> Result<()> {
    let mut appended = emissions.remove(&[][..]);
    if let Some(layer) = &mut appended {
        if !layer.anchors.is_empty() {
            emissions.entry(Vec::new()).or_default().anchors = std::mem::take(&mut layer.anchors);
        }
    }
    let mut removal = Removal::new(document, editor, uses, page, glyphs, removed, emissions);
    let Some(mut result) = removal.stream(content, &[])? else {
        return Ok(());
    };
    if !removal.emissions.is_empty() {
        return Err(Error::InvalidOperation("replacement Form was not rewritten".into()));
    }
    let annot_updates = std::mem::take(&mut removal.annot_updates);
    let page_ref = document.get_page_ref(page)?;
    let mut page_dict: Option<Dictionary> = None;

    if let Some(appended) = appended {
        let resources = result.resources.get_or_insert_with(|| content.resources.clone());
        if !appended.fonts.is_empty() {
            let mut fonts = removal.category_dict(resources, "Font")?;
            for (name, reference) in appended.fonts {
                fonts.insert(name, Object::Reference(reference));
            }
            resources.insert("Font".into(), Object::Dictionary(fonts));
        }
        let mut bytes = Vec::new();
        serialize_operator(&mut bytes, &Operator::SaveState);
        bytes.append(&mut result.bytes);
        bytes.push(b'\n');
        let mut depth = 1;
        for spanned in &content.operators {
            match spanned.operator {
                Operator::SaveState => depth += 1,
                Operator::RestoreState => depth -= 1,
                _ => {},
            }
        }
        for _ in 0..depth {
            serialize_operator(&mut bytes, &Operator::RestoreState);
        }
        bytes.extend(appended.bytes);
        removal.editor.stage_redacted_page_content(page, bytes);
    } else if result.content_changed {
        removal.editor.stage_redacted_page_content(page, result.bytes);
    }
    if let Some(resources) = result.resources {
        let Object::Dictionary(mut dict) = document.load_object(page_ref)? else {
            return Err(Error::InvalidPdf(format!("page {page} is not a dictionary")));
        };
        dict.insert("Resources".into(), Object::Dictionary(resources));
        page_dict = Some(dict);
    }
    if !annot_updates.is_empty() {
        apply_annotation_updates(document, removal.editor, page_ref, &mut page_dict, annot_updates)?;
    }
    if let Some(dict) = page_dict {
        removal.editor.stage_object(page_ref.id, Object::Dictionary(dict));
    }
    Ok(())
}

struct AnnotUpdate {
    annot_index: usize,
    annot_object: Option<ObjectRef>,
    ap_path: Vec<String>,
    new_stream: ObjectRef,
}

fn ensure_page_dict<'a>(
    document: &PdfDocument,
    page_ref: ObjectRef,
    page_dict: &'a mut Option<Dictionary>,
) -> Result<&'a mut Dictionary> {
    if page_dict.is_none() {
        let Object::Dictionary(d) = document.load_object(page_ref)? else {
            return Err(Error::InvalidPdf("page is not a dictionary".into()));
        };
        *page_dict = Some(d);
    }
    Ok(page_dict.as_mut().unwrap())
}

fn apply_annotation_updates(
    document: &PdfDocument,
    editor: &mut DocumentEditor,
    page_ref: ObjectRef,
    page_dict: &mut Option<Dictionary>,
    updates: Vec<AnnotUpdate>,
) -> Result<()> {
    let mut by_annot: HashMap<(usize, Option<ObjectRef>), Vec<(Vec<String>, ObjectRef)>> = HashMap::new();
    for u in updates {
        by_annot
            .entry((u.annot_index, u.annot_object))
            .or_default()
            .push((u.ap_path, u.new_stream));
    }

    let mut direct_updates: Vec<(usize, Dictionary)> = Vec::new();
    for ((annot_index, annot_object), entries) in by_annot {
        let mut annot_dict = if let Some(r) = annot_object {
            match document.load_object(r)? {
                Object::Dictionary(d) => d,
                _ => return Err(Error::InvalidPdf("annotation is not a dictionary".into())),
            }
        } else {
            let pdict = ensure_page_dict(document, page_ref, page_dict)?;
            let annots_obj = pdict
                .get("Annots")
                .ok_or_else(|| Error::InvalidPdf("page has no /Annots".into()))?;
            let (Object::Array(arr), _) = resolve(document, annots_obj)? else {
                return Err(Error::InvalidPdf("/Annots is not an array".into()));
            };
            let item = arr
                .get(annot_index)
                .ok_or_else(|| Error::InvalidPdf("annotation index out of range".into()))?;
            match resolve(document, item)?.0 {
                Object::Dictionary(d) => d,
                _ => return Err(Error::InvalidPdf("annotation is not a dictionary".into())),
            }
        };

        let mut ap_dict = match annot_dict.get("AP") {
            Some(ap) => match resolve(document, ap)?.0 {
                Object::Dictionary(d) => d,
                _ => Dictionary::new(),
            },
            None => Dictionary::new(),
        };
        for (ap_path, new_stream) in entries {
            match ap_path.as_slice() {
                [key] => {
                    ap_dict.insert(key.clone(), Object::Reference(new_stream));
                },
                [key, state] => {
                    let mut sub = match ap_dict.get(key) {
                        Some(v) => match resolve(document, v)?.0 {
                            Object::Dictionary(d) => d,
                            _ => Dictionary::new(),
                        },
                        None => Dictionary::new(),
                    };
                    sub.insert(state.clone(), Object::Reference(new_stream));
                    ap_dict.insert(key.clone(), Object::Dictionary(sub));
                },
                _ => {},
            }
        }
        annot_dict.insert("AP".into(), Object::Dictionary(ap_dict));

        if let Some(r) = annot_object {
            editor.stage_object(r.id, Object::Dictionary(annot_dict));
        } else {
            direct_updates.push((annot_index, annot_dict));
        }
    }

    if !direct_updates.is_empty() {
        let pdict = ensure_page_dict(document, page_ref, page_dict)?;
        let annots_obj = pdict
            .get("Annots")
            .ok_or_else(|| Error::InvalidPdf("page has no /Annots".into()))?
            .clone();
        let (Object::Array(mut arr), arr_ref) = resolve(document, &annots_obj)? else {
            return Err(Error::InvalidPdf("/Annots is not an array".into()));
        };
        for (idx, dict) in direct_updates {
            if let Some(slot) = arr.get_mut(idx) {
                *slot = Object::Dictionary(dict);
            }
        }
        if let Some(r) = arr_ref {
            editor.stage_object(r.id, Object::Array(arr));
        } else {
            pdict.insert("Annots".into(), Object::Array(arr));
        }
    }
    Ok(())
}

struct StreamOutput {
    bytes: Vec<u8>,
    resources: Option<Dictionary>,
    entry_live: StateLive,
    has_survivors: bool,
    content_changed: bool,
}

#[derive(Clone)]
struct CharProcOverride {
    new_font_name: String,
    restore_font_name: String,
}

struct StreamRenames {
    do_names: HashMap<usize, String>,
    pattern_names: HashMap<usize, String>,
    gs_names: HashMap<usize, String>,
    charproc_overrides: HashMap<usize, HashMap<(usize, usize), CharProcOverride>>,
    child_entry_live: HashMap<usize, StateLive>,
    child_has_survivors: HashMap<usize, bool>,
}

impl StreamRenames {
    fn new() -> Self {
        Self {
            do_names: HashMap::new(),
            pattern_names: HashMap::new(),
            gs_names: HashMap::new(),
            charproc_overrides: HashMap::new(),
            child_entry_live: HashMap::new(),
            child_has_survivors: HashMap::new(),
        }
    }

    fn has_op_renames(&self) -> bool {
        !self.do_names.is_empty()
            || !self.pattern_names.is_empty()
            || !self.gs_names.is_empty()
            || !self.charproc_overrides.is_empty()
    }
}

struct Removal<'a> {
    document: &'a PdfDocument,
    editor: &'a mut DocumentEditor,
    uses: &'a mut FormUses,
    removed: &'a HashSet<GlyphId>,
    page: usize,
    shows: HashMap<(Vec<usize>, usize), Vec<&'a GlyphRecord>>,
    touched: HashSet<Vec<usize>>,
    hit: HashSet<(Vec<usize>, usize)>,
    names: usize,
    annot_updates: Vec<AnnotUpdate>,
    emissions: BTreeMap<Vec<usize>, super::replace::StreamEmission>,
}

#[derive(Clone, Copy, Default)]
struct StateLive {
    font: bool,
    char_space: bool,
    word_space: bool,
    horiz_scale: bool,
    leading: bool,
    rise: bool,
    render_mode: bool,
    fill_color: bool,
    fill_space: bool,
    stroke_color: bool,
    stroke_space: bool,
}

impl StateLive {
    fn include(&mut self, other: Self) {
        self.font |= other.font;
        self.char_space |= other.char_space;
        self.word_space |= other.word_space;
        self.horiz_scale |= other.horiz_scale;
        self.leading |= other.leading;
        self.rise |= other.rise;
        self.render_mode |= other.render_mode;
        self.fill_color |= other.fill_color;
        self.fill_space |= other.fill_space;
        self.stroke_color |= other.stroke_color;
        self.stroke_space |= other.stroke_space;
    }

    fn mark_glyph_used(&mut self) {
        self.font = true;
        self.horiz_scale = true;
        self.rise = true;
        self.render_mode = true;
        self.fill_color = true;
        self.fill_space = true;
        self.stroke_color = true;
        self.stroke_space = true;
    }
}

#[derive(Clone)]
enum OpAction {
    Verbatim,
    Drop,
    AnchorVerbatim(Matrix),
    Emit(Vec<Operator>),
}

struct RewrittenShow {
    ops: Vec<Operator>,
    last_anchor: Option<Matrix>,
    reaches_end: bool,
    /// Per emitted `Tj`/`TJ`, whether each glyph advances within the operator
    /// (plus whether the last emitted glyph is single-byte space 0x20).
    uses_tc: bool,
    uses_tw: bool,
    ends_with_space: bool,
    has_glyphs: bool,
}

impl<'a> Removal<'a> {
    fn new(
        document: &'a PdfDocument,
        editor: &'a mut DocumentEditor,
        uses: &'a mut FormUses,
        page: usize,
        glyphs: &'a [GlyphRecord],
        removed: &'a HashSet<GlyphId>,
        emissions: BTreeMap<Vec<usize>, super::replace::StreamEmission>,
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
        Self {
            document,
            editor,
            uses,
            page,
            removed,
            shows,
            touched: touched_paths(removed),
            hit,
            names: 0,
            annot_updates: Vec::new(),
            emissions,
        }
    }

    /// Rewrite this stream and any touched nested surfaces beneath it.
    fn stream(&mut self, stream: &ContentStream, path: &[usize]) -> Result<Option<StreamOutput>> {
        if !self.touched.contains(path) {
            return Ok(None);
        }
        let mut renames = StreamRenames::new();
        let mut added: HashMap<&'static str, Vec<(String, ObjectRef)>> = HashMap::new();
        let mut emission = self.emissions.remove(path).unwrap_or_default();
        if !emission.fonts.is_empty() {
            added.insert("Font", std::mem::take(&mut emission.fonts).into_iter().collect());
        }
        let mut fallback_font_names: HashMap<Option<ObjectRef>, String> = HashMap::new();

        for inv in &stream.forms {
            if outer_glyph_removed(path, inv, self.removed) {
                continue;
            }
            let child = inv.child_path(path);
            let Some(child_out) = self.stream(&inv.stream, &child)? else {
                continue;
            };
            if matches!(inv.kind, SurfaceKind::Form) {
                renames.child_entry_live.insert(inv.operator_index, child_out.entry_live);
            }
            if matches!(inv.kind, SurfaceKind::Pattern { .. } | SurfaceKind::SoftMask { .. }) {
                renames.child_has_survivors.insert(inv.operator_index, child_out.has_survivors);
            }

            let reference = inv.object.ok_or_else(|| {
                Error::Unsupported("glyph removal in a nested surface that is not an indirect object".into())
            })?;
            let original = self
                .document
                .decrypt_stream_for_copy(self.document.load_object(reference)?, reference)?;
            let Object::Stream { mut dict, .. } = original else {
                return Err(Error::InvalidPdf(format!(
                    "Surface {} {} R is not a stream",
                    reference.id, reference.gen
                )));
            };
            for key in ["Filter", "DecodeParms", "Length", "DL"] {
                dict.remove(key);
            }
            if let Some(resources) = child_out.resources {
                dict.insert("Resources".into(), Object::Dictionary(resources));
            }
            let cleaned = Object::Stream { dict, data: child_out.bytes.into() };

            if self.uses.rewrite_in_place(reference) {
                self.editor.stage_object(reference.id, cleaned);
                self.uses.form_copies.push((self.page, reference, reference));
                continue;
            }

            let copy = self.editor.stage_new_object(cleaned);
            self.uses.form_copies.push((self.page, reference, copy));

            match &inv.kind {
                SurfaceKind::Form => {
                    let name = self.fresh_name(&stream.resources, "XObject", "MayaForm", &added)?;
                    renames.do_names.insert(inv.operator_index, name.clone());
                    added.entry("XObject").or_default().push((name, copy));
                },
                SurfaceKind::Pattern { .. } => {
                    let name = self.fresh_name(&stream.resources, "Pattern", "MayaPat", &added)?;
                    renames.pattern_names.insert(inv.operator_index, name.clone());
                    added.entry("Pattern").or_default().push((name, copy));
                },
                SurfaceKind::SoftMask { gs_name } => {
                    let (gs_val, _) = named_resource(self.document, &stream.resources, "ExtGState", gs_name)?;
                    let Object::Dictionary(mut gs_dict) = gs_val else {
                        return Err(Error::InvalidPdf(format!("ExtGState /{gs_name} is not a dictionary")));
                    };
                    let smask_entry = gs_dict
                        .get("SMask")
                        .ok_or_else(|| Error::InvalidPdf(format!("ExtGState /{gs_name} has no /SMask")))?;
                    let Object::Dictionary(mut smask_dict) = resolve(self.document, smask_entry)?.0 else {
                        return Err(Error::InvalidPdf(format!("ExtGState /{gs_name} /SMask is not a dictionary")));
                    };
                    smask_dict.insert("G".into(), Object::Reference(copy));
                    let new_smask = self.editor.stage_new_object(Object::Dictionary(smask_dict));
                    gs_dict.insert("SMask".into(), Object::Reference(new_smask));
                    let new_gs = self.editor.stage_new_object(Object::Dictionary(gs_dict));
                    let name = self.fresh_name(&stream.resources, "ExtGState", "MayaGS", &added)?;
                    renames.gs_names.insert(inv.operator_index, name.clone());
                    added.entry("ExtGState").or_default().push((name, new_gs));
                },
                SurfaceKind::CharProc {
                    string,
                    offset,
                    font_object,
                    font_resource,
                    glyph_name,
                    ..
                } => {
                    let mut font_dict = if let Some(fref) = font_object {
                        match self.document.load_object(*fref)? {
                            Object::Dictionary(d) => d,
                            _ => return Err(Error::InvalidPdf("Type 3 font is not a dictionary".into())),
                        }
                    } else if let Some(fname) = font_resource {
                        match named_resource(self.document, &stream.resources, "Font", fname)?.0 {
                            Object::Dictionary(d) => d,
                            _ => return Err(Error::InvalidPdf("Type 3 font is not a dictionary".into())),
                        }
                    } else {
                        return Err(Error::Unsupported("direct ExtGState Type 3 font copy".into()));
                    };
                    let cp_obj = font_dict
                        .get("CharProcs")
                        .ok_or_else(|| Error::InvalidPdf("Type 3 font has no /CharProcs".into()))?;
                    let Object::Dictionary(mut cp_dict) = resolve(self.document, cp_obj)?.0 else {
                        return Err(Error::InvalidPdf("Type 3 /CharProcs is not a dictionary".into()));
                    };
                    cp_dict.insert(glyph_name.clone(), Object::Reference(copy));
                    font_dict.insert("CharProcs".into(), Object::Dictionary(cp_dict));
                    let new_font = self.editor.stage_new_object(Object::Dictionary(font_dict));
                    let new_name = self.fresh_name(&stream.resources, "Font", "MayaFont", &added)?;
                    added.entry("Font").or_default().push((new_name.clone(), new_font));

                    let restore_name = if let Some(fname) = font_resource {
                        fname.clone()
                    } else if let Some(existing) = fallback_font_names.get(font_object) {
                        existing.clone()
                    } else {
                        let fref = font_object.ok_or_else(|| {
                            Error::Unsupported("cannot restore direct ExtGState Type 3 font".into())
                        })?;
                        let rname = self.fresh_name(&stream.resources, "Font", "MayaOrigFont", &added)?;
                        added.entry("Font").or_default().push((rname.clone(), fref));
                        fallback_font_names.insert(*font_object, rname.clone());
                        rname
                    };

                    renames
                        .charproc_overrides
                        .entry(inv.operator_index)
                        .or_default()
                        .insert((*string, *offset), CharProcOverride { new_font_name: new_name, restore_font_name: restore_name });
                },
                SurfaceKind::Annotation {
                    annot_index,
                    annot_object,
                    ap_path,
                } => {
                    self.annot_updates.push(AnnotUpdate {
                        annot_index: *annot_index,
                        annot_object: *annot_object,
                        ap_path: ap_path.clone(),
                        new_stream: copy,
                    });
                },
            }
        }

        // Fill in entry liveness and survivor flags for untouched child surfaces.
        for inv in &stream.forms {
            if matches!(inv.kind, SurfaceKind::Form) && !renames.child_entry_live.contains_key(&inv.operator_index) {
                let child = inv.child_path(path);
                let live = self.untouched_entry_live(&inv.stream, &child);
                renames.child_entry_live.insert(inv.operator_index, live);
            }
            if matches!(inv.kind, SurfaceKind::Pattern { .. } | SurfaceKind::SoftMask { .. })
                && !renames.child_has_survivors.contains_key(&inv.operator_index)
            {
                let child = inv.child_path(path);
                renames.child_has_survivors.insert(inv.operator_index, self.stream_has_survivors(&inv.stream, &child));
            }
        }

        let stripped = self.marked_content(stream, path)?;
        let direct_hit = (0..stream.operators.len()).any(|i| self.hit.contains(&(path.to_vec(), i)));
        let content_changed = direct_hit || renames.has_op_renames() || !stripped.is_empty();
        let (bytes, entry_live, has_survivors) = if content_changed {
            self.rewrite(stream, path, &renames, &stripped, &emission)
        } else {
            let live = self.untouched_entry_live(stream, path);
            let surv = self.stream_has_survivors(stream, path);
            (stream.bytes.clone(), live, surv)
        };
        let resources = if added.is_empty() {
            None
        } else {
            Some(self.with_added_resources(&stream.resources, added)?)
        };
        Ok(Some(StreamOutput {
            bytes,
            resources,
            entry_live,
            has_survivors,
            content_changed,
        }))
    }

    fn category_dict(&self, resources: &Dictionary, category: &str) -> Result<Dictionary> {
        match resources.get(category) {
            None => Ok(Dictionary::new()),
            Some(value) => match resolve(self.document, value)?.0 {
                Object::Dictionary(dict) => Ok(dict),
                _ => Err(Error::InvalidPdf(format!("/{category} resources must be a dictionary"))),
            },
        }
    }

    fn fresh_name(
        &mut self,
        resources: &Dictionary,
        category: &str,
        prefix: &str,
        added: &HashMap<&'static str, Vec<(String, ObjectRef)>>,
    ) -> Result<String> {
        let taken = self.category_dict(resources, category)?;
        let pending = added.get(category).map(Vec::as_slice).unwrap_or_default();
        loop {
            self.names += 1;
            let name = format!("{prefix}{}", self.names);
            if !taken.contains_key(&name) && !pending.iter().any(|(n, _)| n == &name) {
                return Ok(name);
            }
        }
    }

    fn with_added_resources(
        &self,
        resources: &Dictionary,
        added: HashMap<&'static str, Vec<(String, ObjectRef)>>,
    ) -> Result<Dictionary> {
        let mut resources = resources.clone();
        for (category, entries) in added {
            let mut dict = self.category_dict(&resources, category)?;
            dict.extend(entries.into_iter().map(|(name, r)| (name, Object::Reference(r))));
            resources.insert(category.into(), Object::Dictionary(dict));
        }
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
                        if value
                            .as_dict()
                            .is_some_and(|dict| ALTERNATE_TEXT.iter().any(|key| dict.contains_key(*key)))
                        {
                            return Err(Error::Unsupported(format!(
                                "alternate text in shared property list /{name}"
                            )));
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

    fn stream_has_survivors(&self, stream: &ContentStream, path: &[usize]) -> bool {
        for index in 0..stream.operators.len() {
            if let Some(glyphs) = self.shows.get(&(path.to_vec(), index)) {
                if glyphs.iter().any(|g| !self.removed.contains(&g.id)) {
                    return true;
                }
            }
        }
        for inv in &stream.forms {
            if outer_glyph_removed(path, inv, self.removed) {
                continue;
            }
            let child = inv.child_path(path);
            if self.stream_has_survivors(&inv.stream, &child) {
                return true;
            }
        }
        false
    }

    fn untouched_entry_live(&self, stream: &ContentStream, path: &[usize]) -> StateLive {
        let mut actions = vec![OpAction::Verbatim; stream.operators.len()];
        let mut touched_op = vec![false; stream.operators.len()];
        let mut renames = StreamRenames::new();
        for inv in &stream.forms {
            if matches!(inv.kind, SurfaceKind::Form) {
                let child = inv.child_path(path);
                let live = self.untouched_entry_live(&inv.stream, &child);
                renames.child_entry_live.insert(inv.operator_index, live);
            } else if matches!(inv.kind, SurfaceKind::Pattern { .. } | SurfaceKind::SoftMask { .. }) {
                let child = inv.child_path(path);
                renames
                    .child_has_survivors
                    .insert(inv.operator_index, self.stream_has_survivors(&inv.stream, &child));
            }
        }
        let rewritten_meta = HashMap::new();
        let (_, live) = self.backward_liveness(
            stream,
            path,
            &mut actions,
            &mut touched_op,
            &renames,
            &rewritten_meta,
            false,
        );
        live
    }

    fn rewrite(
        &self,
        stream: &ContentStream,
        path: &[usize],
        renames: &StreamRenames,
        stripped: &HashMap<usize, Object>,
        emission: &super::replace::StreamEmission,
    ) -> (Vec<u8>, StateLive, bool) {
        let n = stream.operators.len();
        let mut actions = vec![OpAction::Verbatim; n];
        let mut touched_op = vec![false; n];
        let mut rewritten_meta: HashMap<usize, RewrittenShow> = HashMap::new();

        // Apply surface renames and alternate-text stripping.
        for (index, spanned) in stream.operators.iter().enumerate() {
            if let Some(name) = renames.do_names.get(&index) {
                actions[index] = OpAction::Emit(vec![Operator::Do { name: name.clone() }]);
            } else if let Some(name) = renames.pattern_names.get(&index) {
                match &spanned.operator {
                    Operator::SetFillColorN { components, .. } => {
                        actions[index] = OpAction::Emit(vec![Operator::SetFillColorN {
                            components: components.clone(),
                            name: Some(Box::new(name.clone())),
                        }]);
                    },
                    Operator::SetStrokeColorN { components, .. } => {
                        actions[index] = OpAction::Emit(vec![Operator::SetStrokeColorN {
                            components: components.clone(),
                            name: Some(Box::new(name.clone())),
                        }]);
                    },
                    _ => {},
                }
            } else if let Some(name) = renames.gs_names.get(&index) {
                actions[index] = OpAction::Emit(vec![Operator::SetExtGState { dict_name: name.clone() }]);
            } else if let Some(props) = stripped.get(&index) {
                if let Operator::BeginMarkedContentDict { tag, .. } = &spanned.operator {
                    actions[index] = OpAction::Emit(vec![Operator::BeginMarkedContentDict {
                        tag: tag.clone(),
                        properties: Box::new(props.clone()),
                    }]);
                }
            }
        }

        // Step 1: Plan each affected BT..ET block with minimal re-anchoring.
        let mut bt_start: Option<usize> = None;
        for (index, spanned) in stream.operators.iter().enumerate() {
            match spanned.operator {
                Operator::BeginText => bt_start = Some(index),
                Operator::EndText => {
                    if let Some(begin) = bt_start.take() {
                        self.plan_text_block(
                            stream,
                            path,
                            begin,
                            index,
                            renames,
                            &mut actions,
                            &mut touched_op,
                            &mut rewritten_meta,
                        );
                    }
                },
                _ => {},
            }
        }

        // Step 2: Unified backward text-state and colour liveness pass.
        let (mut prepend_state, entry_live) = self.backward_liveness(
            stream,
            path,
            &mut actions,
            &mut touched_op,
            renames,
            &rewritten_meta,
            true,
        );

        // Step 3: Drop empty BDC/BMC..EMC wrappers and empty q..Q shells.
        self.prune_empty_shells(stream, renames, &mut actions, &mut prepend_state, &mut touched_op, &emission.insertions);

        // Step 4: Serialize final stream bytes.
        let mut out = Vec::with_capacity(stream.bytes.len());
        let mut has_survivors = false;
        let mut translation = None;
        for (index, spanned) in stream.operators.iter().enumerate() {
            match spanned.operator {
                Operator::BeginText => translation = None,
                Operator::Tm { .. } => translation = emission.anchors.get(&index).copied(),
                _ => {},
            }
            let write = |out: &mut Vec<u8>, op: &Operator| {
                if let (Some([dx, dy]), Operator::Tm { a, b, c, d, e, f }) = (translation, op) {
                    serialize_operator(out, &Operator::Tm { a: *a, b: *b, c: *c, d: *d, e: e + dx, f: f + dy });
                } else {
                    serialize_operator(out, op);
                }
            };
            for op in &prepend_state[index] {
                serialize_operator(&mut out, op);
            }
            match &actions[index] {
                OpAction::Drop => {},
                OpAction::Verbatim => {
                    if is_text_show(&spanned.operator) {
                        if let Some(glyphs) = self.shows.get(&(path.to_vec(), index)) {
                            if glyphs.iter().any(|g| !self.removed.contains(&g.id)) {
                                has_survivors = true;
                            }
                        }
                    }
                    if translation.is_some() && matches!(spanned.operator, Operator::Tm { .. }) {
                        write(&mut out, &spanned.operator);
                    } else {
                        out.extend_from_slice(&stream.bytes[spanned.range.clone()]);
                        out.push(b'\n');
                    }
                },
                OpAction::AnchorVerbatim(m) => {
                    has_survivors = true;
                    write(
                        &mut out,
                        &Operator::Tm { a: m.a, b: m.b, c: m.c, d: m.d, e: m.e, f: m.f },
                    );
                    out.extend_from_slice(&stream.bytes[spanned.range.clone()]);
                    out.push(b'\n');
                },
                OpAction::Emit(ops) => {
                    if ops.iter().any(is_text_show) {
                        has_survivors = true;
                    }
                    for op in ops {
                        write(&mut out, op);
                    }
                },
            }
            if let Some(bytes) = emission.insertions.get(&index) {
                out.extend(bytes);
                has_survivors = true;
            }
        }
        for &child_surv in renames.child_has_survivors.values() {
            has_survivors |= child_surv;
        }
        (out, entry_live, has_survivors)
    }

    fn plan_text_block(
        &self,
        stream: &ContentStream,
        path: &[usize],
        begin: usize,
        end: usize,
        renames: &StreamRenames,
        actions: &mut [OpAction],
        touched_op: &mut [bool],
        rewritten_meta: &mut HashMap<usize, RewrittenShow>,
    ) {
        let mut affected = false;
        let mut has_survivors = false;
        for i in begin + 1..end {
            let key = (path.to_vec(), i);
            if self.hit.contains(&key) || renames.charproc_overrides.contains_key(&i) {
                affected = true;
            }
            if let Some(glyphs) = self.shows.get(&key) {
                if glyphs.iter().any(|g| !self.removed.contains(&g.id)) {
                    has_survivors = true;
                }
            }
        }
        if !affected {
            return;
        }

        // Every glyph in this BT..ET was removed: drop the whole BT..ET
        // (leaving text-state/colour/graphics ops for backward liveness).
        if !has_survivors {
            actions[begin] = OpAction::Drop;
            actions[end] = OpAction::Drop;
            touched_op[begin] = true;
            touched_op[end] = true;
            for i in begin + 1..end {
                match stream.operators[i].operator {
                    Operator::Tm { .. }
                    | Operator::Td { .. }
                    | Operator::TD { .. }
                    | Operator::TStar
                    | Operator::Tj { .. }
                    | Operator::TJ { .. }
                    | Operator::Quote { .. }
                    | Operator::DoubleQuote { .. } => {
                        actions[i] = OpAction::Drop;
                        touched_op[i] = true;
                    },
                    _ => {
                        touched_op[i] = true;
                    },
                }
            }
            return;
        }

        // Forward sync pass: rewrite only hit shows and minimal anchors.
        let mut tm_synced = true;
        let mut tlm_synced = true;
        let mut tlm_has_survivor = false;

        for i in begin + 1..end {
            let op = &stream.operators[i].operator;
            let key = (path.to_vec(), i);
            let glyphs = self.shows.get(&key).map(Vec::as_slice).unwrap_or_default();
            match op {
                Operator::Tm { .. } => {
                    tm_synced = true;
                    tlm_synced = true;
                    tlm_has_survivor = false;
                },
                Operator::Td { .. } | Operator::TD { .. } | Operator::TStar => {
                    if tlm_synced {
                        tm_synced = true;
                        tlm_has_survivor = false;
                    } else {
                        actions[i] = OpAction::Drop;
                        touched_op[i] = true;
                        tm_synced = false;
                        tlm_synced = false;
                        tlm_has_survivor = false;
                    }
                },
                Operator::Tj { .. }
                | Operator::TJ { .. }
                | Operator::Quote { .. }
                | Operator::DoubleQuote { .. } => {
                    let is_hit = self.hit.contains(&key);
                    let overrides = renames.charproc_overrides.get(&i);
                    if is_hit || overrides.is_some() {
                        touched_op[i] = true;
                        let rebuilt = self.rewrite_show(op, glyphs, overrides);
                        if !rebuilt.has_glyphs {
                            actions[i] = OpAction::Drop;
                            tm_synced = false;
                            if matches!(op, Operator::Quote { .. } | Operator::DoubleQuote { .. }) {
                                tlm_synced = false;
                                tlm_has_survivor = false;
                            } else if !tlm_has_survivor {
                                tlm_synced = false;
                            }
                        } else {
                            let line_matrix = glyphs.first().map(|g| g.line_matrix);
                            tm_synced = rebuilt.reaches_end;
                            tlm_synced = rebuilt.last_anchor.is_some() && rebuilt.last_anchor == line_matrix;
                            tlm_has_survivor = true;
                            actions[i] = OpAction::Emit(rebuilt.ops.clone());
                            rewritten_meta.insert(i, rebuilt);
                        }
                    } else if glyphs.is_empty() {
                        match op {
                            Operator::Quote { .. } | Operator::DoubleQuote { .. } => {
                                if tlm_synced {
                                    tm_synced = true;
                                    tlm_has_survivor = false;
                                } else {
                                    actions[i] = OpAction::Drop;
                                    touched_op[i] = true;
                                    tm_synced = false;
                                    tlm_synced = false;
                                    tlm_has_survivor = false;
                                }
                            },
                            _ => {
                                if !tm_synced {
                                    actions[i] = OpAction::Drop;
                                    touched_op[i] = true;
                                }
                            },
                        }
                    } else {
                        match op {
                            Operator::Quote { text } | Operator::DoubleQuote { text, .. } => {
                                if tlm_synced {
                                    tm_synced = true;
                                    tlm_synced = true;
                                    tlm_has_survivor = true;
                                } else {
                                    let m = glyphs[0].text_matrix;
                                    let ops = vec![
                                        Operator::Tm { a: m.a, b: m.b, c: m.c, d: m.d, e: m.e, f: m.f },
                                        Operator::Tj { text: text.clone() },
                                    ];
                                    let meta = meta_for_single_show(glyphs, ops.clone(), m);
                                    actions[i] = OpAction::Emit(ops);
                                    rewritten_meta.insert(i, meta);
                                    tm_synced = true;
                                    tlm_synced = m == glyphs[0].line_matrix;
                                    tlm_has_survivor = true;
                                }
                            },
                            Operator::TJ { array } if !tm_synced && glyphs[0].id.string > 0 => {
                                let m = glyphs[0].text_matrix;
                                let tail = &array[glyphs[0].id.string..];
                                let show_op = match tail {
                                    [TextElement::String(text)] => Operator::Tj { text: text.clone() },
                                    _ => Operator::TJ { array: tail.to_vec() },
                                };
                                let ops = vec![
                                    Operator::Tm { a: m.a, b: m.b, c: m.c, d: m.d, e: m.e, f: m.f },
                                    show_op,
                                ];
                                let meta = meta_for_single_show(glyphs, ops.clone(), m);
                                actions[i] = OpAction::Emit(ops);
                                rewritten_meta.insert(i, meta);
                                tm_synced = true;
                                tlm_synced = m == glyphs[0].line_matrix;
                                tlm_has_survivor = true;
                            },
                            _ => {
                                if !tm_synced {
                                    let m = glyphs[0].text_matrix;
                                    actions[i] = OpAction::AnchorVerbatim(m);
                                    tm_synced = true;
                                    tlm_synced = m == glyphs[0].line_matrix;
                                }
                                tlm_has_survivor = true;
                            },
                        }
                    }
                },
                _ => {},
            }
        }

        // Backward positioning liveness pass: drop dead/orphan Tm/Td/TD/T*.
        let mut tm_live = false;
        let mut tlm_live = false;
        for i in (begin + 1..end).rev() {
            let op = &stream.operators[i].operator;
            match &actions[i] {
                OpAction::Drop => {},
                OpAction::AnchorVerbatim(_) => {
                    tm_live = false;
                    tlm_live = false;
                },
                OpAction::Emit(ops) => {
                    if ops.iter().any(|o| matches!(o, Operator::Tm { .. })) {
                        tm_live = false;
                        tlm_live = false;
                    }
                },
                OpAction::Verbatim => match op {
                    Operator::Tm { .. } => {
                        if !tm_live && !tlm_live {
                            actions[i] = OpAction::Drop;
                            touched_op[i] = true;
                        } else {
                            tm_live = false;
                            tlm_live = false;
                        }
                    },
                    Operator::Td { .. } | Operator::TD { .. } | Operator::TStar => {
                        if !tm_live && !tlm_live {
                            actions[i] = OpAction::Drop;
                            touched_op[i] = true;
                        } else {
                            tlm_live = true;
                            tm_live = false;
                        }
                    },
                    Operator::Quote { .. } | Operator::DoubleQuote { .. } => {
                        tlm_live = true;
                        tm_live = false;
                    },
                    Operator::Tj { .. } | Operator::TJ { .. } => {
                        tm_live = true;
                    },
                    _ => {},
                },
            }
        }
    }

    /// Rebuild a hit show (or a show with Type 3 CharProc overrides), preserving
    /// internal kerning offsets strictly between adjacent surviving elements.
    fn rewrite_show(
        &self,
        operator: &Operator,
        glyphs: &[&GlyphRecord],
        overrides: Option<&HashMap<(usize, usize), CharProcOverride>>,
    ) -> RewrittenShow {
        let mut ops = Vec::new();
        let mut last_anchor: Option<Matrix> = None;
        let mut uses_tc = false;
        let mut uses_tw = false;
        let mut ends_with_space = false;
        let mut has_glyphs = false;

        if let Some(overrides) = overrides {
            // Emit runs split at removed glyphs and CharProc font overrides.
            let mut active_override: Option<&CharProcOverride> = None;
            let mut run_anchor: Option<Matrix> = None;
            let mut run_bytes: Vec<u8> = Vec::new();
            let mut prev_glyph: Option<&GlyphRecord> = None;

            let flush_run = |ops: &mut Vec<Operator>,
                             run_anchor: &mut Option<Matrix>,
                             run_bytes: &mut Vec<u8>,
                             last_anchor: &mut Option<Matrix>| {
                if let Some(m) = run_anchor.take() {
                    ops.push(Operator::Tm { a: m.a, b: m.b, c: m.c, d: m.d, e: m.e, f: m.f });
                    ops.push(Operator::Tj { text: std::mem::take(run_bytes) });
                    *last_anchor = Some(m);
                }
            };

            for &glyph in glyphs {
                if self.removed.contains(&glyph.id) {
                    flush_run(&mut ops, &mut run_anchor, &mut run_bytes, &mut last_anchor);
                    prev_glyph = None;
                    continue;
                }
                has_glyphs = true;
                let ov = overrides.get(&(glyph.id.string, glyph.id.offset));
                let font_changes = match (active_override, ov) {
                    (None, None) => false,
                    (Some(a), Some(b)) => a.new_font_name != b.new_font_name,
                    _ => true,
                };
                if font_changes {
                    flush_run(&mut ops, &mut run_anchor, &mut run_bytes, &mut last_anchor);
                    if let Some(next_ov) = ov {
                        ops.push(Operator::Tf { font: next_ov.new_font_name.clone(), size: glyph.font_size });
                    } else if let Some(prev_ov) = active_override {
                        ops.push(Operator::Tf { font: prev_ov.restore_font_name.clone(), size: glyph.font_size });
                    }
                    active_override = ov;
                    prev_glyph = None;
                }
                let bytes = &shown(operator, glyph.id.string)[glyph.id.offset..glyph.id.offset + glyph.id.len];
                let joins = prev_glyph.is_some_and(|p| {
                    p.id.string == glyph.id.string && p.id.offset + p.id.len == glyph.id.offset
                });
                if joins {
                    uses_tc = true;
                    if let Some(p) = prev_glyph {
                        uses_tw |= p.code == 32 && p.id.len == 1;
                    }
                    run_bytes.extend_from_slice(bytes);
                } else {
                    flush_run(&mut ops, &mut run_anchor, &mut run_bytes, &mut last_anchor);
                    run_anchor = Some(glyph.text_matrix);
                    run_bytes.extend_from_slice(bytes);
                }
                ends_with_space = glyph.code == 32 && glyph.id.len == 1;
                prev_glyph = Some(glyph);
            }
            flush_run(&mut ops, &mut run_anchor, &mut run_bytes, &mut last_anchor);
            if let Some(prev_ov) = active_override {
                if let Some(last_g) = glyphs.iter().rfind(|g| !self.removed.contains(&g.id)) {
                    ops.push(Operator::Tf { font: prev_ov.restore_font_name.clone(), size: last_g.font_size });
                }
            }
            let reaches_end = last_glyph_reaches_end(operator, glyphs, self.removed);
            return RewrittenShow {
                ops,
                last_anchor,
                reaches_end,
                uses_tc,
                uses_tw,
                ends_with_space,
                has_glyphs,
            };
        }

        // Standard hit show: group surviving glyphs into anchored runs, keeping
        // TJ kerning offsets strictly between adjacent surviving elements.
        struct Run {
            anchor: Matrix,
            elements: Vec<TextElement>,
            last_string: usize,
            last_end: usize,
        }

        let mut runs: Vec<Run> = Vec::new();
        let mut prev_survived: Option<&GlyphRecord> = None;

        for &glyph in glyphs {
            let id = &glyph.id;
            if self.removed.contains(id) {
                prev_survived = None;
                continue;
            }
            has_glyphs = true;
            let raw_str = shown(operator, id.string);
            let bytes = &raw_str[id.offset..id.offset + id.len];

            let mut joined = false;
            if let (Some(prev), Some(run)) = (prev_survived, runs.last_mut()) {
                if prev.id.string == id.string && prev.id.offset + prev.id.len == id.offset {
                    if let Some(TextElement::String(buf)) = run.elements.last_mut() {
                        buf.extend_from_slice(bytes);
                        run.last_end = id.offset + id.len;
                        uses_tc = true;
                        uses_tw |= prev.code == 32 && prev.id.len == 1;
                        joined = true;
                    }
                } else if let Operator::TJ { array } = operator {
                    // Prev reached the end of its string and current starts at 0 of a later
                    // string, with only Offsets / empty strings in between (no removed glyph!).
                    let prev_str_len = shown(operator, prev.id.string).len();
                    if prev.id.offset + prev.id.len == prev_str_len
                        && id.offset == 0
                        && id.string > prev.id.string
                        && array[prev.id.string + 1..id.string].iter().all(|el| match el {
                            TextElement::Offset(_) => true,
                            TextElement::String(s) => s.is_empty(),
                        })
                    {
                        for el in &array[prev.id.string + 1..id.string] {
                            if let TextElement::Offset(off) = el {
                                run.elements.push(TextElement::Offset(*off));
                            }
                        }
                        run.elements.push(TextElement::String(bytes.to_vec()));
                        run.last_string = id.string;
                        run.last_end = id.offset + id.len;
                        uses_tc = true;
                        uses_tw |= prev.code == 32 && prev.id.len == 1;
                        joined = true;
                    }
                }
            }
            if !joined {
                runs.push(Run {
                    anchor: glyph.text_matrix,
                    elements: vec![TextElement::String(bytes.to_vec())],
                    last_string: id.string,
                    last_end: id.offset + id.len,
                });
            }
            ends_with_space = glyph.code == 32 && glyph.id.len == 1;
            prev_survived = Some(glyph);
        }

        for run in runs {
            let m = run.anchor;
            ops.push(Operator::Tm { a: m.a, b: m.b, c: m.c, d: m.d, e: m.e, f: m.f });
            match run.elements.as_slice() {
                [TextElement::String(text)] => ops.push(Operator::Tj { text: text.clone() }),
                _ => ops.push(Operator::TJ { array: run.elements }),
            }
            last_anchor = Some(m);
        }

        let reaches_end = last_glyph_reaches_end(operator, glyphs, self.removed);
        RewrittenShow {
            ops,
            last_anchor,
            reaches_end,
            uses_tc,
            uses_tw,
            ends_with_space,
            has_glyphs,
        }
    }

    fn backward_liveness(
        &self,
        stream: &ContentStream,
        path: &[usize],
        actions: &mut [OpAction],
        touched_op: &mut [bool],
        renames: &StreamRenames,
        rewritten_meta: &HashMap<usize, RewrittenShow>,
        drop_dead: bool,
    ) -> (Vec<Vec<Operator>>, StateLive) {
        let n = stream.operators.len();
        let mut prepend = vec![Vec::new(); n];
        let mut live = StateLive::default();
        let mut cursor_live = false;
        let mut saved: Vec<StateLive> = Vec::new();

        for (index, spanned) in stream.operators.iter().enumerate().rev() {
            let op = &spanned.operator;
            match op {
                Operator::RestoreState => {
                    saved.push(live);
                    live = StateLive::default();
                },
                Operator::SaveState => {
                    if let Some(after) = saved.pop() {
                        live.include(after);
                    }
                },
                Operator::Do { .. } => {
                    if let Some(&child_live) = renames.child_entry_live.get(&index) {
                        live.include(child_live);
                    } else {
                        // Image XObject (may be an ImageMask using fill colour).
                        live.fill_color = true;
                        live.fill_space = true;
                    }
                },
                Operator::InlineImage { .. } => {
                    live.fill_color = true;
                    live.fill_space = true;
                },
                Operator::Fill | Operator::FillEvenOdd => {
                    live.fill_color = true;
                    live.fill_space = true;
                },
                Operator::Stroke | Operator::CloseAndStroke => {
                    live.stroke_color = true;
                    live.stroke_space = true;
                },
                Operator::CloseFillStroke
                | Operator::FillStroke
                | Operator::FillStrokeEvenOdd
                | Operator::CloseFillStrokeEvenOdd => {
                    live.fill_color = true;
                    live.fill_space = true;
                    live.stroke_color = true;
                    live.stroke_space = true;
                },
                Operator::SetExtGState { dict_name } => {
                    if self.extgstate_sets_font(&stream.resources, dict_name) {
                        live.font = false;
                    }
                },
                Operator::Tf { .. } => {
                    if drop_dead && !live.font {
                        actions[index] = OpAction::Drop;
                        touched_op[index] = true;
                    }
                    live.font = false;
                },
                Operator::Tc { .. } => {
                    if drop_dead && !live.char_space {
                        actions[index] = OpAction::Drop;
                        touched_op[index] = true;
                    }
                    live.char_space = false;
                },
                Operator::Tw { .. } => {
                    if drop_dead && !live.word_space {
                        actions[index] = OpAction::Drop;
                        touched_op[index] = true;
                    }
                    live.word_space = false;
                },
                Operator::Tz { .. } => {
                    if drop_dead && !live.horiz_scale {
                        actions[index] = OpAction::Drop;
                        touched_op[index] = true;
                    }
                    live.horiz_scale = false;
                },
                Operator::TL { .. } => {
                    if drop_dead && !live.leading {
                        actions[index] = OpAction::Drop;
                        touched_op[index] = true;
                    }
                    live.leading = false;
                },
                Operator::Ts { .. } => {
                    if drop_dead && !live.rise {
                        actions[index] = OpAction::Drop;
                        touched_op[index] = true;
                    }
                    live.rise = false;
                },
                Operator::Tr { .. } => {
                    if drop_dead && !live.render_mode {
                        actions[index] = OpAction::Drop;
                        touched_op[index] = true;
                    }
                    live.render_mode = false;
                },
                Operator::SetFillGray { .. }
                | Operator::SetFillRgb { .. }
                | Operator::SetFillCmyk { .. }
                | Operator::SetFillColorSpace { .. } => {
                    if drop_dead && !live.fill_color && !live.fill_space {
                        actions[index] = OpAction::Drop;
                        touched_op[index] = true;
                    }
                    live.fill_color = false;
                    live.fill_space = false;
                },
                Operator::SetFillColor { .. } => {
                    if drop_dead && !live.fill_color {
                        actions[index] = OpAction::Drop;
                        touched_op[index] = true;
                    } else if live.fill_color {
                        live.fill_space = true;
                    }
                    live.fill_color = false;
                },
                Operator::SetFillColorN { name, .. } => {
                    let pattern_alive = name.is_some()
                        && renames.child_has_survivors.get(&index).copied().unwrap_or(false);
                    if drop_dead && !live.fill_color && !pattern_alive {
                        actions[index] = OpAction::Drop;
                        touched_op[index] = true;
                    } else if live.fill_color || pattern_alive {
                        live.fill_space = true;
                    }
                    live.fill_color = false;
                },
                Operator::SetStrokeGray { .. }
                | Operator::SetStrokeRgb { .. }
                | Operator::SetStrokeCmyk { .. }
                | Operator::SetStrokeColorSpace { .. } => {
                    if drop_dead && !live.stroke_color && !live.stroke_space {
                        actions[index] = OpAction::Drop;
                        touched_op[index] = true;
                    }
                    live.stroke_color = false;
                    live.stroke_space = false;
                },
                Operator::SetStrokeColor { .. } => {
                    if drop_dead && !live.stroke_color {
                        actions[index] = OpAction::Drop;
                        touched_op[index] = true;
                    } else if live.stroke_color {
                        live.stroke_space = true;
                    }
                    live.stroke_color = false;
                },
                Operator::SetStrokeColorN { name, .. } => {
                    let pattern_alive = name.is_some()
                        && renames.child_has_survivors.get(&index).copied().unwrap_or(false);
                    if drop_dead && !live.stroke_color && !pattern_alive {
                        actions[index] = OpAction::Drop;
                        touched_op[index] = true;
                    } else if live.stroke_color || pattern_alive {
                        live.stroke_space = true;
                    }
                    live.stroke_color = false;
                },
                Operator::BeginText | Operator::EndText | Operator::Tm { .. } | Operator::Td { .. } => {
                    if !matches!(actions[index], OpAction::Drop) {
                        cursor_live = false;
                    }
                },
                Operator::TD { ty, .. } => {
                    if matches!(actions[index], OpAction::Drop) {
                        if live.leading {
                            prepend[index].push(Operator::TL { leading: -*ty });
                        }
                    } else {
                        cursor_live = false;
                    }
                    live.leading = false;
                },
                Operator::TStar => {
                    if !matches!(actions[index], OpAction::Drop) {
                        live.leading = true;
                        cursor_live = false;
                    }
                },
                Operator::Tj { .. }
                | Operator::TJ { .. }
                | Operator::Quote { .. }
                | Operator::DoubleQuote { .. } => {
                    let key = (path.to_vec(), index);
                    let glyphs = self.shows.get(&key).map(Vec::as_slice).unwrap_or_default();
                    match &actions[index] {
                        OpAction::Drop => {
                            if let Operator::DoubleQuote { word_space, char_space, .. } = op {
                                if live.word_space {
                                    prepend[index].push(Operator::Tw { word_space: *word_space });
                                }
                                if live.char_space {
                                    prepend[index].push(Operator::Tc { char_space: *char_space });
                                }
                                live.word_space = false;
                                live.char_space = false;
                            }
                        },
                        OpAction::Verbatim | OpAction::AnchorVerbatim(_) => {
                            let is_verbatim = matches!(actions[index], OpAction::Verbatim);
                            if !glyphs.is_empty() {
                                live.mark_glyph_used();
                                for (idx, &g) in glyphs.iter().enumerate() {
                                    let advances = idx + 1 < glyphs.len() || cursor_live;
                                    if advances {
                                        live.char_space = true;
                                        live.word_space |= g.code == 32 && g.id.len == 1;
                                    }
                                }
                            } else if cursor_live && matches!(op, Operator::TJ { array } if !array.is_empty()) {
                                // Empty TJ with numeric offsets still uses Tfs and Th to shift Tm.
                                live.font = true;
                                live.horiz_scale = true;
                            }
                            if matches!(op, Operator::DoubleQuote { .. }) {
                                live.word_space = false;
                                live.char_space = false;
                            }
                            if is_verbatim {
                                if matches!(op, Operator::Quote { .. } | Operator::DoubleQuote { .. }) {
                                    live.leading = true;
                                    cursor_live = false;
                                } else {
                                    cursor_live = true;
                                }
                            } else {
                                cursor_live = false;
                            }
                        },
                        OpAction::Emit(_) => {
                            if let Some(meta) = rewritten_meta.get(&index) {
                                if meta.has_glyphs {
                                    live.mark_glyph_used();
                                    if meta.uses_tc || (meta.reaches_end && cursor_live) {
                                        live.char_space = true;
                                    }
                                    if meta.uses_tw
                                        || (meta.reaches_end && cursor_live && meta.ends_with_space)
                                    {
                                        live.word_space = true;
                                    }
                                }
                            }
                            if let Operator::DoubleQuote { word_space, char_space, .. } = op {
                                if live.word_space {
                                    prepend[index].push(Operator::Tw { word_space: *word_space });
                                }
                                if live.char_space {
                                    prepend[index].push(Operator::Tc { char_space: *char_space });
                                }
                                live.word_space = false;
                                live.char_space = false;
                            }
                            cursor_live = false;
                        },
                    }
                },
                _ => {},
            }
        }
        (prepend, live)
    }

    fn extgstate_sets_font(&self, resources: &Dictionary, name: &str) -> bool {
        named_resource(self.document, resources, "ExtGState", name)
            .ok()
            .and_then(|(v, _)| v.as_dict().map(|d| d.contains_key("Font")))
            .unwrap_or(false)
    }

    /// Drop touched `BDC`/`BMC..EMC` wrappers that have no surviving marking
    /// content left, and drop touched `q..Q` blocks whose remaining contents
    /// cannot leak outside `Q`, preserving exact delimiter balance.
    fn prune_empty_shells(
        &self,
        stream: &ContentStream,
        renames: &StreamRenames,
        actions: &mut [OpAction],
        prepend: &mut [Vec<Operator>],
        touched_op: &mut [bool],
        insertions: &BTreeMap<usize, Vec<u8>>,
    ) {
        let ops = &stream.operators;
        let has_output = |i: usize, actions: &[OpAction], prepend: &[Vec<Operator>]| -> bool {
            !matches!(actions[i], OpAction::Drop) || !prepend[i].is_empty() || insertions.contains_key(&i)
        };
        let is_marking = |i: usize, actions: &[OpAction]| -> bool {
            if insertions.contains_key(&i) {
                return true;
            }
            if matches!(actions[i], OpAction::Drop) {
                return false;
            }
            match &ops[i].operator {
                Operator::Tj { .. }
                | Operator::TJ { .. }
                | Operator::Quote { .. }
                | Operator::DoubleQuote { .. }
                | Operator::Do { .. }
                | Operator::PaintShading { .. }
                | Operator::InlineImage { .. }
                | Operator::Stroke
                | Operator::CloseAndStroke
                | Operator::Fill
                | Operator::FillEvenOdd
                | Operator::CloseFillStroke
                | Operator::FillStroke
                | Operator::FillStrokeEvenOdd
                | Operator::CloseFillStrokeEvenOdd => true,
                Operator::SetFillColorN { name: Some(_), .. }
                | Operator::SetStrokeColorN { name: Some(_), .. } => {
                    renames.child_has_survivors.get(&i).copied().unwrap_or(false)
                },
                Operator::SetExtGState { .. } => {
                    renames.child_has_survivors.get(&i).copied().unwrap_or(false)
                },
                Operator::Other { name, .. } => matches!(name.as_str(), "MP" | "DP" | "d0" | "d1"),
                _ => false,
            }
        };
        let is_pure_local_gstate = |i: usize| -> bool {
            matches!(
                ops[i].operator,
                Operator::Cm { .. }
                    | Operator::SetLineWidth { .. }
                    | Operator::SetLineCap { .. }
                    | Operator::SetLineJoin { .. }
                    | Operator::SetMiterLimit { .. }
                    | Operator::SetDash { .. }
                    | Operator::SetFlatness { .. }
                    | Operator::SetRenderingIntent { .. }
                    | Operator::SetExtGState { .. }
                    | Operator::Tc { .. }
                    | Operator::Tw { .. }
                    | Operator::Tz { .. }
                    | Operator::TL { .. }
                    | Operator::Tf { .. }
                    | Operator::Tr { .. }
                    | Operator::Ts { .. }
                    | Operator::SetFillGray { .. }
                    | Operator::SetStrokeGray { .. }
                    | Operator::SetFillRgb { .. }
                    | Operator::SetStrokeRgb { .. }
                    | Operator::SetFillCmyk { .. }
                    | Operator::SetStrokeCmyk { .. }
                    | Operator::SetFillColorSpace { .. }
                    | Operator::SetStrokeColorSpace { .. }
                    | Operator::SetFillColor { .. }
                    | Operator::SetStrokeColor { .. }
                    | Operator::SetFillColorN { .. }
                    | Operator::SetStrokeColorN { .. }
            )
        };

        loop {
            let mut changed = false;

            // 1. Empty BDC/BMC..EMC wrappers.
            let mut mc_stack: Vec<usize> = Vec::new();
            for (i, spanned) in ops.iter().enumerate() {
                match spanned.operator {
                    Operator::BeginMarkedContent { .. } | Operator::BeginMarkedContentDict { .. } => {
                        mc_stack.push(i);
                    },
                    Operator::EndMarkedContent => {
                        let Some(open) = mc_stack.pop() else { continue };
                        if !has_output(open, actions, prepend) || !has_output(i, actions, prepend) {
                            continue;
                        }
                        let had_touch = (open + 1..i).any(|k| touched_op[k]);
                        if !had_touch {
                            continue;
                        }
                        let has_mark = (open + 1..i).any(|k| is_marking(k, actions));
                        let has_nested_mc = (open + 1..i).any(|k| {
                            has_output(k, actions, prepend)
                                && matches!(
                                    ops[k].operator,
                                    Operator::BeginMarkedContent { .. }
                                        | Operator::BeginMarkedContentDict { .. }
                                        | Operator::EndMarkedContent
                                )
                        });
                        if !has_mark && !has_nested_mc {
                            actions[open] = OpAction::Drop;
                            actions[i] = OpAction::Drop;
                            touched_op[open] = true;
                            touched_op[i] = true;
                            changed = true;
                        }
                    },
                    _ => {},
                }
            }

            // 2. Empty / non-leaking q..Q wrappers.
            let mut gs_stack: Vec<usize> = Vec::new();
            for (i, spanned) in ops.iter().enumerate() {
                match spanned.operator {
                    Operator::SaveState => gs_stack.push(i),
                    Operator::RestoreState => {
                        let Some(open) = gs_stack.pop() else { continue };
                        if !has_output(open, actions, prepend) || !has_output(i, actions, prepend) {
                            continue;
                        }
                        let had_touch = (open + 1..i).any(|k| touched_op[k]);
                        if !had_touch {
                            continue;
                        }
                        let can_drop = (open + 1..i).all(|k| {
                            if !has_output(k, actions, prepend) {
                                return true;
                            }
                            if is_marking(k, actions) {
                                return false;
                            }
                            // Only pure graphics-state ops (undone by Q) or synthesized
                            // TL/Tw/Tc from dropped TD/" (also undone by Q) may be dropped.
                            if matches!(actions[k], OpAction::Drop) {
                                return prepend[k].iter().all(|o| {
                                    matches!(
                                        o,
                                        Operator::TL { .. } | Operator::Tw { .. } | Operator::Tc { .. }
                                    )
                                });
                            }
                            is_pure_local_gstate(k)
                        });
                        if can_drop {
                            for k in open..=i {
                                actions[k] = OpAction::Drop;
                                prepend[k].clear();
                                touched_op[k] = true;
                            }
                            changed = true;
                        }
                    },
                    _ => {},
                }
            }

            if !changed {
                break;
            }
        }
    }
}

fn is_text_show(op: &Operator) -> bool {
    matches!(
        op,
        Operator::Tj { .. }
            | Operator::TJ { .. }
            | Operator::Quote { .. }
            | Operator::DoubleQuote { .. }
    )
}

fn meta_for_single_show(glyphs: &[&GlyphRecord], ops: Vec<Operator>, anchor: Matrix) -> RewrittenShow {
    let uses_tc = glyphs.len() > 1;
    let uses_tw = glyphs
        .iter()
        .take(glyphs.len().saturating_sub(1))
        .any(|g| g.code == 32 && g.id.len == 1);
    let ends_with_space = glyphs.last().is_some_and(|g| g.code == 32 && g.id.len == 1);
    RewrittenShow {
        ops,
        last_anchor: Some(anchor),
        reaches_end: true,
        uses_tc,
        uses_tw,
        ends_with_space,
        has_glyphs: !glyphs.is_empty(),
    }
}

fn last_glyph_reaches_end(
    operator: &Operator,
    glyphs: &[&GlyphRecord],
    removed: &HashSet<GlyphId>,
) -> bool {
    let Some(last) = glyphs.last() else { return false };
    if removed.contains(&last.id) {
        return false;
    }
    if let Operator::TJ { array } = operator {
        // Any trailing offset after the last glyph's string shifts Tm further.
        if array[last.id.string + 1..]
            .iter()
            .any(|el| matches!(el, TextElement::Offset(_)))
        {
            return false;
        }
    }
    true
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

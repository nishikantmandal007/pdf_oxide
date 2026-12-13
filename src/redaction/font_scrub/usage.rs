use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use crate::content::{Operator, TextElement};
use crate::maya::cmap::{self, CMap};
use crate::maya::stream::{named_resource, read_resource_content, resolve, ContentStream, FormInvocation, SurfaceKind};
use crate::object::{Object, ObjectRef};
use crate::{Error, PdfDocument, Result};

use super::{entry, Dictionary};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Step {
    Key(String),
    Index(usize),
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct Location {
    owner: u32,
    path: Vec<Step>,
}

impl Location {
    pub(super) fn object(owner: u32) -> Self {
        Self { owner, path: Vec::new() }
    }

    pub(super) fn child(&self, step: Step) -> Self {
        let mut child = self.clone();
        child.path.push(step);
        child
    }

    fn key(&self, key: &str) -> Self {
        self.child(Step::Key(key.into()))
    }

    fn resolved(self, reference: Option<ObjectRef>) -> Self {
        reference.map_or(self, |r| Self::object(r.id))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum FontKey {
    Indirect(u32),
    Direct(Location),
}

#[derive(Default)]
pub(in crate::redaction) struct UsedCodes {
    pub(super) codes: BTreeSet<(u32, usize)>,
    pub(super) cids: BTreeSet<u32>,
    pub(super) error: Option<String>,
}

#[derive(Default)]
pub(crate) struct FontUsage {
    pub(super) fonts: BTreeMap<FontKey, UsedCodes>,
    maps: HashMap<FontKey, Option<Arc<CMap>>>,
    aliases: HashMap<Location, Location>,
    page_forms: HashSet<ObjectRef>,
    scanned_side: HashSet<(ObjectRef, usize)>,
    resources_seen: HashSet<(ObjectRef, usize)>,
}

impl FontUsage {
    pub(crate) fn is_empty(&self) -> bool {
        self.fonts.is_empty()
    }

    pub(crate) fn touch(
        &mut self,
        document: &PdfDocument,
        page: usize,
        stream: &ContentStream,
        paths: &HashSet<Vec<usize>>,
    ) -> Result<()> {
        let scope = page_scope(document, page)?;
        self.walk(document, stream, &scope, &scope, None, &mut Vec::new(), Some(paths))
    }

    pub(crate) fn page(
        &mut self, document: &PdfDocument, page: usize, stream: &ContentStream,
    ) -> Result<()> {
        let scope = page_scope(document, page)?;
        self.record_forms(stream);
        self.walk(document, stream, &scope, &scope, None, &mut Vec::new(), None)
    }

    pub(crate) fn alias_page(
        &mut self, original: &PdfDocument, output: &PdfDocument, page: usize,
        before: &ContentStream, after: &ContentStream,
    ) -> Result<()> {
        let source = page_scope(original, page)?;
        let destination = page_scope(output, page)?;
        if before.resources.contains_key("Font") && after.resources.contains_key("Font") {
            let original_font = category_location(original, before, &source, "Font")?;
            let output_font = category_location(output, after, &destination, "Font")?;
            self.alias(original_font, output_font);
        }
        self.alias(source, destination);
        Ok(())
    }

    pub(crate) fn alias_form(
        &mut self, original: &PdfDocument, output: &PdfDocument,
        page: usize, from: ObjectRef, to: ObjectRef,
    ) -> Result<()> {
        let Some(destination) = stream_scope(output, &output.load_object(to)?, Some(to))? else {
            return Ok(());
        };
        let source = match stream_scope(original, &original.load_object(from)?, Some(from))? {
            Some(scope) => scope,
            None => page_scope(original, page)?,
        };
        self.alias(source, destination);
        Ok(())
    }

    fn alias(&mut self, source: Location, destination: Location) {
        if source != destination {
            self.aliases.insert(destination, source);
        }
    }

    pub(super) fn direct_key(&self, location: Location) -> FontKey {
        for end in (0..=location.path.len()).rev() {
            let prefix = Location { owner: location.owner, path: location.path[..end].to_vec() };
            if let Some(source) = self.aliases.get(&prefix) {
                let mut source = source.clone();
                source.path.extend_from_slice(&location.path[end..]);
                return FontKey::Direct(source);
            }
        }
        FontKey::Direct(location)
    }

    fn record_forms(&mut self, stream: &ContentStream) {
        for form in &stream.forms {
            self.page_forms.extend(form.object);
            self.record_forms(&form.stream);
        }
    }

    fn walk_child(
        &mut self,
        document: &PdfDocument,
        inv: &FormInvocation,
        parent_scope: &Location,
        page_scope: &Location,
        inherited_font: Option<FontKey>,
        path: &mut Vec<usize>,
        touched: Option<&HashSet<Vec<usize>>>,
    ) -> Result<()> {
        inv.push_path(path);
        let result = if touched.is_none_or(|paths| paths.contains(path)) {
            let local = match &inv.kind {
                SurfaceKind::CharProc { font_object: Some(fref), .. } => {
                    stream_scope(document, &document.load_object(*fref)?, Some(*fref))?
                        .or_else(|| Some(parent_scope.clone()))
                },
                SurfaceKind::CharProc { font_object: None, .. } => Some(parent_scope.clone()),
                _ => match inv.object {
                    Some(reference) => stream_scope(document, &document.load_object(reference)?, Some(reference))?,
                    None => None,
                },
            };
            self.walk(
                document,
                &inv.stream,
                local.as_ref().unwrap_or(page_scope),
                page_scope,
                inherited_font,
                path,
                touched,
            )
        } else {
            Ok(())
        };
        inv.pop_path(path);
        result
    }

    fn walk(
        &mut self,
        document: &PdfDocument,
        stream: &ContentStream,
        scope: &Location,
        page_scope: &Location,
        mut font: Option<FontKey>,
        path: &mut Vec<usize>,
        touched: Option<&HashSet<Vec<usize>>>,
    ) -> Result<()> {
        let mut stack = Vec::new();
        let mut op_surfaces: HashMap<usize, Vec<usize>> = HashMap::new();
        let mut annotations: Vec<usize> = Vec::new();
        for (i, inv) in stream.forms.iter().enumerate() {
            if matches!(inv.kind, SurfaceKind::Annotation { .. }) {
                annotations.push(i);
            } else {
                op_surfaces.entry(inv.operator_index).or_default().push(i);
            }
        }
        for (index, span) in stream.operators.iter().enumerate() {
            let op = &span.operator;
            let surfaces = op_surfaces.get(&index).map(Vec::as_slice).unwrap_or_default();
            match op {
                Operator::SaveState => stack.push(font.clone()),
                Operator::RestoreState => font = stack.pop().flatten(),
                Operator::Tf { font: name, .. } => {
                    let (value, reference) = named_resource(document, &stream.resources, "Font", name)?;
                    let owner = category_location(document, stream, scope, "Font")?.key(name);
                    font = self.font(document, value, reference, owner, touched.is_some())?;
                },
                Operator::SetExtGState { dict_name } => {
                    let (value, state_ref) = named_resource(document, &stream.resources, "ExtGState", dict_name)?;
                    if let Some(entry) = entry(&value, "Font") {
                        let (value, array_ref) = resolve(document, entry)?;
                        let items = value.as_array().ok_or_else(|| invalid("invalid ExtGState /Font"))?;
                        let entry = items.first().ok_or_else(|| invalid("empty ExtGState /Font"))?;
                        let (value, reference) = resolve(document, entry)?;
                        let owner = category_location(document, stream, scope, "ExtGState")?
                            .key(dict_name).resolved(state_ref).key("Font").resolved(array_ref).child(Step::Index(0));
                        font = self.font(document, value, reference, owner, touched.is_some())?;
                    }
                    for &sidx in surfaces {
                        let inv = &stream.forms[sidx];
                        if matches!(inv.kind, SurfaceKind::SoftMask { .. }) {
                            self.walk_child(document, inv, scope, page_scope, None, path, touched)?;
                        }
                    }
                },
                Operator::SetFillColorN { .. } | Operator::SetStrokeColorN { .. } => {
                    for &sidx in surfaces {
                        let inv = &stream.forms[sidx];
                        if matches!(inv.kind, SurfaceKind::Pattern { .. }) {
                            self.walk_child(document, inv, scope, page_scope, None, path, touched)?;
                        }
                    }
                },
                Operator::Do { .. } => {
                    for &sidx in surfaces {
                        let inv = &stream.forms[sidx];
                        if matches!(inv.kind, SurfaceKind::Form) {
                            self.walk_child(document, inv, scope, page_scope, font.clone(), path, touched)?;
                        }
                    }
                },
                Operator::Tj { text } | Operator::Quote { text } | Operator::DoubleQuote { text, .. } => {
                    self.show(font.as_ref(), text, path, touched)?;
                    for &sidx in surfaces {
                        let inv = &stream.forms[sidx];
                        if matches!(inv.kind, SurfaceKind::CharProc { .. }) {
                            self.walk_child(document, inv, scope, page_scope, None, path, touched)?;
                        }
                    }
                },
                Operator::TJ { array } => {
                    for item in array {
                        if let TextElement::String(text) = item {
                            self.show(font.as_ref(), text, path, touched)?;
                        }
                    }
                    for &sidx in surfaces {
                        let inv = &stream.forms[sidx];
                        if matches!(inv.kind, SurfaceKind::CharProc { .. }) {
                            self.walk_child(document, inv, scope, page_scope, None, path, touched)?;
                        }
                    }
                },
                _ => {},
            }
        }
        for ann_idx in annotations {
            let inv = &stream.forms[ann_idx];
            self.walk_child(document, inv, scope, page_scope, None, path, touched)?;
        }
        Ok(())
    }

    fn font(
        &mut self,
        document: &PdfDocument,
        value: Object,
        reference: Option<ObjectRef>,
        location: Location,
        touching: bool,
    ) -> Result<Option<FontKey>> {
        let key = match reference {
            Some(reference) => FontKey::Indirect(reference.id),
            None if touching => FontKey::Direct(location),
            None => self.direct_key(location),
        };
        if touching && !["Widths", "ToUnicode", "FontDescriptor", "CharProcs", "DescendantFonts"]
            .into_iter().any(|name| entry(&value, name).is_some())
        {
            let has_differences = entry(&value, "Encoding")
                .map(|encoding| resolve(document, encoding)).transpose()?
                .is_some_and(|(encoding, _)| entry(&encoding, "Differences").is_some());
            if !has_differences {
                return Ok(None);
            }
        }
        let composite = entry(&value, "Subtype").and_then(Object::as_name) == Some("Type0");
        if !touching && self.fonts.contains_key(&key) && !self.maps.contains_key(&key) {
            let map = if composite {
                let encoding = entry(&value, "Encoding").ok_or_else(|| invalid("Type0 font has no /Encoding"))?;
                Some(cmap::from_encoding(document, encoding)?)
            } else {
                None
            };
            self.maps.insert(key.clone(), map);
        }
        Ok(Some(key))
    }

    fn show(
        &mut self,
        font: Option<&FontKey>,
        mut text: &[u8],
        path: &[usize],
        touched: Option<&HashSet<Vec<usize>>>,
    ) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        if let Some(touched) = touched {
            if let Some(key) = font.filter(|_| touched.contains(path)) {
                self.fonts.entry(key.clone()).or_default();
            }
            return Ok(());
        }
        let key = font.ok_or_else(|| invalid("text usage has no font"))?;
        let Some(used) = self.fonts.get_mut(key) else { return Ok(()) };
        if let Some(map) = self.maps.get(key).and_then(Option::as_ref) {
            while !text.is_empty() {
                let code = map.decode(text).ok_or_else(|| invalid("incomplete Type0 character code"))?;
                if code.cid > u32::from(u16::MAX) {
                    return Err(invalid("font CID exceeds 65535"));
                }
                used.codes.insert((code.code, code.len));
                used.cids.insert(code.cid);
                text = &text[code.len..];
            }
        } else {
            for &byte in text {
                used.codes.insert((u32::from(byte), 1));
            }
        }
        Ok(())
    }

    pub(crate) fn side_content(
        &mut self,
        document: &PdfDocument,
        pages: &[ContentStream],
    ) -> Result<()> {
        for (index, page) in pages.iter().enumerate() {
            let object = document.get_page(index)?;
            if let Some(annots) = entry(&object, "Annots") {
                let (annots, _) = resolve(document, annots)?;
                for annot in annots.as_array().into_iter().flatten() {
                    let (annot, _) = resolve(document, annot)?;
                    if let Some(appearance) = entry(&annot, "AP") {
                        self.appearances(document, appearance, &page.resources, index, 0)?;
                    }
                }
            }
            self.scan_resources(document, &page.resources, &page.resources, index, 0)?;
            self.form_resources(document, page, &page.resources, index)?;
        }
        for id in document.all_object_ids() {
            let reference = ObjectRef::new(id, 0);
            if self.page_forms.iter().any(|form| form.id == id)
                || self.scanned_side.iter().any(|(form, _)| form.id == id)
            {
                continue;
            }
            if let Ok(value @ Object::Stream { .. }) = document.load_object(reference) {
                if is_form(&value) {
                    self.side_stream(document, value, Some(reference), &Dictionary::new(), usize::MAX, 0)?;
                }
            }
        }
        Ok(())
    }

    fn appearances(
        &mut self,
        document: &PdfDocument,
        value: &Object,
        inherited: &Dictionary,
        page: usize,
        depth: usize,
    ) -> Result<()> {
        coverage_depth(depth)?;
        let (value, reference) = resolve(document, value)?;
        match value {
            value @ Object::Stream { .. } => self.side_stream(document, value, reference, inherited, page, depth)?,
            Object::Dictionary(dict) => {
                for value in dict.values() {
                    self.appearances(document, value, inherited, page, depth + 1)?;
                }
            },
            _ => {},
        }
        Ok(())
    }

    fn side_stream(
        &mut self,
        document: &PdfDocument,
        value: Object,
        reference: Option<ObjectRef>,
        inherited: &Dictionary,
        page: usize,
        depth: usize,
    ) -> Result<()> {
        coverage_depth(depth)?;
        if let Some(reference) = reference {
            if !self.scanned_side.insert((reference, page)) {
                return Ok(());
            }
        }
        let local = entry(&value, "Resources").and_then(|value| resolve(document, value).ok())
            .and_then(|(value, _)| value.as_dict().cloned());
        let scope = local.as_ref().unwrap_or(inherited);
        let scope_owner = value.clone();
        let result = read_resource_content(document, value, reference, inherited)
            .and_then(|stream| {
                let inherited_scope = if page == usize::MAX {
                    Location::object(reference.map_or(0, |r| r.id))
                } else {
                    page_scope(document, page)?
                };
                let local_scope = stream_scope(document, &scope_owner, reference)?;
                self.walk(document, &stream, local_scope.as_ref().unwrap_or(&inherited_scope), &inherited_scope, None, &mut Vec::new(), None)?;
                self.form_resources(document, &stream, inherited, page)
            });
        if let Err(error) = result {
            self.block_resources(document, scope, &error.to_string());
        }
        self.scan_resources(document, scope, inherited, page, depth + 1)
    }

    fn form_resources(
        &mut self,
        document: &PdfDocument,
        stream: &ContentStream,
        inherited: &Dictionary,
        page: usize,
    ) -> Result<()> {
        for form in &stream.forms {
            self.scan_resources(document, &form.stream.resources, inherited, page, 0)?;
            self.form_resources(document, &form.stream, inherited, page)?;
        }
        Ok(())
    }

    fn scan_resources(
        &mut self,
        document: &PdfDocument,
        resources: &Dictionary,
        inherited: &Dictionary,
        page: usize,
        depth: usize,
    ) -> Result<()> {
        coverage_depth(depth)?;
        for category in ["XObject", "Pattern", "ExtGState"] {
            let Some(entries) = resources.get(category) else { continue };
            let (entries, reference) = resolve(document, entries)?;
            if reference.is_some_and(|r| !self.resources_seen.insert((r, page))) {
                continue;
            }
            let Some(dict) = entries.as_dict() else { continue };
            for resource in dict.values() {
                let (mut value, mut reference) = resolve(document, resource)?;
                match category {
                    "XObject" if !is_form(&value) || reference.is_some_and(|r| self.page_forms.contains(&r)) => continue,
                    "ExtGState" => {
                        let Some(mask) = entry(&value, "SMask") else { continue };
                        let (mask, _) = resolve(document, mask)?;
                        let Some(group) = entry(&mask, "G") else { continue };
                        (value, reference) = resolve(document, group)?;
                    },
                    _ => {},
                }
                if matches!(value, Object::Stream { .. }) {
                    self.side_stream(document, value, reference, inherited, page, depth)?;
                }
            }
        }
        Ok(())
    }

    fn block_resources(&mut self, document: &PdfDocument, resources: &Dictionary, reason: &str) {
        let mut pending: Vec<_> = resources.values().cloned().collect();
        let mut seen = HashSet::new();
        while let Some(value) = pending.pop() {
            let Ok((value, reference)) = resolve(document, &value) else { continue };
            if let Some(reference) = reference {
                if !seen.insert(reference) {
                    continue;
                }
                if let Some(used) = self.fonts.get_mut(&FontKey::Indirect(reference.id)) {
                    flag_unknown(used, reason);
                }
            } else if entry(&value, "Type").and_then(Object::as_name) == Some("Font") {
                for (key, used) in &mut self.fonts {
                    if matches!(key, FontKey::Direct(_)) {
                        flag_unknown(used, reason);
                    }
                }
            }
            match value {
                Object::Array(items) => pending.extend(items),
                Object::Dictionary(dict) | Object::Stream { dict, .. } => pending.extend(dict.into_values()),
                _ => {},
            }
        }
    }

}

fn flag_unknown(used: &mut UsedCodes, reason: &str) {
    used.error.get_or_insert_with(|| format!("could not establish all font usage: {reason}"));
}

fn page_scope(document: &PdfDocument, page: usize) -> Result<Location> {
    let reference = document.get_page_ref(page)?;
    let mut current = Some(reference);
    let mut seen = HashSet::new();
    while let Some(owner) = current {
        if !seen.insert(owner) {
            break;
        }
        let value = document.load_object(owner)?;
        if let Some(scope) = stream_scope(document, &value, Some(owner))? {
            return Ok(scope);
        }
        current = entry(&value, "Parent").and_then(Object::as_reference);
    }
    Ok(Location::object(reference.id).key("Resources"))
}

fn stream_scope(document: &PdfDocument, owner: &Object, reference: Option<ObjectRef>) -> Result<Option<Location>> {
    let Some(value) = entry(owner, "Resources") else { return Ok(None) };
    let (value, resources) = resolve(document, value)?;
    if matches!(value, Object::Null) {
        return Ok(None);
    }
    Ok(resources.map(|r| Location::object(r.id))
        .or_else(|| reference.map(|r| Location::object(r.id).key("Resources"))))
}

fn category_location(document: &PdfDocument, stream: &ContentStream, scope: &Location, category: &str) -> Result<Location> {
    let value = stream.resources.get(category).ok_or_else(|| invalid("missing resource category"))?;
    let (_, reference) = resolve(document, value)?;
    Ok(scope.key(category).resolved(reference))
}

fn is_form(value: &Object) -> bool {
    matches!(value, Object::Stream { .. }) && entry(value, "Subtype").and_then(Object::as_name) == Some("Form")
}

fn coverage_depth(depth: usize) -> Result<()> {
    if depth > 32 {
        return Err(invalid("appearance resources are cyclic or too deeply nested"));
    }
    Ok(())
}

fn invalid(message: &str) -> Error {
    Error::InvalidPdf(message.into())
}

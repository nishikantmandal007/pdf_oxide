use std::collections::{HashMap, HashSet, VecDeque};

use super::{AnnotationAppearance, DocumentEditor};
use crate::annotation_types::WidgetFieldType;
use crate::content::{Operator, TextElement};
use crate::fonts::{unicode_decode::char_codes_with_widths, FontInfo};
use crate::object::{Object, ObjectRef};
use crate::optional_content::decode_pdf_text_string;
use crate::writer::AppearanceStreamBuilder;
use crate::{Error, Result};

type Dictionary = HashMap<String, Object>;

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum Role {
    AcroForm,
    Field,
    Annotation,
    Outline,
    Structure,
    StructureAttributes,
    StructureClassMap,
    StructureUserProperty,
    Action,
    AdditionalActions,
    FileSpec,
    Launch,
    PageLabels,
    OptionalContent,
    OptionalContentGroup,
}

struct SideContent<'a> {
    editor: &'a mut DocumentEditor,
    replace: &'a mut dyn FnMut(&str) -> Result<String>,
    pending: VecDeque<(ObjectRef, Role)>,
    visited: HashSet<(ObjectRef, Role)>,
    widgets: Vec<(ObjectRef, Dictionary)>,
    removed: HashSet<ObjectRef>,
}

impl DocumentEditor {
    /// Rewrite side content using the supplied text replacement.
    pub(crate) fn anonymize_side_content(
        &mut self,
        replace: &mut dyn FnMut(&str) -> Result<String>,
    ) -> Result<()> {
        let mut side = SideContent {
            editor: self,
            replace,
            pending: VecDeque::new(),
            visited: HashSet::new(),
            widgets: Vec::new(),
            removed: HashSet::new(),
        };
        side.rewrite()?;
        self.sanitize_document_with_actions(crate::redaction::RedactionOptions::default(), true)?;
        Ok(())
    }

    fn set_text_appearance(&mut self, dict: &mut Dictionary, appearance: AnnotationAppearance) {
        for (id, object) in appearance.extra_objects {
            self.stage_object(id, object);
        }
        let mut form = Dictionary::from([
            ("Type".into(), Object::Name("XObject".into())),
            ("Subtype".into(), Object::Name("Form".into())),
            ("FormType".into(), Object::Integer(1)),
            (
                "BBox".into(),
                Object::Array(appearance.bbox.map(|n| Object::Real(f64::from(n))).into()),
            ),
        ]);
        if let Some(resources) = appearance.resources {
            form.insert("Resources".into(), resources);
        }
        self.set_normal_appearance(dict, form, appearance.content);
    }

    fn set_normal_appearance(&mut self, dict: &mut Dictionary, form: Dictionary, content: Vec<u8>) {
        let stream = self.stage_new_object(Object::Stream { dict: form, data: content.into() });
        dict.insert(
            "AP".into(),
            Object::Dictionary(Dictionary::from([("N".into(), Object::Reference(stream))])),
        );
    }
}

impl SideContent<'_> {
    fn rewrite(&mut self) -> Result<()> {
        let root = self
            .editor
            .source
            .trailer()
            .as_dict()
            .and_then(|dict| dict.get("Root"))
            .and_then(Object::as_reference)
            .ok_or_else(|| Error::InvalidPdf("Missing catalog reference".into()))?;
        let Object::Dictionary(mut catalog) = self.editor.load_source_object(root)? else {
            return Err(Error::InvalidPdf("Catalog is not a dictionary".into()));
        };
        let original = catalog.clone();
        for key in ["Perms", "DSS", "Collection"] {
            catalog.remove(key);
        }
        if let Some(action) = catalog.get_mut("OpenAction") {
            if self.resolve(action)?.as_dict().is_some() {
                self.visit(action, Role::Action, None)?;
            }
        }
        self.visit_keys(&mut catalog, &[
            ("AcroForm", Role::AcroForm),
            ("Outlines", Role::Outline),
            ("StructTreeRoot", Role::Structure),
            ("AA", Role::AdditionalActions),
            ("PageLabels", Role::PageLabels),
            ("OCProperties", Role::OptionalContent),
        ])?;
        if catalog != original {
            self.editor.stage_object(root.id, Object::Dictionary(catalog));
        }

        self.rewrite_pages()?;
        while let Some((reference, role)) = self.pending.pop_front() {
            if self.removed.contains(&reference) || self.visited.contains(&(reference, role)) {
                continue;
            }
            let original = self.editor.load_source_object(reference)?;
            let role = if role == Role::Field && subtype(original.as_dict()) == Some("Widget") {
                Role::Annotation
            } else {
                role
            };
            if !self.visited.insert((reference, role)) {
                continue;
            }
            let mut object = original.clone();
            self.visit(&mut object, role, Some(reference))?;
            if object != original {
                self.editor.stage_object(reference.id, object);
            }
        }

        for (reference, before) in std::mem::take(&mut self.widgets) {
            let Object::Dictionary(mut widget) = self.editor.load_source_object(reference)? else {
                continue;
            };
            let original = widget.clone();
            self.rewrite_widget_appearance(&mut widget, &before)?;
            if widget != original {
                self.editor.stage_object(reference.id, Object::Dictionary(widget));
            }
        }
        self.rewrite_reachable_objects()
    }

    fn rewrite_pages(&mut self) -> Result<()> {
        let mut pages = Vec::new();
        for page in self.editor.source.all_page_refs()? {
            let Object::Dictionary(mut dict) = self.editor.load_source_object(page)? else {
                return Err(Error::InvalidPdf("Page is not a dictionary".into()));
            };
            if let Some(action) = dict.get_mut("AA") {
                let before = action.clone();
                self.visit(action, Role::AdditionalActions, None)?;
                if *action != before {
                    self.editor.stage_object(page.id, Object::Dictionary(dict.clone()));
                }
            }
            let Some(annots) = dict.get("Annots") else { continue };
            let Object::Array(annots) = self.resolve(annots)? else { continue };
            let mut entries = Vec::with_capacity(annots.len());
            for annot in annots {
                let resolved = self.resolve(&annot)?;
                if let Some(annotation) = resolved.as_dict() {
                    if is_reply(annotation) {
                        self.removed.extend(annot.as_reference());
                        self.removed.extend(annotation.get("Popup").and_then(Object::as_reference));
                    }
                }
                entries.push((annot, resolved));
            }
            pages.push((page, dict, entries));
        }

        for (_, _, annotations) in &pages {
            for (annot, resolved) in annotations {
                let dict = resolved.as_dict();
                if subtype(dict) == Some("Popup")
                    && dict.and_then(|d| d.get("Parent")).and_then(Object::as_reference)
                        .is_some_and(|parent| self.removed.contains(&parent))
                {
                    self.removed.extend(annot.as_reference());
                }
            }
        }

        for (page, mut dict, entries) in pages {
            let mut annots = Vec::with_capacity(entries.len());
            let mut changed = false;
            for (mut annot, resolved) in entries {
                if annot.as_reference().is_some_and(|r| self.removed.contains(&r))
                    || resolved.as_dict().is_some_and(is_reply)
                {
                    changed = true;
                    continue;
                }
                let original = annot.clone();
                self.visit(&mut annot, Role::Annotation, None)?;
                changed |= annot != original;
                annots.push(annot);
            }
            if changed {
                if annots.is_empty() {
                    dict.remove("Annots");
                } else {
                    dict.insert("Annots".into(), Object::Array(annots));
                }
                self.editor.stage_object(page.id, Object::Dictionary(dict));
            }
        }
        for reference in &self.removed {
            self.editor.stage_object(reference.id, Object::Null);
        }
        Ok(())
    }

    fn visit(&mut self, object: &mut Object, role: Role, reference: Option<ObjectRef>) -> Result<()> {
        match object {
            Object::Reference(r) => self.pending.push_back((*r, role)),
            Object::Array(items) => {
                for item in items {
                    self.visit(item, role, None)?;
                }
            },
            Object::String(_) if role == Role::FileSpec => self.rewrite_text(object)?,
            Object::Dictionary(dict) => match role {
                Role::AcroForm => {
                    dict.remove("XFA");
                    self.visit_keys(dict, &[("Fields", Role::Field)])?;
                },
                Role::Field if subtype(Some(dict)) != Some("Widget") => self.rewrite_field(dict)?,
                Role::Field | Role::Annotation => self.rewrite_annotation(object, reference)?,
                Role::Outline => {
                    self.rewrite_keys(dict, &["Title"])?;
                    self.visit_keys(dict, &[
                        ("First", role), ("Last", role), ("Next", role), ("Prev", role),
                        ("A", Role::Action),
                    ])?;
                },
                Role::Structure => {
                    if dict.get("S").and_then(Object::as_name).is_some()
                        || dict.get("Type").and_then(Object::as_name) == Some("StructElem")
                    {
                        self.rewrite_keys(dict, &["ActualText", "Alt", "E", "T"])?;
                        self.visit_keys(dict, &[("A", Role::StructureAttributes)])?;
                    }
                    self.visit_keys(dict, &[
                        ("K", role), ("ParentTree", role), ("IDTree", role),
                        ("Kids", role), ("Nums", role), ("Names", role),
                        ("ClassMap", Role::StructureClassMap),
                    ])?;
                },
                Role::StructureAttributes => {
                    self.rewrite_keys(dict, &["Summary", "Desc"])?;
                    if dict.get("O").and_then(Object::as_name) == Some("UserProperties") {
                        self.visit_keys(dict, &[("P", Role::StructureUserProperty)])?;
                    }
                },
                Role::StructureUserProperty => {
                    self.rewrite_keys(dict, &["N", "V", "F"])?;
                },
                Role::StructureClassMap => {
                    for value in dict.values_mut() {
                        self.visit(value, Role::StructureAttributes, None)?;
                    }
                },
                Role::Action => {
                    match dict.get("S").and_then(Object::as_name) {
                        Some("URI") => { self.rewrite_keys(dict, &["URI"])?; },
                        Some("GoToR" | "GoToE" | "Launch" | "SubmitForm" | "ImportData") => {
                            self.visit_keys(dict, &[("F", Role::FileSpec), ("Win", Role::Launch)])?;
                        },
                        _ => {},
                    }
                    self.visit_keys(dict, &[("Next", role)])?;
                },
                Role::AdditionalActions => {
                    for action in dict.values_mut() {
                        self.visit(action, Role::Action, None)?;
                    }
                },
                Role::FileSpec => {
                    if !is_typed_file_spec(dict) {
                        self.rewrite_file_spec(dict)?;
                    }
                },
                Role::Launch => {
                    self.rewrite_keys(dict, &["F", "D", "O", "P"])?;
                },
                Role::PageLabels => {
                    self.rewrite_keys(dict, &["P"])?;
                    self.visit_keys(dict, &[("Kids", role), ("Nums", role)])?;
                },
                Role::OptionalContent => {
                    self.visit_keys(dict, &[("OCGs", Role::OptionalContentGroup)])?;
                },
                Role::OptionalContentGroup => {
                    self.rewrite_keys(dict, &["Name"])?;
                },
            },
            _ => {},
        }
        Ok(())
    }

    fn rewrite_reachable_objects(&mut self) -> Result<()> {
        for id in self.editor.collect_reachable_ids() {
            let Ok(mut object) = self.editor.load_source_object(ObjectRef::new(id, 0)) else {
                continue;
            };
            if self.rewrite_reachable_object(&mut object)? {
                self.editor.stage_object(id, object);
            }
        }
        Ok(())
    }

    fn rewrite_reachable_object(&mut self, object: &mut Object) -> Result<bool> {
        let mut changed = false;
        match object {
            Object::Dictionary(dict) | Object::Stream { dict, .. } => {
                if dict.get("Type").and_then(Object::as_name) == Some("Sig") {
                    *object = Object::Null;
                    return Ok(true);
                }
                if is_typed_file_spec(dict) {
                    changed |= self.rewrite_file_spec(dict)?;
                }
                for value in dict.values_mut() {
                    changed |= self.rewrite_reachable_object(value)?;
                }
            },
            Object::Array(items) => {
                for value in items {
                    changed |= self.rewrite_reachable_object(value)?;
                }
            },
            _ => {},
        }
        Ok(changed)
    }

    fn rewrite_file_spec(&mut self, dict: &mut Dictionary) -> Result<bool> {
        self.rewrite_keys(dict, &["F", "UF", "DOS", "Mac", "Unix", "Desc"])
    }

    fn visit_keys(&mut self, dict: &mut Dictionary, keys: &[(&str, Role)]) -> Result<()> {
        for &(key, role) in keys {
            if let Some(value) = dict.get_mut(key) {
                self.visit(value, role, None)?;
            }
        }
        Ok(())
    }

    fn rewrite_text(&mut self, object: &mut Object) -> Result<()> {
        let resolved = self.resolve(object)?;
        if let Object::String(bytes) = resolved {
            if let Some(after) = self.replacement(&bytes)? {
                *object = Object::text_string(after);
            }
        }
        Ok(())
    }

    fn replacement(&mut self, bytes: &[u8]) -> Result<Option<String>> {
        let before = decode_pdf_text_string(bytes);
        let after = (self.replace)(&before)?;
        Ok((before != after).then_some(after))
    }

    fn rewrite_keys(&mut self, dict: &mut Dictionary, keys: &[&str]) -> Result<bool> {
        let mut changed = false;
        for &key in keys {
            if let Some(value) = dict.get_mut(key) {
                let original = value.clone();
                self.rewrite_text(value)?;
                changed |= *value != original;
            }
        }
        Ok(changed)
    }

    fn resolve(&self, object: &Object) -> Result<Object> {
        self.resolve_with(object, |r| self.editor.load_source_object(r))
    }

    fn resolve_with(&self, object: &Object, load: impl Fn(ObjectRef) -> Result<Object>) -> Result<Object> {
        let mut value = object.clone();
        let mut seen = HashSet::new();
        while let Object::Reference(reference) = value {
            if !seen.insert(reference) {
                return Err(Error::InvalidPdf("Circular side-content reference".into()));
            }
            value = load(reference)?;
        }
        Ok(value)
    }

    fn rewrite_field(&mut self, dict: &mut Dictionary) -> Result<()> {
        self.rewrite_keys(dict, &["TU"])?;
        let inherited = self.inherited_field(dict, &["FT"], |r| self.editor.load_source_object(r))?;
        let field_type = inherited.get("FT").and_then(Object::as_name);
        if field_type == Some("Sig") {
            dict.remove("V");
            dict.remove("DV");
        }
        for key in ["V", "DV", "Opt"] {
            if let Some(value) = dict.get_mut(key) {
                if field_type == Some("Tx") && matches!(key, "V" | "DV") {
                    self.rewrite_text_stream(value)?;
                } else {
                    self.rewrite_field_text(value, 2)?;
                }
            }
        }
        dict.remove("RV");
        self.visit_keys(dict, &[("Kids", Role::Field), ("Parent", Role::Field), ("AA", Role::AdditionalActions)])
    }

    fn rewrite_text_stream(&mut self, object: &mut Object) -> Result<()> {
        let stream = self.resolve(object)?;
        if let Object::Stream { dict, .. } = &stream {
            if let Some(replacement) = self.replacement(&stream.decode_stream_data()?)? {
                let mut dict = dict.clone();
                let data = crate::object::encode_pdf_text_string(&replacement);
                for key in ["Filter", "DecodeParms", "Length", "DL"] {
                    dict.remove(key);
                }
                let reference = self.editor.stage_new_object(Object::Stream { dict, data: data.into() });
                *object = Object::Reference(reference);
            }
        } else {
            self.rewrite_field_text(object, 2)?;
        }
        Ok(())
    }

    fn rewrite_field_text(&mut self, object: &mut Object, levels: usize) -> Result<()> {
        let mut resolved = self.resolve(object)?;
        if let Object::Array(items) = &mut resolved {
            if levels == 0 {
                return Err(Error::InvalidPdf("Invalid nested form field value".into()));
            }
            let original = items.clone();
            for item in items.iter_mut() {
                self.rewrite_field_text(item, levels - 1)?;
            }
            if *items != original {
                *object = resolved;
            }
        } else {
            self.rewrite_text(object)?;
        }
        Ok(())
    }

    fn rewrite_annotation(&mut self, object: &mut Object, reference: Option<ObjectRef>) -> Result<()> {
        let Object::Dictionary(dict) = object else { return Ok(()) };
        if subtype(Some(dict)) == Some("Redact") {
            return Ok(());
        }
        if is_reply(dict) {
            *object = Object::Null;
            return Ok(());
        }

        let original_widget = (subtype(Some(dict)) == Some("Widget")).then(|| dict.clone());
        let contents_changed = self.rewrite_keys(dict, &["Contents"])?;
        self.rewrite_keys(dict, &["Subj"])?;
        let rich_text_removed = dict.remove("RC").is_some();
        if dict.get("Popup").and_then(Object::as_reference).is_some_and(|r| self.removed.contains(&r)) {
            dict.remove("Popup");
        }
        self.visit_keys(dict, &[("A", Role::Action), ("AA", Role::AdditionalActions), ("Popup", Role::Annotation)])?;

        if let Some(original) = original_widget {
            self.rewrite_field(dict)?;
            let reference = match reference {
                Some(reference) => reference,
                None => {
                    let reference = self.editor.stage_new_object(std::mem::replace(object, Object::Null));
                    *object = Object::Reference(reference);
                    reference
                },
            };
            self.widgets.push((reference, original));
            return Ok(());
        }

        dict.remove("T");
        if subtype(Some(dict)) == Some("FreeText") {
            let text = self.resolved_text(dict.get("Contents"))?;
            if contents_changed || rich_text_removed || self.appearance_needs_rewrite(dict, text.as_deref())? {
                dict.remove("AP");
                if let Some(text) = text {
                    let mut annotation = self.editor.source.parse_annotation_dict(dict)?;
                    annotation.field_type = Some(WidgetFieldType::Text);
                    if let Some(appearance) = self.editor.generate_updated_widget_appearance(&annotation, &text)? {
                        self.editor.set_text_appearance(dict, appearance);
                    }
                }
            }
        } else if self.appearance_needs_rewrite(dict, None)? {
            let mut appearance_dict = dict.clone();
            if let Some(quads) = appearance_dict.get_mut("QuadPoints") {
                *quads = self.resolve(quads)?;
            }
            let annotation = self.editor.source.parse_annotation_dict(&appearance_dict)?;
            if let Some(appearance) = AppearanceStreamBuilder::for_annotation(&annotation) {
                let (form, content) = appearance.build();
                self.editor.set_normal_appearance(dict, form, content);
            } else {
                dict.remove("AP");
            }
        }
        Ok(())
    }

    fn resolved_text(&self, value: Option<&Object>) -> Result<Option<String>> {
        match value.map(|value| self.resolve(value)).transpose()? {
            Some(Object::String(bytes)) => Ok(Some(decode_pdf_text_string(&bytes))),
            _ => Ok(None),
        }
    }

    fn inherited_field(
        &self,
        widget: &Dictionary,
        keys: &[&str],
        load: impl Fn(ObjectRef) -> Result<Object>,
    ) -> Result<Dictionary> {
        let mut effective = Dictionary::new();
        let mut current = Object::Dictionary(widget.clone());
        let mut seen = HashSet::new();
        while let Some(dict) = current.as_dict() {
            for &key in keys {
                if let Some(value) = dict.get(key) {
                    if !effective.contains_key(key) {
                        effective.insert(key.into(), self.resolve_with(value, &load)?);
                    }
                }
            }
            if effective.len() == keys.len() {
                break;
            }
            let Some(reference) = dict.get("Parent").and_then(Object::as_reference) else { break };
            if !seen.insert(reference) {
                return Err(Error::InvalidPdf("Circular form parent chain".into()));
            }
            current = load(reference)?;
        }
        Ok(effective)
    }

    fn rewrite_widget_appearance(&mut self, widget: &mut Dictionary, before: &Dictionary) -> Result<()> {
        let keys = ["FT", "Ff", "DA", "V", "Opt", "RV"];
        let old = self.inherited_field(before, &keys, |r| {
            let object = self.editor.source.load_object(r)?;
            self.editor.source.decrypt_stream_for_copy(object, r)
        })?;
        let new = self.inherited_field(widget, &keys, |r| self.editor.load_source_object(r))?;
        let mut effective = widget.clone();
        effective.remove("Parent");
        effective.extend(new.clone());
        if let Some(value @ Object::Stream { .. }) = effective.get_mut("V") {
            *value = Object::String(value.decode_stream_data()?);
        }
        let annotation = self.editor.source.parse_annotation_dict(&effective)?;

        let mut caption = None;
        let mut caption_changed = false;
        if let Some(mk) = widget.get_mut("MK") {
            if let Object::Dictionary(mut dict) = self.resolve(mk)? {
                caption_changed = self.rewrite_keys(&mut dict, &["CA", "RC", "AC"])?;
                caption = self.resolved_text(dict.get("CA"))?;
                if caption_changed {
                    *mk = Object::Dictionary(dict);
                }
            }
        }
        let value_changed = old.get("V") != new.get("V");
        let (text, changed) = match annotation.field_type {
            Some(WidgetFieldType::Checkbox { .. } | WidgetFieldType::Radio { .. }) => return Ok(()),
            Some(WidgetFieldType::Signature) if value_changed => {
                widget.remove("AP");
                return Ok(());
            },
            Some(WidgetFieldType::Text | WidgetFieldType::Choice { .. }) => (
                Some(annotation.field_value.as_deref().unwrap_or("")),
                value_changed || old.get("Opt") != new.get("Opt") || old.contains_key("RV"),
            ),
            Some(WidgetFieldType::Button) => (
                caption.as_deref().or(annotation.field_value.as_deref()),
                caption_changed || (caption.is_none() && value_changed),
            ),
            _ => (None, false),
        };
        if changed || self.appearance_needs_rewrite(widget, text)? {
            widget.remove("AP");
            if let Some(text) = text {
                if let Some(appearance) = self.editor.generate_updated_widget_appearance(&annotation, text)? {
                    self.editor.set_text_appearance(widget, appearance);
                }
            }
        }
        Ok(())
    }

    fn appearance_needs_rewrite(&mut self, dict: &Dictionary, expected: Option<&str>) -> Result<bool> {
        let Some(appearance) = dict.get("AP") else { return Ok(false) };
        let mut pending = vec![appearance.clone()];
        let mut seen = HashSet::new();
        while let Some(object) = pending.pop() {
            match object {
                Object::Reference(r) if seen.insert(r) => match self.editor.load_source_object(r) {
                    Ok(object) => pending.push(object),
                    Err(_) => return Ok(true),
                },
                Object::Reference(_) => {},
                Object::Dictionary(dict) => pending.extend(dict.into_values()),
                Object::Stream { ref dict, .. } => {
                    if subtype(Some(dict)) == Some("Image") {
                        continue;
                    }
                    let Some((text, marked_text)) = self.appearance_text(&object) else {
                        return Ok(true);
                    };
                    for text in std::iter::once(text).chain(marked_text) {
                        if !text.is_empty() && expected != Some(text.as_str())
                            && (self.replace)(&text)? != text
                        {
                            return Ok(true);
                        }
                    }
                    if let Some(resources) = dict.get("Resources") {
                        let Ok(resources) = self.resolve(resources) else { return Ok(true) };
                        if let Some(xobjects) = resources.as_dict().and_then(|d| d.get("XObject")) {
                            pending.push(xobjects.clone());
                        }
                    }
                },
                Object::String(_) => return Ok(true),
                _ => {},
            }
        }
        Ok(false)
    }

    fn appearance_text(&self, stream: &Object) -> Option<(String, Vec<String>)> {
        let data = stream.decode_stream_data().ok()?;
        let operators = crate::content::parser::parse_content_stream_strict(&data)?;
        let resources = stream.as_dict()?.get("Resources").map(|res| self.resolve(res)).transpose().ok()?;
        let mut fonts = HashMap::new();
        let mut font = None;
        let mut stack = Vec::new();
        let mut text = String::new();
        let mut line_break = false;
        let mut marked_text = Vec::new();
        for op in operators {
            line_break |= matches!(
                &op,
                Operator::BeginText
                    | Operator::Td { .. }
                    | Operator::TD { .. }
                    | Operator::TStar
                    | Operator::Tm { .. }
                    | Operator::Quote { .. }
                    | Operator::DoubleQuote { .. }
            );
            match op {
                Operator::SaveState => stack.push(font.clone()),
                Operator::RestoreState => font = stack.pop()?,
                Operator::Tf { font: name, .. } => font = Some(name),
                Operator::BeginMarkedContentDict { properties, .. } => {
                    self.appearance_properties_text(&properties, resources.as_ref(), &mut marked_text)?;
                },
                Operator::Other { name, operands } if name == "DP" => {
                    self.appearance_properties_text(operands.get(1)?, resources.as_ref(), &mut marked_text)?;
                },
                Operator::Other { operands, .. } if !operands.iter().all(|obj| {
                    matches!(obj, Object::Name(_) | Object::Integer(_) | Object::Real(_))
                }) => return None,
                Operator::Do { name } => {
                    let xobjects = resources.as_ref()?.as_dict()?.get("XObject")?;
                    if !self.resolve(xobjects).ok()?.as_dict()?.contains_key(&name) {
                        return None;
                    }
                },
                Operator::Tj { text: bytes } | Operator::Quote { text: bytes }
                | Operator::DoubleQuote { text: bytes, .. } => {
                    let font = self.appearance_font(&mut fonts, resources.as_ref()?, &font)?;
                    append_appearance_text(&mut text, &bytes, font, &mut line_break)?;
                },
                Operator::TJ { array } => {
                    let font = self.appearance_font(&mut fonts, resources.as_ref()?, &font)?;
                    for element in array {
                        if let TextElement::String(bytes) = element {
                            append_appearance_text(&mut text, &bytes, font, &mut line_break)?;
                        }
                    }
                },
                _ => {},
            }
        }
        Some((text, marked_text))
    }

    fn appearance_properties_text(
        &self,
        properties: &Object,
        resources: Option<&Object>,
        text: &mut Vec<String>,
    ) -> Option<()> {
        let properties = if let Object::Name(name) = properties {
            let resource = resources?.as_dict()?.get("Properties")?;
            let resource = self.resolve(resource).ok()?;
            self.resolve(resource.as_dict()?.get(name)?).ok()?
        } else {
            self.resolve(properties).ok()?
        };
        for (key, value) in properties.as_dict()? {
            if key != "Lang" {
                if let Object::String(bytes) = self.resolve(value).ok()? {
                    text.push(decode_pdf_text_string(&bytes));
                }
            }
        }
        Some(())
    }

    fn appearance_font<'a>(
        &self,
        fonts: &'a mut HashMap<String, FontInfo>,
        resources: &Object,
        font: &Option<String>,
    ) -> Option<&'a FontInfo> {
        use std::collections::hash_map::Entry;

        let name = font.as_ref()?;
        match fonts.entry(name.clone()) {
            Entry::Occupied(entry) => Some(entry.into_mut()),
            Entry::Vacant(entry) => {
                let dict = self.resolve(resources.as_dict()?.get("Font")?).ok()?;
                let obj = self.resolve(dict.as_dict()?.get(name)?).ok()?;
                let font = FontInfo::from_dict(&obj, &self.editor.source).ok()?;
                Some(entry.insert(font))
            },
        }
    }
}

fn append_appearance_text(
    text: &mut String,
    bytes: &[u8],
    font: &FontInfo,
    line_break: &mut bool,
) -> Option<()> {
    let codes = char_codes_with_widths(bytes, font);
    if codes.iter().map(|(_, width)| width).sum::<usize>() != bytes.len() {
        return None;
    }
    for (code, _) in codes {
        let value = font.char_to_unicode(code)?;
        if value.contains('\u{fffd}') {
            return None;
        }
        if *line_break && !value.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            *line_break = false;
        }
        text.push_str(&value);
    }
    Some(())
}

fn subtype(dict: Option<&Dictionary>) -> Option<&str> {
    dict?.get("Subtype")?.as_name()
}

fn is_reply(dict: &Dictionary) -> bool {
    subtype(Some(dict)) != Some("Redact")
        && dict.get("IRT").is_some_and(|value| !value.is_null())
        && (dict.get("RT").is_none() || dict.get("RT").and_then(Object::as_name) == Some("R"))
}

fn is_typed_file_spec(dict: &Dictionary) -> bool {
    dict.get("Type").and_then(Object::as_name) == Some("Filespec")
}

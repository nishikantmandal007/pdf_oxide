use super::{Container, OptionalContent, StructureElement, TraceValue, Visibility};
use crate::maya::stream::{default_appearance, rect_entry, resolve, ContentStream};
use crate::object::{Object, ObjectRef};
use crate::optional_content::decode_pdf_text_string;
use crate::{Error, PdfDocument, Result};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

const MAX_DEPTH: usize = 32;
type Dict = HashMap<String, Object>;

fn invalid(context: &str) -> Error {
    Error::InvalidPdf(format!("page trace: invalid {context}"))
}

fn dict(value: &Object) -> Result<&Dict> {
    value.as_dict().ok_or_else(|| invalid("dictionary"))
}

fn resolved(document: &PdfDocument, value: &Object) -> Result<Object> {
    Ok(resolve(document, value)?.0)
}

fn entry(document: &PdfDocument, owner: &Dict, key: &str) -> Result<Option<Object>> {
    owner.get(key).map(|v| resolved(document, v)).transpose()
}

fn integer(document: &PdfDocument, value: &Object, context: &str) -> Result<i64> {
    resolved(document, value)?.as_integer().ok_or_else(|| invalid(context))
}

fn entries(document: &PdfDocument, value: &Object, context: &str) -> Result<Vec<Object>> {
    match resolved(document, value)? {
        Object::Array(items) => Ok(items),
        _ => Err(invalid(context)),
    }
}

fn text(value: &Object) -> Result<String> {
    value.as_string().map(decode_pdf_text_string).ok_or_else(|| invalid("text string"))
}

pub(in crate::maya) fn properties(
    document: &PdfDocument,
    stream: &ContentStream,
    value: &Object,
) -> Result<(Option<String>, Object)> {
    match value {
        Object::Name(name) => {
            // Keep the resource's indirect identity for optional-content membership.
            let category = entry(document, &stream.resources, "Properties")?
                .ok_or_else(|| invalid("/Properties resource category"))?;
            let property = dict(&category)?.get(name).cloned()
                .ok_or_else(|| invalid(&format!("/Properties resource /{name}")))?;
            Ok((Some(name.clone()), property))
        },
        Object::Dictionary(_) => Ok((None, value.clone())),
        _ => Err(invalid("marked-content properties")),
    }
}

pub(in crate::maya) struct TraceMetadata {
    parent_tree: Option<Object>,
    parents: HashMap<i64, Option<Vec<Object>>>,
    structures: HashMap<(i64, usize), Option<Arc<StructureElement>>>,
    oc_config: Option<Object>,
    oc_cache: HashMap<ObjectRef, OptionalContent>,
    oc_visibility: Option<OcConfiguration>,
}

impl TraceMetadata {
    pub(in crate::maya) fn read(document: &PdfDocument, page: usize) -> Result<(Self, Vec<Container>)> {
        let catalog = document.catalog()?;
        let catalog = dict(&catalog)?;
        let root = entry(document, catalog, "StructTreeRoot")?;
        let page = document.get_page(page)?;
        let containers = containers(document, dict(&page)?, catalog.get("AcroForm"))?;
        Ok((Self {
            parent_tree: root.as_ref().map(dict).transpose()?.and_then(|d| d.get("ParentTree")).cloned(),
            parents: HashMap::new(),
            structures: HashMap::new(),
            oc_config: entry(document, catalog, "OCProperties")?,
            oc_cache: HashMap::new(),
            oc_visibility: None,
        }, containers))
    }

    pub(in crate::maya) fn namespace(document: &PdfDocument, stream: &ContentStream) -> Result<Option<i64>> {
        stream.struct_parents.as_ref().map(|v| {
            let key = integer(document, v, "/StructParents")?;
            (key >= 0).then_some(key).ok_or_else(|| invalid("/StructParents"))
        }).transpose()
    }

    pub(in crate::maya) fn mark_properties(
        document: &PdfDocument,
        property: &Object,
    ) -> Result<(Option<usize>, Object)> {
        let value = resolved(document, property)?;
        let id = dict(&value)?.get("MCID").map(|v| {
            usize::try_from(integer(document, v, "/MCID")?).map_err(|_| invalid("/MCID"))
        }).transpose()?;
        Ok((id, value))
    }

    pub(in crate::maya) fn structure(
        &mut self,
        document: &PdfDocument,
        namespace: Option<i64>,
        mcid: Option<usize>,
    ) -> Result<Option<Arc<StructureElement>>> {
        let (Some(key), Some(mcid), Some(tree)) = (namespace, mcid, &self.parent_tree) else {
            return Ok(None);
        };
        if let Some(structure) = self.structures.get(&(key, mcid)) {
            return Ok(structure.clone());
        }
        let parents = match self.parents.entry(key) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let parents = number_tree(document, tree, key, 0)?
                    .map(|value| entries(document, &value, "/ParentTree MCID array")).transpose()?;
                entry.insert(parents)
            },
        };
        let structure = parents.as_ref().and_then(|parents| parents.get(mcid))
            .map(|value| structure_element(document, value)).transpose()?.flatten();
        self.structures.insert((key, mcid), structure.clone());
        Ok(structure)
    }

    pub(in crate::maya) fn optional(
        &mut self,
        document: &PdfDocument,
        value: &Object,
    ) -> Result<OptionalContent> {
        let (resolved, reference) = resolve(document, value)?;
        if let Some(cached) = reference.and_then(|r| self.oc_cache.get(&r)) {
            return Ok(cached.clone());
        }
        let dictionary = dict(&resolved)?;
        let kind = entry(document, dictionary, "Type")?;
        let kind = kind.as_ref().and_then(Object::as_name).ok_or_else(|| invalid("optional-content /Type"))?;
        let name = entry(document, dictionary, "Name")?.as_ref().map(text).transpose()?;
        let config = match &self.oc_visibility {
            Some(config) => config,
            None => self.oc_visibility.insert(OcConfiguration::read(document, self.oc_config.as_ref())?),
        };
        let default_visible = config.visible(document, value, 0)?;
        let membership = OptionalContent { object: reference, name, kind: kind.to_string(), default_visible };
        if let Some(reference) = reference {
            self.oc_cache.insert(reference, membership.clone());
        }
        Ok(membership)
    }
}

fn number_tree(document: &PdfDocument, tree: &Object, key: i64, depth: usize) -> Result<Option<Object>> {
    if depth == MAX_DEPTH {
        return Err(invalid("/ParentTree depth or cycle"));
    }
    let node = resolved(document, tree)?;
    let node = dict(&node)?;
    if let Some(limits) = node.get("Limits") {
        let limits = entries(document, limits, "/ParentTree /Limits")?;
        let [low, high] = limits.as_slice() else { return Err(invalid("/ParentTree /Limits")) };
        if key < integer(document, low, "/Limits")? || key > integer(document, high, "/Limits")? {
            return Ok(None);
        }
    }
    match (node.get("Nums"), node.get("Kids")) {
        (Some(nums), None) => {
            let nums = entries(document, nums, "/ParentTree /Nums")?;
            if nums.len() % 2 != 0 {
                return Err(invalid("/ParentTree /Nums"));
            }
            let mut found = None;
            for pair in nums.chunks_exact(2) {
                let [id, value] = pair else { return Err(invalid("/ParentTree /Nums")) };
                if integer(document, id, "/ParentTree key")? == key && found.replace(value.clone()).is_some() {
                    return Err(invalid("duplicate /ParentTree key"));
                }
            }
            Ok(found)
        },
        (None, Some(kids)) => {
            let mut found = None;
            for child in entries(document, kids, "/ParentTree /Kids")? {
                if let Some(value) = number_tree(document, &child, key, depth + 1)? {
                    if found.replace(value).is_some() {
                        return Err(invalid("duplicate /ParentTree key"));
                    }
                }
            }
            Ok(found)
        },
        _ => Err(invalid("/ParentTree node")),
    }
}

fn structure_element(document: &PdfDocument, value: &Object) -> Result<Option<Arc<StructureElement>>> {
    let (value, object) = resolve(document, value)?;
    if matches!(value, Object::Null) {
        return Ok(None);
    }
    let node = dict(&value)?;
    let role = entry(document, node, "S")?;
    let element_type = role.as_ref().and_then(Object::as_name).ok_or_else(|| invalid("structure element /S"))?.to_string();
    let mut attributes = Vec::new();
    if let Some(value) = entry(document, node, "A")? {
        let items = match value {
            Object::Array(items) => items,
            value => vec![value],
        };
        for item in items {
            let item = resolved(document, &item)?;
            if !matches!(item, Object::Integer(_)) {
                attributes.push(trace_dictionary(document, dict(&item)?, 0)?);
            }
        }
    }
    Ok(Some(Arc::new(StructureElement { object, element_type, attributes })))
}

fn trace_dictionary(document: &PdfDocument, value: &Dict, depth: usize) -> Result<BTreeMap<String, TraceValue>> {
    let ordered = value.iter().collect::<BTreeMap<_, _>>();
    ordered.into_iter().map(|(k, v)| Ok((k.clone(), trace_value(document, v, depth + 1)?))).collect()
}

fn trace_value(document: &PdfDocument, value: &Object, depth: usize) -> Result<TraceValue> {
    if depth >= MAX_DEPTH {
        return Err(invalid("metadata depth or cycle"));
    }
    Ok(match resolved(document, value)? {
        Object::Null => TraceValue::Null,
        Object::Boolean(b) => TraceValue::Boolean(b),
        Object::Integer(n) => TraceValue::Integer(n),
        Object::Real(n) if n.is_finite() => TraceValue::Real(n),
        Object::String(s) => TraceValue::String(decode_pdf_text_string(&s)),
        Object::Name(n) => TraceValue::Name(n),
        Object::Array(items) => TraceValue::Array(items.iter().map(|v| trace_value(document, v, depth + 1)).collect::<Result<_>>()?),
        Object::Dictionary(d) => TraceValue::Dictionary(trace_dictionary(document, &d, depth)?),
        Object::Stream { dict, .. } => TraceValue::Dictionary(trace_dictionary(document, &dict, depth)?),
        _ => return Err(invalid("metadata value")),
    })
}

fn containers(document: &PdfDocument, page: &Dict, acro_form: Option<&Object>) -> Result<Vec<Container>> {
    let mut output = Vec::new();
    let Some(annots) = page.get("Annots") else { return Ok(output) };
    let acro_form = acro_form.map(|value| resolved(document, value)).transpose()?;
    let defaults = acro_form.as_ref().map(dict).transpose()?;
    for (annotation_index, item) in entries(document, annots, "/Annots")?.into_iter().enumerate() {
        let (value, object) = resolve(document, &item)?;
        let annot = dict(&value)?;
        let subtype = entry(document, annot, "Subtype")?;
        let Some(kind @ ("Widget" | "FreeText")) = subtype.as_ref().and_then(Object::as_name) else { continue };
        let rect = rect_entry(document, annot, "Rect")?.ok_or_else(|| invalid("annotation /Rect"))?;
        let mut parents = Vec::new();
        if kind == "Widget" {
            let mut seen: HashSet<_> = object.into_iter().collect();
            let mut current = annot;
            while let Some(parent) = current.get("Parent") {
                let (value, reference) = resolve(document, parent)?;
                if parents.len() == MAX_DEPTH || reference.is_some_and(|r| !seen.insert(r)) {
                    return Err(invalid("field parent depth or cycle"));
                }
                parents.push(dict(&value)?.clone());
                current = parents.last().ok_or_else(|| invalid("field parent"))?;
            }
        }
        let chain = || std::iter::once(annot).chain(parents.iter());
        let field = |key| chain().find_map(|d| d.get(key));
        let layout = |key| field(key).or_else(|| (kind == "Widget").then(|| defaults.and_then(|d| d.get(key))).flatten());
        let int = |value: Option<&Object>, key| value.map(|v| integer(document, v, key)).transpose();
        let quadding = int(layout("Q"), "/Q")?;
        if quadding.is_some_and(|q| !(0..=2).contains(&q)) {
            return Err(invalid("/Q"));
        }
        let default_appearance = layout("DA").map(|value| {
            let value = resolved(document, value)?;
            let bytes = value.as_string().ok_or_else(|| invalid("/DA string"))?;
            default_appearance(bytes.to_vec())
        }).transpose()?;
        let appearance_characteristics = entry(document, annot, "MK")?.as_ref()
            .map(|value| trace_dictionary(document, dict(value)?, 0)).transpose()?;
        let mut names = chain().filter_map(|d| d.get("T")).map(|v| text(&resolved(document, v)?)).collect::<Result<Vec<_>>>()?;
        names.reverse();
        output.push(Container {
            kind: kind.to_string(),
            annotation_index,
            object,
            rect,
            quadding,
            default_appearance,
            field_flags: int(field("Ff"), "/Ff")?,
            max_len: int(field("MaxLen"), "/MaxLen")?,
            appearance_characteristics,
            field_name: (kind == "Widget" && !names.is_empty()).then(|| names.join(".")),
        });
    }
    Ok(output)
}

#[derive(Default)]
struct OcConfiguration {
    base_off: bool,
    overrides: HashMap<ObjectRef, bool>,
}

impl OcConfiguration {
    fn read(document: &PdfDocument, properties: Option<&Object>) -> Result<Self> {
        let mut config = Self::default();
        let Some(properties) = properties else { return Ok(config) };
        let Some(value) = entry(document, dict(properties)?, "D")? else { return Ok(config) };
        let defaults = dict(&value)?;
        if let Some(base) = entry(document, defaults, "BaseState")? {
            config.base_off = match base.as_name() {
                Some("OFF") => true,
                Some("ON" | "Unchanged") => false,
                _ => return Err(invalid("optional-content /BaseState")),
            };
        }
        for (key, on) in [("ON", true), ("OFF", false)] {
            if let Some(items) = defaults.get(key) {
                for item in entries(document, items, key)? {
                    let (_, reference) = resolve(document, &item)?;
                    let reference = reference.ok_or_else(|| invalid("optional-content group reference"))?;
                    if config.overrides.insert(reference, on).is_some_and(|old| old != on) {
                        return Err(invalid("conflicting optional-content group states"));
                    }
                }
            }
        }
        if let Some(applications) = defaults.get("AS") {
            for item in entries(document, applications, "/AS")? {
                let application = resolved(document, &item)?;
                let application = dict(&application)?;
                if entry(document, application, "Event")?.as_ref().and_then(Object::as_name) != Some("View") {
                    continue;
                }
                let categories = application.get("Category").ok_or_else(|| invalid("/AS /Category"))?;
                let categories = entries(document, categories, "/AS /Category")?;
                if !categories.iter().any(|category| category.as_name() == Some("View")) {
                    continue;
                }
                let groups = application.get("OCGs").or(dict(properties)?.get("OCGs"));
                if let Some(groups) = groups {
                    for group in entries(document, groups, "/OCGs")? {
                        let (group, reference) = resolve(document, &group)?;
                        let reference = reference.ok_or_else(|| invalid("optional-content group reference"))?;
                        if let Some(usage) = entry(document, dict(&group)?, "Usage")? {
                            if let Some(view) = entry(document, dict(&usage)?, "View")? {
                                if let Some(state) = entry(document, dict(&view)?, "ViewState")? {
                                    let on = match state.as_name() {
                                        Some("ON") => true,
                                        Some("OFF") => false,
                                        _ => return Err(invalid("/ViewState")),
                                    };
                                    config.overrides.insert(reference, on);
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(config)
    }

    fn visible(&self, document: &PdfDocument, value: &Object, depth: usize) -> Result<bool> {
        if depth == MAX_DEPTH {
            return Err(invalid("optional-content depth or cycle"));
        }
        let (value, reference) = resolve(document, value)?;
        if let Object::Array(items) = &value {
            let [operator, operands @ ..] = items.as_slice() else { return Err(invalid("/VE expression")) };
            let values = operands.iter().map(|value| self.visible(document, value, depth + 1))
                .collect::<Result<Vec<_>>>()?;
            return match operator.as_name() {
                Some("Not") if values.len() == 1 => Ok(!values[0]),
                Some("And") if values.len() >= 2 => Ok(values.into_iter().all(|v| v)),
                Some("Or") if values.len() >= 2 => Ok(values.into_iter().any(|v| v)),
                _ => Err(invalid("/VE expression")),
            };
        }
        let node = dict(&value)?;
        match entry(document, node, "Type")?.as_ref().and_then(Object::as_name) {
            Some("OCG") => Ok(reference.and_then(|r| self.overrides.get(&r).copied()).unwrap_or(!self.base_off)),
            Some("OCMD") => {
                if let Some(expression) = node.get("VE") {
                    return self.visible(document, expression, depth + 1);
                }
                let groups = match node.get("OCGs") {
                    None => Vec::new(),
                    Some(groups) => match resolved(document, groups)? {
                        Object::Array(items) => items,
                        _ => vec![groups.clone()],
                    },
                };
                let values = groups.iter().map(|g| self.visible(document, g, depth + 1)).collect::<Result<Vec<_>>>()?;
                if values.is_empty() {
                    return Ok(true);
                }
                match entry(document, node, "P")?.as_ref().and_then(Object::as_name).unwrap_or("AnyOn") {
                    "AnyOn" => Ok(values.into_iter().any(|v| v)),
                    "AnyOff" => Ok(values.into_iter().any(|v| !v)),
                    "AllOn" => Ok(values.into_iter().all(|v| v)),
                    "AllOff" => Ok(values.into_iter().all(|v| !v)),
                    _ => Err(invalid("optional-content /P")),
                }
            },
            _ => Err(invalid("optional-content /Type")),
        }
    }
}

pub(in crate::maya) fn graphics_state(
    document: &PdfDocument,
    state: &Object,
    visibility: &mut Visibility,
    line_width: &mut f32,
) -> Result<()> {
    let state = dict(state)?;
    for (key, alpha) in [("ca", &mut visibility.fill_alpha), ("CA", &mut visibility.stroke_alpha)] {
        if let Some(value) = entry(document, state, key)? {
            *alpha = number(&value, key)?;
            if !(0.0..=1.0).contains(alpha) {
                return Err(invalid(key));
            }
        }
    }
    if let Some(value) = entry(document, state, "LW")? {
        *line_width = number(&value, "/LW")?;
        if *line_width < 0.0 {
            return Err(invalid("/LW"));
        }
    }
    if let Some(value) = entry(document, state, "SMask")? {
        visibility.soft_mask = match value {
            Object::Name(name) if name == "None" => false,
            Object::Dictionary(mask) if mask.contains_key("G") => true,
            _ => return Err(invalid("/SMask")),
        };
    }
    if let Some(value) = entry(document, state, "BM")? {
        let values = match value {
            Object::Array(items) if !items.is_empty() => items,
            name @ Object::Name(_) => vec![name],
            _ => return Err(invalid("/BM")),
        };
        visibility.blend_modes = values.iter().map(|item| {
            resolved(document, item)?.as_name().map(str::to_string).ok_or_else(|| invalid("/BM"))
        }).collect::<Result<_>>()?;
    }
    Ok(())
}

fn number(value: &Object, context: &str) -> Result<f32> {
    let n = match value {
        Object::Integer(n) => *n as f32,
        Object::Real(n) => *n as f32,
        _ => return Err(invalid(context)),
    };
    n.is_finite().then_some(n).ok_or_else(|| invalid(context))
}

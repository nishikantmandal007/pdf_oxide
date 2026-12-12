//! Strict parsing of decoded page content and Forms invoked by `Do`.
//!
//! Each stream must balance `q/Q`, `BT/ET`, and `BX/EX` exactly. A Form starts
//! with its own balance, and the page's Contents array is one logical stream.
//! Unknown operators, including those in compatibility sections, fail closed.
//! Only PDF whitespace and comments may occur between parsed operators.
//! The operator cap applies across all Form invocations. At most 32 Forms may
//! be nested, and the total decoded content per page is limited to 256 MiB.

mod filters;
mod syntax;

use std::collections::HashMap;
use std::ops::Range;

use crate::content::parser::{build_operator, effective_max_operators};
use crate::content::{Matrix, Operator};
use crate::lexer::{token, Token};
use crate::object::{Object, ObjectRef};
use crate::parser::parse_dictionary;
use crate::{Error, PdfDocument, Result};

use filters::{decode_error, decode_params, filter_list, Filter, MAX_CONTENT_BYTES};
use syntax::{error, valid_operands, whitespace, Cursor, MAX_NESTING};

type Dictionary = HashMap<String, Object>;

/// Byte and operator counts across the page stream and every invoked Form.
/// Repeated invocations contribute separately.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PageContentReport {
    /// Number of parsed operators. Each BI/ID/EI sequence counts as one.
    pub operator_count: usize,
    /// Sum of the lengths of the decoded streams.
    pub bytes: usize,
    /// Sum of parser cursor positions at the end of each stream, including trivia.
    pub bytes_consumed: usize,
}

impl PageContentReport {
    /// Whether every decoded content byte was consumed.
    pub fn coverage_ok(&self) -> bool {
        self.bytes_consumed == self.bytes
    }
}

/// A parsed page and its content coverage.
#[derive(Debug)]
pub struct PageContent {
    /// The concatenated page content, with nested Form invocations.
    pub stream: ContentStream,
    /// Coverage across the page stream and invoked Forms.
    pub report: PageContentReport,
}

/// Decoded bytes and source locations in a single logical content stream.
#[derive(Debug)]
pub struct ContentStream {
    /// Decoded bytes in their original order.
    pub bytes: Vec<u8>,
    /// Ranges of the original decoded streams within `bytes`.
    pub parts: Vec<ContentPart>,
    /// Parsed operators in source order.
    pub operators: Vec<SpannedOperator>,
    /// Forms invoked in operator order.
    pub forms: Vec<FormInvocation>,
    /// Resources in scope for this stream.
    pub resources: Dictionary,
    // Structure namespace and optional-content memberships of the owning object.
    pub(super) struct_parents: Option<Object>,
    pub(super) optional_content: Vec<Object>,
    /// Final parser offset, including any trailing trivia.
    pub bytes_consumed: usize,
}

/// One component of a decoded content stream.
#[derive(Debug)]
pub struct ContentPart {
    /// The stream's indirect reference, if it has one.
    pub object: Option<ObjectRef>,
    /// Half-open byte range in the logical content stream.
    pub range: Range<usize>,
}

/// An operator with source ranges in its enclosing logical content stream.
#[derive(Debug)]
pub struct SpannedOperator {
    /// Parsed operator.
    pub operator: Operator,
    /// Half-open range from the first operand or operator token to the end of
    /// the operator token. For inline images this covers BI through EI.
    pub range: Range<usize>,
    /// Half-open ranges of literal and hex string tokens, including delimiters,
    /// in source order. Covers strings nested inside array and dictionary operands.
    pub strings: Vec<Range<usize>>,
    /// Byte positions of the data and delimiters when this operator is BI.
    pub inline_image: Option<InlineImageRanges>,
}

/// Exact locations within an inline image operator.
#[derive(Debug)]
pub struct InlineImageRanges {
    /// Range of the BI token.
    pub bi: Range<usize>,
    /// Range of the ID token.
    pub id: Range<usize>,
    /// Encoded image bytes, excluding the ID and EI separators.
    pub data: Range<usize>,
    /// Range of the EI token.
    pub ei: Range<usize>,
}

/// How a nested content stream is invoked from its parent stream or page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SurfaceKind {
    /// Form XObject invoked by `Do`.
    Form,
    /// Tiling Pattern (`PatternType 1`) selected by `scn` or `SCN`.
    Pattern {
        /// `true` for `SCN` (stroke), `false` for `scn` (fill).
        stroke: bool,
    },
    /// Soft-mask transparency group (`/ExtGState` `/SMask` `/G`) selected by `gs`.
    SoftMask {
        /// Name of the `/ExtGState` resource in the parent stream's `/Resources`.
        gs_name: String,
    },
    /// Type 3 font `/CharProcs` stream executed by a text-showing glyph.
    CharProc {
        /// Zero-based glyph ordinal within the invoking show operator.
        glyph_index: usize,
        /// Show-string index within the operator (`TJ` element index, else `0`).
        string: usize,
        /// Byte offset of the character code within that show string.
        offset: usize,
        /// Indirect reference to the Type 3 font dictionary, if indirect.
        font_object: Option<ObjectRef>,
        /// Resource name used by `Tf`, or `None` when set via `ExtGState /Font`.
        font_resource: Option<String>,
        /// Glyph name in the Type 3 font's `/CharProcs`.
        glyph_name: String,
    },
    /// Page annotation `/AP` appearance stream (ISO 32000-1 §12.5.5).
    Annotation {
        /// Index of the annotation in the page's `/Annots` array.
        annot_index: usize,
        /// Indirect reference to the annotation dictionary, if indirect.
        annot_object: Option<ObjectRef>,
        /// Key path inside `/AP`, e.g. `["N"]` or `["R", "Roll"]`.
        ap_path: Vec<String>,
    },
}

/// A single execution site of a Form XObject or nested content surface.
#[derive(Debug)]
pub struct FormInvocation {
    /// Index of the invoking operator in its parent's operator list, or
    /// `parent.operators.len() + slot` for page annotation appearances.
    pub operator_index: usize,
    /// Kind of nested content surface.
    pub kind: SurfaceKind,
    /// The nested stream object, when it is an indirect object.
    pub object: Option<ObjectRef>,
    /// Transform mapping the surface's coordinate system to the invoking user space.
    pub matrix: Matrix,
    /// The surface's `/BBox` in its own coordinate space (`[left, bottom, right, top]`),
    /// normalized so `x0 <= x1` and `y0 <= y1`, used for the implicit clip (§8.10.1).
    pub bbox: Option<[f32; 4]>,
    /// Decoded content with ranges relative to that surface.
    pub stream: ContentStream,
}

impl FormInvocation {
    /// Append this invocation's steps to a glyph execution path.
    pub fn push_path(&self, path: &mut Vec<usize>) {
        path.push(self.operator_index);
        if let SurfaceKind::CharProc { glyph_index, .. } = self.kind {
            path.push(glyph_index);
        }
    }

    /// Pop this invocation's steps from a glyph execution path.
    pub fn pop_path(&self, path: &mut Vec<usize>) {
        if matches!(self.kind, SurfaceKind::CharProc { .. }) {
            path.pop();
        }
        path.pop();
    }

    /// Build the child execution path for this invocation.
    pub fn child_path(&self, parent: &[usize]) -> Vec<usize> {
        let mut path = parent.to_vec();
        self.push_path(&mut path);
        path
    }
}

#[derive(Clone)]
struct Type3Context {
    font_object: Option<ObjectRef>,
    font_resource: Option<String>,
    resources: Option<Dictionary>,
    char_procs: Dictionary,
    base_encoding: String,
    differences: HashMap<u8, String>,
}

impl Type3Context {
    fn glyph_name(&self, byte: u8) -> Option<&str> {
        self.differences
            .get(&byte)
            .map(String::as_str)
            .or_else(|| super::standard_fonts::encoding(&self.base_encoding, byte))
    }
}

pub(crate) fn read_resource_content(
    document: &PdfDocument,
    value: Object,
    reference: Option<ObjectRef>,
    inherited: &Dictionary,
) -> Result<ContentStream> {
    let dict = value.as_dict().ok_or_else(|| decode_error("expected a resource stream"))?;
    let resources = resources(document, dict)?;
    let mut reader = Reader {
        document,
        page_resources: inherited,
        active_forms: Vec::new(),
        operator_cap: effective_max_operators(),
        report: PageContentReport::default(),
    };
    reader.form(value, reference, resources.as_ref(), None, 0)
}

impl PageContent {
    pub(super) fn read(document: &PdfDocument, page: usize) -> Result<Self> {
        let page_object = document.get_page(page)?;
        let dict = dictionary(&page_object, "page")?;
        let page_resources = resources(document, dict)?.unwrap_or_default();
        let mut reader = Reader {
            document,
            page_resources: &page_resources,
            active_forms: Vec::new(),
            operator_cap: effective_max_operators(),
            report: PageContentReport::default(),
        };
        reader.read_page(dict, &page_resources).map_err(|err| {
            Error::InvalidPdf(format!("page {page} strict content: {err}"))
        })
    }
}

struct Reader<'a> {
    document: &'a PdfDocument,
    page_resources: &'a Dictionary,
    active_forms: Vec<Option<ObjectRef>>,
    operator_cap: usize,
    report: PageContentReport,
}

impl Reader<'_> {
    fn read_page(&mut self, page: &Dictionary, resources: &Dictionary) -> Result<PageContent> {
        let mut bytes = Vec::new();
        let mut parts = Vec::new();
        if let Some(contents) = page.get("Contents") {
            let (resolved, object) = resolve(self.document, contents)?;
            match resolved {
                Object::Null if object.is_none() => {},
                Object::Array(items) => {
                    for item in items {
                        let (stream, object) = resolve(self.document, &item)?;
                        self.append_stream(&mut bytes, &mut parts, stream, object)?;
                    }
                },
                stream => self.append_stream(&mut bytes, &mut parts, stream, object)?,
            }
        }
        let mut stream = self.parse(bytes, parts, resources, None)?;
        stream.struct_parents = page.get("StructParents").cloned();
        self.read_annotations(page, &mut stream)?;
        Ok(PageContent { stream, report: self.report })
    }

    fn read_annotations(&mut self, page: &Dictionary, stream: &mut ContentStream) -> Result<()> {
        let Some(annots) = page.get("Annots") else { return Ok(()) };
        let (annots, _) = resolve(self.document, annots)?;
        let Object::Array(items) = annots else { return Ok(()) };
        let mut ap_slot = 0usize;
        for (annot_index, item) in items.iter().enumerate() {
            let (annot_val, annot_ref) = resolve(self.document, item)?;
            let Some(annot_dict) = annot_val.as_dict() else { continue };
            let rect = rect_entry(self.document, annot_dict, "Rect")?;
            let Some(ap_entry) = annot_dict.get("AP") else { continue };
            let (ap_val, _) = resolve(self.document, ap_entry)?;
            let Some(ap_dict) = ap_val.as_dict() else { continue };
            for key in ["N", "R", "D"] {
                let Some(entry_val) = ap_dict.get(key) else { continue };
                let (val, obj_ref) = resolve(self.document, entry_val)?;
                match &val {
                    Object::Stream { dict, .. } => {
                        let form_resources = self::resources(self.document, dict)?;
                        let matrix = form_matrix(self.document, dict)?;
                        let bbox = rect_entry(self.document, dict, "BBox")?;
                        let aa = ap_matrix(matrix, bbox, rect);
                        let mut ap_stream = self.form(val.clone(), obj_ref, form_resources.as_ref(), None, 0)?;
                        ap_stream.optional_content.extend(annot_dict.get("OC").cloned());
                        stream.forms.push(FormInvocation {
                            operator_index: stream.operators.len() + ap_slot,
                            kind: SurfaceKind::Annotation {
                                annot_index,
                                annot_object: annot_ref,
                                ap_path: vec![key.to_string()],
                            },
                            object: obj_ref,
                            matrix: aa,
                            bbox,
                            stream: ap_stream,
                        });
                        ap_slot += 1;
                    },
                    Object::Dictionary(subdict) => {
                        let mut names: Vec<_> = subdict.keys().cloned().collect();
                        names.sort_unstable();
                        for state_name in names {
                            let Some(state_entry) = subdict.get(&state_name) else { continue };
                            let (st_val, st_ref) = resolve(self.document, state_entry)?;
                            if let Object::Stream { dict, .. } = &st_val {
                                let form_resources = self::resources(self.document, dict)?;
                                let matrix = form_matrix(self.document, dict)?;
                                let bbox = rect_entry(self.document, dict, "BBox")?;
                                let aa = ap_matrix(matrix, bbox, rect);
                                let mut ap_stream = self.form(st_val.clone(), st_ref, form_resources.as_ref(), None, 0)?;
                                ap_stream.optional_content.extend(annot_dict.get("OC").cloned());
                                stream.forms.push(FormInvocation {
                                    operator_index: stream.operators.len() + ap_slot,
                                    kind: SurfaceKind::Annotation {
                                        annot_index,
                                        annot_object: annot_ref,
                                        ap_path: vec![key.to_string(), state_name],
                                    },
                                    object: st_ref,
                                    matrix: aa,
                                    bbox,
                                    stream: ap_stream,
                                });
                                ap_slot += 1;
                            }
                        }
                    },
                    _ => {},
                }
            }
        }
        Ok(())
    }

    fn append_stream(
        &mut self,
        bytes: &mut Vec<u8>,
        parts: &mut Vec<ContentPart>,
        stream: Object,
        object: Option<ObjectRef>,
    ) -> Result<()> {
        if !bytes.is_empty() {
            // Parts divide only at token boundaries, so readers separate them
            // with whitespace; without it `ET` + `BT` would read as `ETBT`.
            bytes.push(b'\n');
            self.report.bytes += 1;
        }
        let start = bytes.len();
        let decoded = decode(self.document, stream, object)?;
        if decoded.len() > MAX_CONTENT_BYTES - self.report.bytes {
            return Err(decode_error("page content exceeds the decoded byte limit"));
        }
        self.report.bytes += decoded.len();
        // PDF 1.7 Table 30: "the effect shall be as if all of the streams in the
        // array were concatenated, in order, to form a single stream."
        bytes.extend_from_slice(&decoded);
        parts.push(ContentPart { object, range: start..bytes.len() });
        Ok(())
    }

    fn parse(
        &mut self,
        bytes: Vec<u8>,
        parts: Vec<ContentPart>,
        resources: &Dictionary,
        inherited_type3: Option<Type3Context>,
    ) -> Result<ContentStream> {
        let mut cursor = Cursor::new(&bytes);
        let mut operators = Vec::new();
        let mut forms = Vec::new();
        let mut balance = Balance::default();
        let mut active_type3 = inherited_type3;
        let mut type3_stack: Vec<Option<Type3Context>> = Vec::new();
        loop {
            cursor.trivia();
            let start = cursor.pos;
            if cursor.rest().is_empty() {
                break;
            }
            let (name, operands) = cursor.operation()?;
            if !valid_operands(name, &operands) {
                return Err(error(start, format!("invalid operands or unsupported operator {name}")));
            }
            self.report.operator_count += 1;
            if self.report.operator_count >= self.operator_cap {
                return Err(error(start, "content operator cap reached"));
            }
            balance.apply(name, start)?;
            let op_index = operators.len();
            let (operator, inline_image) = if name == "BI" {
                let (operator, ranges) = self.inline_image(&mut cursor, start, resources)?;
                (operator, Some(ranges))
            } else {
                let operator = build_operator(name, operands);
                match &operator {
                    Operator::SaveState => type3_stack.push(active_type3.clone()),
                    Operator::RestoreState => active_type3 = type3_stack.pop().flatten(),
                    _ => {},
                }
                if let Some(invocation) = self.validate_resource(&operator, resources, &mut active_type3, op_index, start)? {
                    forms.push(invocation);
                }
                if let Some(t3) = &active_type3 {
                    self.char_procs(&operator, t3, resources, op_index, start, &mut forms)?;
                }
                (operator, None)
            };
            operators.push(SpannedOperator {
                operator,
                range: start..cursor.pos,
                strings: std::mem::take(&mut cursor.strings),
                inline_image,
            });
        }
        balance.finish(cursor.pos)?;
        let bytes_consumed = cursor.pos;
        self.report.bytes_consumed += bytes_consumed;
        Ok(ContentStream { bytes, parts, operators, forms, resources: resources.clone(), struct_parents: None, optional_content: Vec::new(), bytes_consumed })
    }

    fn char_procs(
        &mut self,
        operator: &Operator,
        t3: &Type3Context,
        parent_resources: &Dictionary,
        op_index: usize,
        offset: usize,
        forms: &mut Vec<FormInvocation>,
    ) -> Result<()> {
        let mut glyph_index = 0usize;
        let mut visit_bytes = |string_idx: usize, bytes: &[u8]| -> Result<()> {
            for (byte_off, &byte) in bytes.iter().enumerate() {
                let idx = glyph_index;
                glyph_index += 1;
                let Some(glyph_name) = t3.glyph_name(byte) else { continue };
                let Some(proc_entry) = t3.char_procs.get(glyph_name) else { continue };
                let (proc_val, proc_ref) = resolve(self.document, proc_entry)
                    .map_err(|err| error(offset, err.to_string()))?;
                if matches!(proc_val, Object::Stream { .. }) {
                    let cp_resources = t3.resources.as_ref().unwrap_or(parent_resources);
                    let cp_stream = self.form(proc_val, proc_ref, Some(cp_resources), None, offset)?;
                    forms.push(FormInvocation {
                        operator_index: op_index,
                        kind: SurfaceKind::CharProc {
                            glyph_index: idx,
                            string: string_idx,
                            offset: byte_off,
                            font_object: t3.font_object,
                            font_resource: t3.font_resource.clone(),
                            glyph_name: glyph_name.to_string(),
                        },
                        object: proc_ref,
                        matrix: Matrix::identity(),
                        bbox: None,
                        stream: cp_stream,
                    });
                }
            }
            Ok(())
        };
        match operator {
            Operator::Tj { text } | Operator::Quote { text } | Operator::DoubleQuote { text, .. } => {
                visit_bytes(0, text)?;
            },
            Operator::TJ { array } => {
                for (element, item) in array.iter().enumerate() {
                    if let crate::content::TextElement::String(text) = item {
                        visit_bytes(element, text)?;
                    }
                }
            },
            _ => {},
        }
        Ok(())
    }

    fn load_type3_context(
        &self,
        font_dict: &Dictionary,
        font_object: Option<ObjectRef>,
        font_resource: Option<String>,
    ) -> Result<Option<Type3Context>> {
        if font_dict.get("Subtype").and_then(Object::as_name) != Some("Type3") {
            return Ok(None);
        }
        let Some(cp_obj) = font_dict.get("CharProcs") else { return Ok(None) };
        let Object::Dictionary(char_procs) = resolve(self.document, cp_obj)?.0 else {
            return Ok(None);
        };
        let font_resources = self::resources(self.document, font_dict)?;
        let mut base_encoding = "StandardEncoding".to_string();
        let mut differences = HashMap::new();
        if let Some(enc_obj) = font_dict.get("Encoding") {
            match resolve(self.document, enc_obj)?.0 {
                Object::Name(name) => base_encoding = name,
                Object::Dictionary(enc_dict) => {
                    if let Some(base) = enc_dict.get("BaseEncoding").and_then(Object::as_name) {
                        base_encoding = base.to_string();
                    }
                    if let Some(diff_obj) = enc_dict.get("Differences") {
                        if let Object::Array(items) = resolve(self.document, diff_obj)?.0 {
                            let mut code = 0u32;
                            for item in &items {
                                match resolve(self.document, item)?.0 {
                                    Object::Integer(n) if (0..=255).contains(&n) => code = n as u32,
                                    Object::Name(name) if code <= 255 => {
                                        differences.insert(code as u8, name);
                                        code += 1;
                                    },
                                    _ => {},
                                }
                            }
                        }
                    }
                },
                _ => {},
            }
        }
        Ok(Some(Type3Context {
            font_object,
            font_resource,
            resources: font_resources,
            char_procs,
            base_encoding,
            differences,
        }))
    }

    fn validate_resource(
        &mut self,
        operator: &Operator,
        resources: &Dictionary,
        active_type3: &mut Option<Type3Context>,
        operator_index: usize,
        offset: usize,
    ) -> Result<Option<FormInvocation>> {
        let (category, name) = match operator {
            Operator::Do { name } => ("XObject", name.as_str()),
            Operator::Tf { font, .. } => ("Font", font.as_str()),
            Operator::SetExtGState { dict_name } => ("ExtGState", dict_name.as_str()),
            Operator::PaintShading { name } => ("Shading", name.as_str()),
            Operator::SetFillColorN { name: Some(name), .. }
            | Operator::SetStrokeColorN { name: Some(name), .. } => ("Pattern", name.as_str()),
            _ => return Ok(None),
        };
        let (value, reference) = named_resource(self.document, resources, category, name)
            .map_err(|err| error(offset, err.to_string()))?;
        match (category, &value) {
            ("XObject", Object::Stream { dict, .. }) => {
                let subtype = dict.get("Subtype").ok_or_else(|| error(offset, "XObject has no /Subtype"))?;
                match resolve(self.document, subtype)?.0.as_name() {
                    Some("Image") => Ok(None),
                    Some("Form") => {
                        let form_resources = self::resources(self.document, dict)?;
                        let matrix = form_matrix(self.document, dict).map_err(|err| error(offset, err.to_string()))?;
                        let bbox = rect_entry(self.document, dict, "BBox").map_err(|err| error(offset, err.to_string()))?;
                        let stream = self.form(value.clone(), reference, form_resources.as_ref(), active_type3.clone(), offset)?;
                        Ok(Some(FormInvocation {
                            operator_index,
                            kind: SurfaceKind::Form,
                            object: reference,
                            matrix,
                            bbox,
                            stream,
                        }))
                    },
                    _ => Err(error(offset, format!("unsupported subtype for XObject /{name}"))),
                }
            },
            ("Pattern", Object::Stream { dict, .. }) => {
                let ptype = dict.get("PatternType")
                    .map(|v| resolve(self.document, v))
                    .transpose()
                    .map_err(|err| error(offset, err.to_string()))?
                    .and_then(|(v, _)| v.as_integer());
                if ptype != Some(1) {
                    return Err(error(offset, format!("unsupported /Pattern stream /{name}")));
                }
                let pat_resources = self::resources(self.document, dict)?;
                let matrix = form_matrix(self.document, dict).map_err(|err| error(offset, err.to_string()))?;
                let bbox = rect_entry(self.document, dict, "BBox").map_err(|err| error(offset, err.to_string()))?;
                let stream = self.form(value.clone(), reference, pat_resources.as_ref(), None, offset)?;
                let stroke = matches!(operator, Operator::SetStrokeColorN { .. });
                Ok(Some(FormInvocation {
                    operator_index,
                    kind: SurfaceKind::Pattern { stroke },
                    object: reference,
                    matrix,
                    bbox,
                    stream,
                }))
            },
            ("Pattern", Object::Dictionary(_)) => Ok(None),
            ("Font", Object::Dictionary(font_dict)) => {
                *active_type3 = self.load_type3_context(font_dict, reference, Some(name.to_string()))
                    .map_err(|err| error(offset, err.to_string()))?;
                Ok(None)
            },
            ("ExtGState", Object::Dictionary(gs_dict)) => {
                if let Some(font_entry) = gs_dict.get("Font") {
                    if let Object::Array(items) = resolve(self.document, font_entry)
                        .map_err(|err| error(offset, err.to_string()))?.0
                    {
                        if let Some(first) = items.first() {
                            let (fval, fref) = resolve(self.document, first)
                                .map_err(|err| error(offset, err.to_string()))?;
                            if let Some(fdict) = fval.as_dict() {
                                *active_type3 = self.load_type3_context(fdict, fref, None)
                                    .map_err(|err| error(offset, err.to_string()))?;
                            }
                        }
                    }
                }
                if let Some(smask_entry) = gs_dict.get("SMask") {
                    let (smask_val, _) = resolve(self.document, smask_entry)
                        .map_err(|err| error(offset, err.to_string()))?;
                    if let Some(smask_dict) = smask_val.as_dict() {
                        if let Some(g_entry) = smask_dict.get("G") {
                            let (g_val, g_ref) = resolve(self.document, g_entry)
                                .map_err(|err| error(offset, err.to_string()))?;
                            if let Object::Stream { dict: g_dict, .. } = &g_val {
                                let g_resources = self::resources(self.document, g_dict)?;
                                let matrix = form_matrix(self.document, g_dict)
                                    .map_err(|err| error(offset, err.to_string()))?;
                                let bbox = rect_entry(self.document, g_dict, "BBox")
                                    .map_err(|err| error(offset, err.to_string()))?;
                                let stream = self.form(g_val.clone(), g_ref, g_resources.as_ref(), None, offset)?;
                                return Ok(Some(FormInvocation {
                                    operator_index,
                                    kind: SurfaceKind::SoftMask { gs_name: name.to_string() },
                                    object: g_ref,
                                    matrix,
                                    bbox,
                                    stream,
                                }));
                            }
                        }
                    }
                }
                Ok(None)
            },
            ("Shading", Object::Dictionary(_) | Object::Stream { .. }) => Ok(None),
            _ => Err(error(offset, format!("invalid /{category} resource /{name}"))),
        }
    }

    fn form(
        &mut self,
        value: Object,
        reference: Option<ObjectRef>,
        resources: Option<&Dictionary>,
        inherited_type3: Option<Type3Context>,
        offset: usize,
    ) -> Result<ContentStream> {
        if reference.is_some() && self.active_forms.contains(&reference) {
            return Err(error(offset, format!("Form cycle at {reference:?}")));
        }
        if self.active_forms.len() >= MAX_NESTING {
            return Err(error(offset, "Form depth limit reached"));
        }
        self.active_forms.push(reference);
        let mut bytes = Vec::new();
        let mut parts = Vec::new();
        let struct_parents = value.as_dict().and_then(|dict| dict.get("StructParents")).cloned();
        let optional_content = value.as_dict().and_then(|dict| dict.get("OC")).cloned();
        let result = self.append_stream(&mut bytes, &mut parts, value, reference)
            .and_then(|()| self.parse(bytes, parts, resources.unwrap_or(self.page_resources), inherited_type3))
            .map(|mut stream| {
                stream.struct_parents = struct_parents;
                stream.optional_content.extend(optional_content);
                stream
            });
        self.active_forms.pop();
        result.map_err(|err| error(offset, format!("Form {reference:?}: {err}")))
    }

    fn inline_image(
        &self,
        cursor: &mut Cursor<'_>,
        start: usize,
        resources: &Dictionary,
    ) -> Result<(Operator, InlineImageRanges)> {
        let dict = cursor.inline_dictionary()?;
        let id = cursor.pos - 2..cursor.pos;
        let filters = filter_list(inline_entry(&dict, "Filter", "F")?)?;
        let params = decode_params(inline_entry(&dict, "DecodeParms", "DP")?, filters.len())?;
        let mask = match inline_entry(&dict, "ImageMask", "IM")? {
            None => false,
            Some(Object::Boolean(mask)) => *mask,
            _ => return Err(error(start, "inline image /ImageMask must be a boolean")),
        };
        let colors = inline_entry(&dict, "ColorSpace", "CS")?;
        let components = match (colors, mask) {
            (None, true) => 1,
            (Some(color), false) => color_components(self.document, resources, color, 0)?,
            _ => return Err(error(start, "invalid inline image /ColorSpace")),
        };
        let bits = match inline_entry(&dict, "BitsPerComponent", "BPC")? {
            None if mask => 1,
            Some(Object::Integer(1)) if mask => 1,
            Some(Object::Integer(bits @ (1 | 2 | 4 | 8 | 16))) if !mask => *bits as usize,
            _ => return Err(error(start, "invalid inline image /BitsPerComponent")),
        };
        let width = image_dimension(&dict, "Width", "W", start)?;
        let height = image_dimension(&dict, "Height", "H", start)?;
        let first_filter = filters.first().copied();
        if cursor.rest().first().copied().is_some_and(whitespace) {
            cursor.pos += 1;
        } else if !first_filter.is_some_and(Filter::ascii) {
            return Err(error(cursor.pos, "missing inline image ID separator"));
        }
        let data_start = cursor.pos;
        let size = if let Some(filter) = first_filter {
            filter.frame(cursor.rest(), params[0]).map_err(|err| error(data_start, err.to_string()))?.0
        } else {
            width.checked_mul(components).and_then(|n| n.checked_mul(bits))
                .and_then(|n| n.div_ceil(8).checked_mul(height))
                .ok_or_else(|| error(start, "inline image dimensions overflow"))?
        };
        let data_end = data_start.checked_add(size)
            .filter(|&end| end <= cursor.data.len())
            .ok_or_else(|| error(data_start, "truncated inline image data"))?;
        cursor.pos = data_end;
        while cursor.rest().first().copied().is_some_and(whitespace) {
            cursor.pos += 1;
        }
        let ei = cursor.pos..cursor.pos + 2;
        if cursor.word() != b"EI" || (cursor.pos == data_end && !first_filter.is_some_and(Filter::ascii)) {
            return Err(error(cursor.pos, "missing inline image EI after framed data"));
        }
        cursor.pos = ei.end;
        let data = data_start..data_end;
        let operator = Operator::InlineImage {
            dict: Box::new(dict),
            data: cursor.data[data.clone()].to_vec(),
        };
        Ok((operator, InlineImageRanges { bi: start..start + 2, id, data, ei }))
    }
}

#[derive(Default)]
struct Balance {
    graphics: usize,
    text: bool,
    compatibility: usize,
}

impl Balance {
    fn apply(&mut self, name: &str, offset: usize) -> Result<()> {
        match name {
            "q" => self.graphics += 1,
            "Q" if self.graphics > 0 => self.graphics -= 1,
            "BT" if !self.text => self.text = true,
            "ET" if self.text => self.text = false,
            "BX" => self.compatibility += 1,
            "EX" if self.compatibility > 0 => self.compatibility -= 1,
            "Q" | "BT" | "ET" | "EX" => return Err(error(offset, format!("unbalanced {name}"))),
            "Tj" | "TJ" | "'" | "\"" if !self.text => {
                return Err(error(offset, "text-show operator outside BT/ET"));
            },
            _ => {},
        }
        Ok(())
    }

    fn finish(self, offset: usize) -> Result<()> {
        if self.graphics != 0 || self.text || self.compatibility != 0 {
            return Err(error(offset, "unbalanced q/Q, BT/ET or BX/EX at end of stream"));
        }
        Ok(())
    }
}

pub(crate) fn decode(document: &PdfDocument, stream: Object, reference: Option<ObjectRef>) -> Result<Vec<u8>> {
    let Object::Stream { dict, data } = &stream else {
        return Err(decode_error("expected a PDF content stream"));
    };
    let length = dict.get("Length").ok_or_else(|| decode_error("missing stream /Length"))?;
    let length = resolve(document, length)?.0.as_integer().and_then(|n| usize::try_from(n).ok());
    if length != Some(data.len()) {
        return Err(decode_error("stream /Length does not match the loaded bytes"));
    }
    let filter = dict.get("Filter").map(|value| resolve_filter_value(document, value)).transpose()?;
    let filters = filter_list(filter.as_ref())?;
    let params = dict.get("DecodeParms")
        .map(|value| resolve_filter_value(document, value)).transpose()?;
    let params = decode_params(params.as_ref(), filters.len())?;
    let mut stream = match reference {
        Some(reference) => document.decrypt_stream_for_copy(stream, reference)?,
        None => stream,
    };
    let Object::Stream { data, .. } = &mut stream else {
        return Err(decode_error("decryption did not return a stream"));
    };
    if data.len() > MAX_CONTENT_BYTES {
        return Err(decode_error("content stream exceeds the byte limit"));
    }
    let mut decoded = data.to_vec();
    for (filter, params) in filters.into_iter().zip(params) {
        decoded = filter.content(&decoded, params)?;
    }
    Ok(decoded)
}

fn resolve_filter_value(document: &PdfDocument, value: &Object) -> Result<Object> {
    match resolve(document, value)?.0 {
        Object::Array(items) => items.iter()
            .map(|item| resolve_filter_entry(document, item))
            .collect::<Result<Vec<_>>>().map(Object::Array),
        value => resolve_filter_entry(document, &value),
    }
}

fn resolve_filter_entry(document: &PdfDocument, value: &Object) -> Result<Object> {
    match resolve(document, value)?.0 {
        Object::Dictionary(dict) => dict.into_iter().map(|(key, value)| {
            Ok((key, resolve(document, &value)?.0))
        }).collect::<Result<Dictionary>>().map(Object::Dictionary),
        value => Ok(value),
    }
}

pub(crate) fn resolve(document: &PdfDocument, value: &Object) -> Result<(Object, Option<ObjectRef>)> {
    resolve_with(document, value, load_reference)
}

fn resolve_with(
    document: &PdfDocument,
    value: &Object,
    load: impl Fn(&PdfDocument, ObjectRef) -> Result<Object>,
) -> Result<(Object, Option<ObjectRef>)> {
    let mut value = value.clone();
    let mut visited = Vec::new();
    while let Some(reference) = value.as_reference() {
        if visited.contains(&reference) || visited.len() >= MAX_NESTING {
            return Err(Error::InvalidPdf(format!("cyclic or too deep object reference {reference:?}")));
        }
        visited.push(reference);
        value = load(document, reference)?;
    }
    Ok((value, visited.last().copied()))
}

fn load_reference(document: &PdfDocument, reference: ObjectRef) -> Result<Object> {
    if let Some(input) = document.maya_object_source(reference)? {
        let invalid = || decode_error(format!("invalid stream or object source at {reference:?}"));
        let (input, Token::Integer(id)) = token(input).map_err(|_| invalid())? else {
            return Err(invalid());
        };
        let (input, Token::Integer(generation)) = token(input).map_err(|_| invalid())? else {
            return Err(invalid());
        };
        let (input, Token::ObjStart) = token(input).map_err(|_| invalid())? else {
            return Err(invalid());
        };
        if id != i64::from(reference.id) || generation != i64::from(reference.gen) {
            return Err(invalid());
        }
        if let Ok((after_open, Token::DictStart)) = token(input) {
            let (after_dict, object) = parse_dictionary(after_open).map_err(|_| invalid())?;
            if let Ok((after_keyword, Token::StreamStart)) = token(after_dict) {
                let Object::Dictionary(dict) = object else { return Err(invalid()) };
                let raw = after_keyword.strip_prefix(b"\r\n")
                    .or_else(|| after_keyword.strip_prefix(b"\n"))
                    .ok_or_else(invalid)?;
                let length = dict.get("Length").ok_or_else(invalid)?;
                // Length objects are scalars. Use the document's object loader
                // so a bad self-reference cannot re-enter stream discovery.
                let length = resolve_with(document, length, PdfDocument::load_object)?.0
                    .as_integer().and_then(|n| usize::try_from(n).ok())
                    .filter(|&n| n <= MAX_CONTENT_BYTES && n <= raw.len())
                    .ok_or_else(invalid)?;
                let (data, tail) = raw.split_at(length);
                let marker = tail.trim_ascii_start();
                let mut tail = Cursor::new(marker);
                if tail.word() != b"endstream" {
                    return Err(invalid());
                }
                tail.pos = b"endstream".len();
                tail.trivia();
                if tail.word() != b"endobj" {
                    return Err(invalid());
                }
                return Ok(Object::Stream { dict, data: bytes::Bytes::copy_from_slice(data) });
            }
        }
    }
    document.load_object(reference)
}

fn dictionary<'a>(value: &'a Object, context: &str) -> Result<&'a Dictionary> {
    match value {
        Object::Dictionary(dict) => Ok(dict),
        _ => Err(Error::InvalidPdf(format!("expected a dictionary for {context}"))),
    }
}

pub(crate) fn resources(document: &PdfDocument, owner: &Dictionary) -> Result<Option<Dictionary>> {
    match owner.get("Resources") {
        None => Ok(None),
        Some(value) => match resolve(document, value)?.0 {
            Object::Null => Ok(None),
            Object::Dictionary(dict) => Ok(Some(dict)),
            _ => Err(Error::InvalidPdf("expected a /Resources dictionary".into())),
        },
    }
}

pub(super) fn rect_entry(document: &PdfDocument, dict: &Dictionary, key: &str) -> Result<Option<[f32; 4]>> {
    let Some(value) = dict.get(key) else {
        return Ok(None);
    };
    let invalid = || Error::InvalidPdf(format!("/{key} must be an array of four finite numbers"));
    let items = match resolve(document, value)?.0 {
        Object::Array(items) if items.len() == 4 => items,
        _ => return Err(invalid()),
    };
    let mut numbers = [0.0f32; 4];
    for (slot, item) in numbers.iter_mut().zip(&items) {
        let n = match resolve(document, item)?.0 {
            Object::Integer(n) => n as f32,
            Object::Real(n) => n as f32,
            _ => return Err(invalid()),
        };
        if !n.is_finite() {
            return Err(invalid());
        }
        *slot = n;
    }
    Ok(Some([
        numbers[0].min(numbers[2]),
        numbers[1].min(numbers[3]),
        numbers[0].max(numbers[2]),
        numbers[1].max(numbers[3]),
    ]))
}

/// ISO 32000-1 §12.5.5: map appearance space through `Matrix` and fit the
/// transformed `BBox` to the annotation's `Rect`.
fn ap_matrix(matrix: Matrix, bbox: Option<[f32; 4]>, rect: Option<[f32; 4]>) -> Matrix {
    let (Some([bx0, by0, bx1, by1]), Some([rx0, ry0, rx1, ry1])) = (bbox, rect) else {
        return matrix;
    };
    let corners = [
        matrix.transform_point(bx0, by0),
        matrix.transform_point(bx1, by0),
        matrix.transform_point(bx1, by1),
        matrix.transform_point(bx0, by1),
    ];
    let tx0 = corners.iter().map(|p| p.x).fold(f32::INFINITY, f32::min);
    let ty0 = corners.iter().map(|p| p.y).fold(f32::INFINITY, f32::min);
    let tx1 = corners.iter().map(|p| p.x).fold(f32::NEG_INFINITY, f32::max);
    let ty1 = corners.iter().map(|p| p.y).fold(f32::NEG_INFINITY, f32::max);
    let (tw, th, rw, rh) = (tx1 - tx0, ty1 - ty0, rx1 - rx0, ry1 - ry0);
    if tw > 1e-6 && th > 1e-6 && rw > 1e-6 && rh > 1e-6 {
        let (sx, sy) = (rw / tw, rh / th);
        let fit = Matrix { a: sx, b: 0.0, c: 0.0, d: sy, e: rx0 - tx0 * sx, f: ry0 - ty0 * sy };
        matrix.multiply(&fit)
    } else {
        matrix
    }
}

fn form_matrix(document: &PdfDocument, form: &Dictionary) -> Result<Matrix> {
    let Some(value) = form.get("Matrix") else {
        return Ok(Matrix::identity());
    };
    let invalid = || Error::InvalidPdf("Form /Matrix must be an array of six numbers".into());
    let items = match resolve(document, value)?.0 {
        Object::Array(items) if items.len() == 6 => items,
        _ => return Err(invalid()),
    };
    let mut numbers = [0.0f32; 6];
    for (slot, item) in numbers.iter_mut().zip(&items) {
        *slot = match resolve(document, item)?.0 {
            Object::Integer(n) => n as f32,
            Object::Real(n) => n as f32,
            _ => return Err(invalid()),
        };
    }
    let [a, b, c, d, e, f] = numbers;
    Ok(Matrix { a, b, c, d, e, f })
}

pub(crate) fn named_resource(
    document: &PdfDocument,
    resources: &Dictionary,
    category: &str,
    name: &str,
) -> Result<(Object, Option<ObjectRef>)> {
    let missing = || Error::InvalidPdf(format!("unresolved /{category} resource /{name}"));
    let category_dict = resolve(document, resources.get(category).ok_or_else(missing)?)?.0;
    let value = dictionary(&category_dict, category)?.get(name).ok_or_else(missing)?;
    resolve(document, value).map_err(|err| {
        Error::InvalidPdf(format!("unresolved /{category} resource /{name}: {err}"))
    })
}

fn inline_entry<'a>(dict: &'a Dictionary, key: &str, short: &str) -> Result<Option<&'a Object>> {
    match (dict.get(key), dict.get(short)) {
        (Some(_), Some(_)) => Err(Error::InvalidPdf(format!("duplicate inline image /{key}"))),
        (full, short) => Ok(full.or(short)),
    }
}

fn image_dimension(dict: &Dictionary, key: &str, short: &str, offset: usize) -> Result<usize> {
    inline_entry(dict, key, short)?.and_then(Object::as_integer)
        .and_then(|n| usize::try_from(n).ok()).filter(|&n| n > 0)
        .ok_or_else(|| error(offset, format!("invalid inline image /{key}")))
}

fn color_components(
    document: &PdfDocument,
    resources: &Dictionary,
    color: &Object,
    depth: usize,
) -> Result<usize> {
    let invalid = || Error::InvalidPdf("invalid or unsupported inline image color space".into());
    if depth >= MAX_NESTING {
        return Err(invalid());
    }
    let color = resolve(document, color)?.0;
    match &color {
        Object::Name(name) => match name.as_str() {
            "DeviceGray" | "G" => Ok(1),
            "DeviceRGB" | "RGB" => Ok(3),
            "DeviceCMYK" | "CMYK" => Ok(4),
            name => {
                let (value, _) = named_resource(document, resources, "ColorSpace", name)?;
                color_components(document, resources, &value, depth + 1)
            },
        },
        Object::Array(items) => match items.as_slice() {
            [family, base, Object::Integer(0..=255), lookup]
                if matches!(family.as_name(), Some("Indexed" | "I")) => {
                color_components(document, resources, base, depth + 1)?;
                match resolve(document, lookup)?.0 {
                    Object::String(_) | Object::Stream { .. } => Ok(1),
                    _ => Err(invalid()),
                }
            },
            [family, parameters] if family.as_name() == Some("ICCBased") => {
                let value = resolve(document, parameters)?.0;
                let Object::Stream { dict, .. } = value else { return Err(invalid()) };
                match dict.get("N").map(|n| resolve(document, n)).transpose()?.and_then(|(n, _)| n.as_integer()) {
                    Some(n @ (1 | 3 | 4)) => Ok(n as usize),
                    _ => Err(invalid()),
                }
            },
            [family, parameters] if matches!(family.as_name(), Some("CalGray" | "CalRGB" | "Lab")) => {
                dictionary(&resolve(document, parameters)?.0, "inline image color space")?;
                Ok(if family.as_name() == Some("CalGray") { 1 } else { 3 })
            },
            [family, Object::Name(_), alternate, tint] if family.as_name() == Some("Separation") => {
                color_components(document, resources, alternate, depth + 1)?;
                validate_tint(document, tint)?;
                Ok(1)
            },
            [family, Object::Array(names), alternate, tint, ..]
                if family.as_name() == Some("DeviceN")
                    && !names.is_empty() && names.iter().all(|name| name.as_name().is_some()) => {
                color_components(document, resources, alternate, depth + 1)?;
                validate_tint(document, tint)?;
                Ok(names.len())
            },
            _ => Err(invalid()),
        },
        _ => Err(invalid()),
    }
}

fn validate_tint(document: &PdfDocument, tint: &Object) -> Result<()> {
    match resolve(document, tint)?.0 {
        Object::Dictionary(_) | Object::Stream { .. } => Ok(()),
        _ => Err(Error::InvalidPdf("invalid inline image tint transform".into())),
    }
}


// Parse a DA with the strict content tokenizer. A DA describes a text state
// rather than a complete content stream and therefore has no BT/ET balance.
pub(super) fn default_appearance(bytes: Vec<u8>) -> Result<super::trace::DefaultAppearance> {
    use super::glyphs::Color;
    use super::trace::DefaultAppearance;
    let mut appearance = DefaultAppearance::default();
    let mut cursor = Cursor::new(&bytes);
    loop {
        cursor.trivia();
        if cursor.rest().is_empty() {
            break;
        }
        let start = cursor.pos;
        let (name, operands) = cursor.operation()?;
        if !valid_operands(name, &operands) {
            return Err(error(start, format!("invalid /DA operator {name}")));
        }
        match build_operator(name, operands) {
            Operator::Tf { font, size } => {
                appearance.font = Some(font);
                appearance.size = Some(size);
            },
            Operator::SetFillGray { gray } => {
                appearance.color = Some(Color { space: "DeviceGray".into(), components: vec![gray] });
            },
            Operator::SetFillRgb { r, g, b } => {
                appearance.color = Some(Color { space: "DeviceRGB".into(), components: vec![r, g, b] });
            },
            Operator::SetFillCmyk { c, m, y, k } => {
                appearance.color = Some(Color { space: "DeviceCMYK".into(), components: vec![c, m, y, k] });
            },
            Operator::SetFillColorSpace { name } => appearance.color = Some(Color::initial(&name)),
            Operator::SetFillColor { components } | Operator::SetFillColorN { components, .. } => {
                appearance.color.get_or_insert_with(|| Color::initial("DeviceGray")).components = components;
            },
            _ => {},
        }
        cursor.strings.clear();
    }
    appearance.bytes = bytes;
    Ok(appearance)
}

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

/// A single execution site of a Form XObject.
#[derive(Debug)]
pub struct FormInvocation {
    /// Index of the invoking `Do` in its parent's operator list.
    pub operator_index: usize,
    /// The Form XObject, when it is an indirect object.
    pub object: Option<ObjectRef>,
    /// The Form's `/Matrix`, mapping form space to the invoking user space.
    pub matrix: Matrix,
    /// Decoded Form content with ranges relative to that Form.
    pub stream: ContentStream,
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
        let stream = self.parse(bytes, parts, resources)?;
        Ok(PageContent { stream, report: self.report })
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
    ) -> Result<ContentStream> {
        let mut cursor = Cursor::new(&bytes);
        let mut operators = Vec::new();
        let mut forms = Vec::new();
        let mut balance = Balance::default();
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
            let (operator, inline_image) = if name == "BI" {
                let (operator, ranges) = self.inline_image(&mut cursor, start, resources)?;
                (operator, Some(ranges))
            } else {
                let operator = build_operator(name, operands);
                if let Some((object, matrix, stream)) = self.validate_resource(&operator, resources, start)? {
                    forms.push(FormInvocation { operator_index: operators.len(), object, matrix, stream });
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
        Ok(ContentStream { bytes, parts, operators, forms, resources: resources.clone(), bytes_consumed })
    }

    fn validate_resource(
        &mut self,
        operator: &Operator,
        resources: &Dictionary,
        offset: usize,
    ) -> Result<Option<(Option<ObjectRef>, Matrix, ContentStream)>> {
        let (category, name) = match operator {
            Operator::Do { name } => ("XObject", name.as_str()),
            Operator::Tf { font, .. } => ("Font", font.as_str()),
            Operator::SetExtGState { dict_name } => ("ExtGState", dict_name.as_str()),
            Operator::PaintShading { name } => ("Shading", name.as_str()),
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
                        let stream = self.form(value.clone(), reference, form_resources.as_ref(), offset)?;
                        Ok(Some((reference, matrix, stream)))
                    },
                    _ => Err(error(offset, format!("unsupported subtype for XObject /{name}"))),
                }
            },
            ("Shading", Object::Dictionary(_) | Object::Stream { .. })
            | ("Font" | "ExtGState", Object::Dictionary(_)) => Ok(None),
            _ => Err(error(offset, format!("invalid /{category} resource /{name}"))),
        }
    }

    fn form(
        &mut self,
        value: Object,
        reference: Option<ObjectRef>,
        resources: Option<&Dictionary>,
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
        let result = self.append_stream(&mut bytes, &mut parts, value, reference)
            .and_then(|()| self.parse(bytes, parts, resources.unwrap_or(self.page_resources)));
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

pub(super) fn decode(document: &PdfDocument, stream: Object, reference: Option<ObjectRef>) -> Result<Vec<u8>> {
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

pub(super) fn resolve(document: &PdfDocument, value: &Object) -> Result<(Object, Option<ObjectRef>)> {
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

pub(super) fn resources(document: &PdfDocument, owner: &Dictionary) -> Result<Option<Dictionary>> {
    match owner.get("Resources") {
        None => Ok(None),
        Some(value) => match resolve(document, value)?.0 {
            Object::Null => Ok(None),
            Object::Dictionary(dict) => Ok(Some(dict)),
            _ => Err(Error::InvalidPdf("expected a /Resources dictionary".into())),
        },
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

pub(super) fn named_resource(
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

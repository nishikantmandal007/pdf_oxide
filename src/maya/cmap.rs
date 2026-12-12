//! Character-code-to-CID CMaps for composite fonts (ISO 32000-1 §9.7.5, §9.7.6).
//!
//! Codes are split by codespace ranges, never by a CMap's name. Predefined
//! CMaps come from Adobe's cmap-resources (BSD-3-Clause, `cmaps/`), inflated
//! on first use and shared by every document in the process. CID-to-Unicode
//! tables are Adobe's `Adobe-<Ordering>-UCS2` (mapping-resources-pdf, BSD-3-Clause).

use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, Mutex, OnceLock};

use super::stream::{decode, resolve};
use crate::object::Object;
use crate::{Error, PdfDocument, Result};

static ADOBE: &[u8] = include_bytes!("cmaps/adobe.bin");
/// Largest CID a CMap may map to (Annex C.2).
const MAX_CID: i64 = 65535;

const MAX_USECMAP_DEPTH: usize = 8;

/// One `cidrange`, `cidchar` or `notdefrange` entry over codes of `len` bytes.
#[derive(Debug, Clone, Copy)]
struct Entry {
    len: u8,
    low: u32,
    high: u32,
    cid: u32,
}

/// A parsed CMap with its `usecmap` parent.
#[derive(Debug)]
pub struct CMap {
    /// Writing mode: 0 horizontal, 1 vertical.
    pub wmode: u8,
    /// Name of the CMap, empty for unnamed embedded streams.
    pub name: String,
    codespaces: Vec<(Vec<u8>, Vec<u8>)>,
    cids: Vec<Entry>,
    notdefs: Vec<Entry>,
    parent: Option<Arc<CMap>>,
    unicode: HashMap<u32, String>,
    spaces: Vec<(Vec<u8>, Vec<u8>)>,
    sorted: bool,
    predefined: bool,
}

/// One decoded character code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Code {
    /// The code as a big-endian integer.
    pub code: u32,
    /// Number of bytes consumed.
    pub len: usize,
    /// The CID selected for the code; 0 for undefined or invalid codes.
    pub cid: u32,
}

impl CMap {
    /// Split the code that starts at `bytes[0]` and map it to a CID (§9.7.6.2, §9.7.6.3);
    /// `None` when the string ends inside a code.
    pub fn decode(&self, bytes: &[u8]) -> Option<Code> {
        let codespaces = &self.spaces;
        for len in 1..=bytes.len().min(4) {
            let candidate = &bytes[..len];
            let valid = codespaces.iter().any(|(low, high)| {
                low.len() == len && candidate.iter().zip(low.iter().zip(high)).all(|(b, (l, h))| l <= b && b <= h)
            });
            if valid {
                let code = number(candidate);
                return Some(Code { code, len, cid: self.cid(code, len as u8) });
            }
        }
        let first = bytes[0];
        let len = codespaces.iter()
            .filter(|(low, high)| low[0] <= first && first <= high[0])
            .map(|(low, _)| low.len())
            .min()
            .or_else(|| codespaces.iter().map(|(low, _)| low.len()).min())
            .unwrap_or(1);
        bytes.get(..len).map(|code| Code { code: number(code), len, cid: 0 })
    }

    /// Merge inherited codespaces and index entries for binary search when no two overlap.
    fn finish(mut self) -> Self {
        let mut spaces = self.codespaces.clone();
        if let Some(parent) = &self.parent {
            spaces.extend(parent.spaces.iter().cloned());
        }
        self.spaces = spaces;
        let mut sorted = self.cids.clone();
        sorted.sort_by_key(|entry| (entry.len, entry.low));
        let disjoint = sorted.windows(2).all(|pair| pair[0].len != pair[1].len || pair[0].high < pair[1].low);
        if disjoint {
            self.cids = sorted;
        }
        self.sorted = disjoint;
        self
    }

    fn cid(&self, code: u32, len: u8) -> u32 {
        let mut cmap = Some(self);
        while let Some(current) = cmap {
            let found = if current.sorted { search(&current.cids, code, len) } else { lookup(&current.cids, code, len) };
            if let Some(cid) = found {
                return cid;
            }
            cmap = current.parent.as_deref();
        }
        let mut cmap = Some(self);
        while let Some(current) = cmap {
            if let Some(cid) = lookup(&current.notdefs, code, len) {
                return cid;
            }
            cmap = current.parent.as_deref();
        }
        0
    }

    /// Whether codes are Unicode in UTF-16BE, UTF-8 or UTF-32BE, by Adobe naming (§9.10.2).
    /// Only predefined CMaps are trusted: an embedded stream's name is the producer's claim.
    pub fn unicode_form(&self) -> Option<UnicodeForm> {
        let name = self.name.as_str();
        if !self.predefined || !name.starts_with("Uni") {
            return self.parent.as_ref().and_then(|parent| parent.unicode_form());
        }
        if name.contains("UCS2") || name.contains("UTF16") {
            Some(UnicodeForm::Utf16)
        } else if name.contains("UTF8") {
            Some(UnicodeForm::Utf8)
        } else if name.contains("UTF32") {
            Some(UnicodeForm::Utf32)
        } else {
            None
        }
    }
}

/// Unicode for a CID of an Adobe character collection, from `Adobe-<ordering>-UCS2` (§9.10.2).
pub fn collection_unicode(registry: &str, ordering: &str, cid: u32) -> Option<String> {
    if registry != "Adobe" || !matches!(ordering, "Japan1" | "GB1" | "CNS1" | "Korea1" | "KR") {
        return None;
    }
    predefined(&format!("Adobe-{ordering}-UCS2")).ok()?.unicode.get(&cid).cloned()
}

/// How a Unicode-keyed CMap encodes its codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnicodeForm {
    /// UCS-2 or UTF-16BE.
    Utf16,
    /// UTF-8.
    Utf8,
    /// UTF-32BE.
    Utf32,
}

impl UnicodeForm {
    /// Text for one code's bytes, if they are valid in this form.
    pub fn text(self, bytes: &[u8]) -> Option<String> {
        match self {
            Self::Utf16 => {
                if bytes.len() % 2 != 0 {
                    return None;
                }
                let units: Vec<u16> = bytes.chunks(2).map(|pair| u16::from_be_bytes([pair[0], pair[1]])).collect();
                String::from_utf16(&units).ok()
            },
            Self::Utf8 => std::str::from_utf8(bytes).ok().map(str::to_string),
            Self::Utf32 => char::from_u32(number(bytes)).map(String::from),
        }
    }
}

fn lookup(entries: &[Entry], code: u32, len: u8) -> Option<u32> {
    entries.iter().rev()
        .find(|entry| entry.len == len && entry.low <= code && code <= entry.high)
        .map(|entry| entry.cid + (code - entry.low))
}

fn search(entries: &[Entry], code: u32, len: u8) -> Option<u32> {
    let index = entries.partition_point(|entry| (entry.len, entry.low) <= (len, code)).checked_sub(1)?;
    let entry = entries[index];
    (entry.len == len && code <= entry.high).then(|| entry.cid + (code - entry.low))
}

fn number(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0, |acc, byte| acc << 8 | u32::from(*byte))
}

/// The CMap named by a Type0 font's `/Encoding`: a predefined name or an embedded stream.
pub fn from_encoding(document: &PdfDocument, value: &Object) -> Result<Arc<CMap>> {
    from_encoding_at(document, value, 0)
}

fn from_encoding_at(document: &PdfDocument, value: &Object, depth: usize) -> Result<Arc<CMap>> {
    if depth > MAX_USECMAP_DEPTH {
        return Err(Error::InvalidPdf("CMap usecmap chain is cyclic or too deep".into()));
    }
    let (resolved, reference) = resolve(document, value)?;
    match &resolved {
        Object::Name(name) => predefined_at(name, depth),
        Object::Stream { dict, .. } => {
            let data = decode(document, resolved.clone(), reference)?;
            let parent = match dict.get("UseCMap") {
                Some(parent) => Some(from_encoding_at(document, parent, depth + 1)?),
                None => None,
            };
            let mut cmap = parse(&data, parent, false, |name| predefined_at(name, depth + 1))?;
            if let Some(Object::Integer(mode)) = dict.get("WMode") {
                cmap.wmode = u8::from(*mode == 1);
            }
            Ok(Arc::new(cmap.finish()))
        },
        _ => Err(Error::InvalidPdf("Type0 /Encoding must be a name or a CMap stream".into())),
    }
}

/// A predefined CMap by name.
pub fn predefined(name: &str) -> Result<Arc<CMap>> {
    predefined_at(name, 0)
}

fn predefined_at(name: &str, depth: usize) -> Result<Arc<CMap>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Arc<CMap>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(cmap) = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get(name) {
        return Ok(cmap.clone());
    }
    if depth > MAX_USECMAP_DEPTH {
        return Err(Error::InvalidPdf("CMap usecmap chain is cyclic or too deep".into()));
    }
    let data = archived(name).ok_or_else(|| Error::Unsupported(format!("unknown predefined CMap /{name}")))?;
    let cmap = Arc::new(parse(&data, None, true, |parent| predefined_at(parent, depth + 1))?.finish());
    cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(name.to_string(), cmap.clone());
    Ok(cmap)
}

fn archived(name: &str) -> Option<Vec<u8>> {
    let count = u32::from_le_bytes(ADOBE.get(..4)?.try_into().ok()?) as usize;
    let mut cursor = 4;
    let mut found = None;
    for _ in 0..count {
        let length = usize::from(*ADOBE.get(cursor)?);
        let entry = ADOBE.get(cursor + 1..cursor + 1 + length)?;
        let offset = u32::from_le_bytes(ADOBE.get(cursor + 1 + length..cursor + 5 + length)?.try_into().ok()?) as usize;
        let size = u32::from_le_bytes(ADOBE.get(cursor + 5 + length..cursor + 9 + length)?.try_into().ok()?) as usize;
        if entry == name.as_bytes() {
            found = Some((offset, size));
        }
        cursor += 9 + length;
    }
    let (offset, size) = found?;
    let packed = ADOBE.get(cursor + offset..cursor + offset + size)?;
    let mut data = Vec::new();
    flate2::read::ZlibDecoder::new(packed).read_to_end(&mut data).ok()?;
    Some(data)
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Hex(Vec<u8>),
    Integer(i64),
    Name(String),
    Word(String),
    Other,
}

fn parse(data: &[u8], parent: Option<Arc<CMap>>, predefined: bool, mut load: impl FnMut(&str) -> Result<Arc<CMap>>) -> Result<CMap> {
    let tokens = tokenize(data)?;
    let invalid = |what: &str| Error::InvalidPdf(format!("malformed CMap: {what}"));
    let mut cmap = CMap {
        wmode: 0,
        name: String::new(),
        codespaces: Vec::new(),
        cids: Vec::new(),
        notdefs: Vec::new(),
        parent,
        unicode: HashMap::new(),
        spaces: Vec::new(),
        sorted: false,
        predefined,
    };
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i] {
            Token::Name(key) if key == "WMode" => {
                if let Some(Token::Integer(mode)) = tokens.get(i + 1) {
                    cmap.wmode = u8::from(*mode == 1);
                }
            },
            Token::Name(key) if key == "CMapName" => {
                if let Some(Token::Name(name)) = tokens.get(i + 1) {
                    cmap.name = name.clone();
                }
            },
            Token::Word(word) if word == "usecmap" => {
                let Some(Token::Name(parent)) = i.checked_sub(1).and_then(|j| tokens.get(j)) else {
                    return Err(invalid("usecmap without a name"));
                };
                cmap.parent = Some(load(parent)?);
            },
            Token::Word(word) if word == "begincodespacerange" => {
                i += 1;
                while !matches!(&tokens.get(i), Some(Token::Word(w)) if w == "endcodespacerange") {
                    let (Some(Token::Hex(low)), Some(Token::Hex(high))) = (tokens.get(i), tokens.get(i + 1)) else {
                        return Err(invalid("codespace range"));
                    };
                    if low.is_empty() || low.len() > 4 || low.len() != high.len() {
                        return Err(invalid("codespace range length"));
                    }
                    cmap.codespaces.push((low.clone(), high.clone()));
                    i += 2;
                }
            },
            Token::Word(word) if word == "begincidrange" || word == "beginnotdefrange" => {
                let (end, notdef) = if word == "begincidrange" { ("endcidrange", false) } else { ("endnotdefrange", true) };
                i += 1;
                while !matches!(&tokens.get(i), Some(Token::Word(w)) if w == end) {
                    let (Some(Token::Hex(low)), Some(Token::Hex(high)), Some(Token::Integer(cid))) =
                        (tokens.get(i), tokens.get(i + 1), tokens.get(i + 2))
                    else {
                        return Err(invalid("cid range"));
                    };
                    let entry = entry(low, high, *cid).ok_or_else(|| invalid("cid range bounds"))?;
                    if notdef { cmap.notdefs.push(entry) } else { cmap.cids.push(entry) }
                    i += 3;
                }
            },
            Token::Word(word) if predefined && word == "beginbfchar" => {
                i += 1;
                while !matches!(&tokens.get(i), Some(Token::Word(w)) if w == "endbfchar") {
                    let (Some(Token::Hex(code)), Some(Token::Hex(text))) = (tokens.get(i), tokens.get(i + 1)) else {
                        return Err(invalid("bf char"));
                    };
                    cmap.unicode.insert(number(code), utf16(text).ok_or_else(|| invalid("bf char text"))?);
                    i += 2;
                }
            },
            Token::Word(word) if predefined && word == "beginbfrange" => {
                i += 1;
                while !matches!(&tokens.get(i), Some(Token::Word(w)) if w == "endbfrange") {
                    let (Some(Token::Hex(low)), Some(Token::Hex(high)), Some(Token::Hex(start))) =
                        (tokens.get(i), tokens.get(i + 1), tokens.get(i + 2))
                    else {
                        return Err(invalid("bf range"));
                    };
                    let (low, high) = (number(low), number(high));
                    if high < low || high - low > 0xFFFF || start.is_empty() {
                        return Err(invalid("bf range bounds"));
                    }
                    for (step, code) in (low..=high).enumerate() {
                        let mut text = start.clone();
                        let last = text.len() - 1;
                        text[last] = text[last].wrapping_add(step as u8);
                        cmap.unicode.insert(code, utf16(&text).ok_or_else(|| invalid("bf range text"))?);
                    }
                    i += 3;
                }
            },
            Token::Word(word) if word == "begincidchar" => {
                i += 1;
                while !matches!(&tokens.get(i), Some(Token::Word(w)) if w == "endcidchar") {
                    let (Some(Token::Hex(code)), Some(Token::Integer(cid))) = (tokens.get(i), tokens.get(i + 1)) else {
                        return Err(invalid("cid char"));
                    };
                    cmap.cids.push(entry(code, code, *cid).ok_or_else(|| invalid("cid char bounds"))?);
                    i += 2;
                }
            },
            _ => {},
        }
        i += 1;
    }
    if cmap.codespaces.is_empty() && cmap.parent.is_none() {
        return Err(invalid("no codespace ranges"));
    }
    Ok(cmap)
}

fn utf16(bytes: &[u8]) -> Option<String> {
    UnicodeForm::Utf16.text(bytes)
}

fn entry(low: &[u8], high: &[u8], cid: i64) -> Option<Entry> {
    let valid = !low.is_empty() && low.len() <= 4 && low.len() == high.len() && cid >= 0;
    let (low_n, high_n) = (number(low), number(high));
    let last = i64::from(high_n.checked_sub(low_n)?).checked_add(cid)?;
    (valid && last <= MAX_CID).then(|| Entry { len: low.len() as u8, low: low_n, high: high_n, cid: cid as u32 })
}

fn tokenize(data: &[u8]) -> Result<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut i = 0;
    let delimiter = |b: u8| b.is_ascii_whitespace() || b"()<>[]{}/%".contains(&b);
    while i < data.len() {
        let byte = data[i];
        match byte {
            b'%' => {
                while i < data.len() && data[i] != b'\n' && data[i] != b'\r' {
                    i += 1;
                }
            },
            b'<' if data.get(i + 1) == Some(&b'<') => {
                tokens.push(Token::Other);
                i += 2;
                continue;
            },
            b'>' if data.get(i + 1) == Some(&b'>') => {
                tokens.push(Token::Other);
                i += 2;
                continue;
            },
            b'<' => {
                let end = data[i..].iter().position(|&b| b == b'>')
                    .ok_or_else(|| Error::InvalidPdf("malformed CMap: unterminated hex string".into()))? + i;
                let digits: Vec<u8> = data[i + 1..end].iter().copied().filter(|b| !b.is_ascii_whitespace()).collect();
                let mut bytes = Vec::with_capacity(digits.len().div_ceil(2));
                for pair in digits.chunks(2) {
                    let text = std::str::from_utf8(pair).ok().filter(|t| t.bytes().all(|b| b.is_ascii_hexdigit()));
                    let text = text.ok_or_else(|| Error::InvalidPdf("malformed CMap: bad hex digit".into()))?;
                    let value = u8::from_str_radix(text, 16).map_err(|_| Error::InvalidPdf("malformed CMap: bad hex".into()))?;
                    bytes.push(if pair.len() == 1 { value << 4 } else { value });
                }
                tokens.push(Token::Hex(bytes));
                i = end + 1;
                continue;
            },
            b'(' => {
                let mut depth = 0;
                while i < data.len() {
                    match data[i] {
                        b'\\' => i += 1,
                        b'(' => depth += 1,
                        b')' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        },
                        _ => {},
                    }
                    i += 1;
                }
                tokens.push(Token::Other);
            },
            b'/' => {
                let start = i + 1;
                i = start;
                while i < data.len() && !delimiter(data[i]) {
                    i += 1;
                }
                tokens.push(Token::Name(String::from_utf8_lossy(&data[start..i]).into_owned()));
                continue;
            },
            b if b.is_ascii_whitespace() => {},
            b'[' | b']' | b'{' | b'}' | b'>' | b')' => tokens.push(Token::Other),
            _ => {
                let start = i;
                while i < data.len() && !delimiter(data[i]) {
                    i += 1;
                }
                let word = String::from_utf8_lossy(&data[start..i]).into_owned();
                tokens.push(match word.parse::<i64>() {
                    Ok(value) => Token::Integer(value),
                    Err(_) => Token::Word(word),
                });
                continue;
            },
        }
        i += 1;
    }
    Ok(tokens)
}

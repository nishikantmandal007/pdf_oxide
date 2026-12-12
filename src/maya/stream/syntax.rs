use std::collections::HashMap;
use std::ops::Range;

use smallvec::SmallVec;

use crate::lexer::{token, Token};
use crate::object::Object;
use crate::parser::{decode_hex, decode_literal_string_escapes};
use crate::{Error, Result};

use super::Dictionary;

pub(super) const MAX_NESTING: usize = 32;
pub(super) type Operands = SmallVec<[Object; 6]>;

pub(super) fn whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0 | 0x0c)
}

fn boundary(b: u8) -> bool {
    whitespace(b) || b"()<>[]{}/%".contains(&b)
}

pub(super) fn error(offset: usize, reason: impl Into<String>) -> Error {
    Error::ParseError { offset, reason: reason.into() }
}

pub(super) struct Cursor<'a> {
    pub data: &'a [u8],
    pub pos: usize,
    pub strings: Vec<Range<usize>>,
}

impl<'a> Cursor<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0, strings: Vec::new() }
    }

    pub fn rest(&self) -> &'a [u8] {
        &self.data[self.pos..]
    }

    pub fn trivia(&mut self) {
        while let Some(&b) = self.rest().first() {
            if whitespace(b) {
                self.pos += 1;
            } else if b == b'%' {
                self.pos += self.rest().iter().position(|b| matches!(b, b'\r' | b'\n'))
                    .unwrap_or(self.rest().len());
            } else {
                break;
            }
        }
    }

    pub fn word(&self) -> &'a [u8] {
        let rest = self.rest();
        &rest[..rest.iter().position(|&b| boundary(b)).unwrap_or(rest.len())]
    }

    pub fn operation(&mut self) -> Result<(&'a str, Operands)> {
        let mut operands = Operands::new();
        loop {
            self.trivia();
            let word = self.word();
            if word.first().is_some_and(|b| matches!(b, b'A'..=b'Z' | b'a'..=b'z' | b'\'' | b'"'))
                && !matches!(word, b"true" | b"false" | b"null")
            {
                let name = std::str::from_utf8(word)
                    .map_err(|_| error(self.pos, "invalid operator token"))?;
                self.pos += word.len();
                return Ok((name, operands));
            }
            if self.rest().is_empty() {
                return Err(error(self.pos, "truncated operand list"));
            }
            operands.push(self.operand(0)?);
        }
    }

    pub fn inline_dictionary(&mut self) -> Result<Dictionary> {
        let mut dict = HashMap::new();
        loop {
            self.trivia();
            if self.rest().starts_with(b"ID") {
                self.pos += 2;
                return Ok(dict);
            }
            self.entry(&mut dict, 0)?;
        }
    }

    fn entry(&mut self, dict: &mut Dictionary, depth: usize) -> Result<()> {
        let offset = self.pos;
        if self.rest().first() != Some(&b'/') {
            return Err(error(offset, "expected dictionary key or closing delimiter"));
        }
        let Object::Name(key) = self.operand(depth)? else {
            return Err(error(offset, "expected dictionary key"));
        };
        let value = self.operand(depth)?;
        if dict.insert(key, value).is_some() {
            return Err(error(offset, "duplicate dictionary key"));
        }
        Ok(())
    }

    fn operand(&mut self, depth: usize) -> Result<Object> {
        self.trivia();
        let start = self.pos;
        if depth >= MAX_NESTING {
            return Err(error(start, "content operand nesting limit reached"));
        }
        let input = self.rest();
        let (rest, tok) = token(input).map_err(|_| error(start, "invalid or truncated operand"))?;
        self.pos += input.len() - rest.len();
        let raw = &self.data[start..self.pos];
        match tok {
            Token::ArrayStart => {
                let mut items = Vec::new();
                loop {
                    self.trivia();
                    if self.rest().starts_with(b"]") {
                        self.pos += 1;
                        return Ok(Object::Array(items));
                    }
                    items.push(self.operand(depth + 1)?);
                }
            },
            Token::DictStart => {
                let mut dict = HashMap::new();
                loop {
                    self.trivia();
                    if self.rest().starts_with(b">>") {
                        self.pos += 2;
                        return Ok(Object::Dictionary(dict));
                    }
                    self.entry(&mut dict, depth + 1)?;
                }
            },
            Token::LiteralString(bytes) => {
                self.strings.push(start..self.pos);
                Ok(Object::String(literal_string(bytes)))
            },
            Token::HexString(bytes) => {
                let mut digits = Vec::with_capacity(bytes.len());
                for &b in bytes {
                    if b.is_ascii_hexdigit() {
                        digits.push(b);
                    } else if !whitespace(b) {
                        return Err(error(start, "invalid hexadecimal string"));
                    }
                }
                self.strings.push(start..self.pos);
                Ok(Object::String(decode_hex(&digits)?))
            },
            Token::Name(name) if valid_name(&raw[1..]) => Ok(Object::Name(name)),
            _ if rest.first().is_some_and(|&b| !boundary(b)) => {
                Err(error(start, "invalid operand token boundary"))
            },
            Token::True => Ok(Object::Boolean(true)),
            Token::False => Ok(Object::Boolean(false)),
            Token::Null => Ok(Object::Null),
            Token::Integer(n) if raw.iter().any(u8::is_ascii_digit) => Ok(Object::Integer(n)),
            Token::Real(n) if raw.iter().any(u8::is_ascii_digit) && (n as f32).is_finite() => {
                Ok(Object::Real(n))
            },
            _ => Err(error(start, "invalid content operand")),
        }
    }
}

fn valid_name(raw: &[u8]) -> bool {
    if std::str::from_utf8(raw).is_err() {
        return false;
    }
    let mut parts = raw.split(|b| *b == b'#');
    parts.next();
    parts.all(|part| {
        part.get(..2).is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit) && hex != b"00")
    })
}

fn literal_string(bytes: &[u8]) -> Vec<u8> {
    // The shared escape decoder preserves unknown escapes and raw EOL bytes.
    // In content strings the unrecognized backslash is ignored and EOL is LF.
    let mut normalized = Vec::with_capacity(bytes.len());
    let mut input = bytes.iter().copied().peekable();
    while let Some(b) = input.next() {
        match b {
            b'\\' => {
                if let Some(next) = input.next() {
                    if matches!(next, b'n' | b'r' | b't' | b'b' | b'f' | b'(' | b')' | b'\\'
                        | b'0'..=b'7' | b'\n' | b'\r')
                    {
                        normalized.push(b);
                    }
                    normalized.push(next);
                    if next == b'\r' && input.peek() == Some(&b'\n') {
                        normalized.push(b'\n');
                        input.next();
                    }
                }
            },
            b'\r' => {
                normalized.push(b'\n');
                if input.peek() == Some(&b'\n') {
                    input.next();
                }
            },
            _ => normalized.push(b),
        }
    }
    decode_literal_string_escapes(&normalized)
}

fn number(obj: &Object) -> bool {
    matches!(obj, Object::Integer(_) | Object::Real(_))
}

pub(super) fn valid_operands(name: &str, operands: &[Object]) -> bool {
    let nums = |count| operands.len() == count && operands.iter().all(number);
    match (name, operands) {
        ("q" | "Q" | "BT" | "ET" | "T*" | "h" | "S" | "s" | "f" | "F" | "f*" | "B" | "B*"
            | "b" | "b*" | "n" | "W" | "W*" | "EMC" | "BX" | "EX" | "BI", []) => true,
        ("cm" | "Tm" | "c" | "d1", _) => nums(6),
        ("v" | "y" | "re" | "K" | "k", _) => nums(4),
        ("RG" | "rg", _) => nums(3),
        ("Td" | "TD" | "m" | "l" | "d0", _) => nums(2),
        ("w" | "M" | "i" | "G" | "g" | "Tc" | "Tw" | "Tz" | "TL" | "Ts", _) => nums(1),
        ("J" | "j", [Object::Integer(0..=2)]) | ("Tr", [Object::Integer(0..=7)]) => true,
        ("Do" | "gs" | "sh" | "CS" | "cs" | "ri" | "BMC" | "MP", [Object::Name(_)]) => true,
        ("BDC" | "DP", [Object::Name(_), Object::Name(_) | Object::Dictionary(_)]) => true,
        ("Tf", [Object::Name(_), size]) => number(size),
        ("d", [Object::Array(dashes), phase]) => dashes.iter().all(number) && number(phase),
        ("Tj" | "'", [Object::String(_)]) => true,
        ("\"", [word, character, Object::String(_)]) => number(word) && number(character),
        ("TJ", [Object::Array(items)]) => {
            items.iter().all(|item| number(item) || matches!(item, Object::String(_)))
        },
        ("SC" | "sc", _) => !operands.is_empty() && operands.iter().all(number),
        ("SCN" | "scn", [values @ .., Object::Name(_)]) => values.iter().all(number),
        ("SCN" | "scn", _) => !operands.is_empty() && operands.iter().all(number),
        _ => false,
    }
}

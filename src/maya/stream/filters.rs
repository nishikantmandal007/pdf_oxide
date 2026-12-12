use flate2::{Decompress, FlushDecompress, Status};
use weezl::{decode::Decoder, BitOrder, LzwStatus};

use crate::decoders::{decode_predictor, Ascii85Decoder, DecodeParams, RunLengthDecoder, StreamDecoder};
use crate::object::Object;
use crate::{Error, Result};

use super::syntax::whitespace;
use super::Dictionary;

pub(super) const MAX_CONTENT_BYTES: usize = 256 * 1024 * 1024;

#[derive(Clone, Copy)]
pub(super) enum Filter {
    Flate,
    Hex,
    Ascii85,
    Lzw,
    RunLength,
    Dct,
    Fax,
}

impl Filter {
    pub fn ascii(self) -> bool {
        matches!(self, Self::Hex | Self::Ascii85)
    }

    pub fn parse(name: &str) -> Result<Self> {
        match name {
            "FlateDecode" | "Fl" => Ok(Self::Flate),
            "ASCIIHexDecode" | "AHx" => Ok(Self::Hex),
            "ASCII85Decode" | "A85" => Ok(Self::Ascii85),
            "LZWDecode" | "LZW" => Ok(Self::Lzw),
            "RunLengthDecode" | "RL" => Ok(Self::RunLength),
            "DCTDecode" | "DCT" => Ok(Self::Dct),
            "CCITTFaxDecode" | "CCF" => Ok(Self::Fax),
            _ => Err(Error::UnsupportedFilter(name.to_string())),
        }
    }

    pub fn content(self, data: &[u8], params: Option<&Dictionary>) -> Result<Vec<u8>> {
        let (end, decoded) = self.frame(data, params)?;
        // Trailing whitespace (often an end-of-line counted in /Length) carries no content.
        if !data[end..].iter().copied().all(whitespace) {
            return Err(decode_error("extra bytes following a content stream filter's EOD"));
        }
        let decoded = decoded.ok_or_else(|| decode_error("image filter on a content stream"))?;
        let predictor = integer(params, "Predictor", 1)?;
        if predictor == 1 {
            return Ok(decoded);
        }
        if !matches!(self, Self::Flate | Self::Lzw) {
            return Err(decode_error("predictor on a filter other than Flate or LZW"));
        }
        // The existing predictor implementation supports byte samples.
        if integer(params, "BitsPerComponent", 8)? != 8 {
            return Err(decode_error("strict content predictors require 8-bit samples"));
        }
        let columns = positive_integer(params, "Columns", 1)?;
        let colors = positive_integer(params, "Colors", 1)?;
        if columns.checked_mul(colors).is_none_or(|n| n > MAX_CONTENT_BYTES) {
            return Err(decode_error("predictor row exceeds the content byte limit"));
        }
        decode_predictor(&decoded, &DecodeParams { predictor, columns, colors, bits_per_component: 8 })
    }

    pub fn frame(self, data: &[u8], params: Option<&Dictionary>) -> Result<(usize, Option<Vec<u8>>)> {
        match self {
            Self::Flate => flate(data).map(|(end, bytes)| (end, Some(bytes))),
            Self::Lzw => lzw(data, integer(params, "EarlyChange", 1)?)
                .map(|(end, bytes)| (end, Some(bytes))),
            Self::Hex | Self::Ascii85 => {
                let end = if matches!(self, Self::Hex) {
                    data.iter().position(|&b| b == b'>').map(|pos| pos + 1)
                } else {
                    data.windows(2).position(|pair| pair == b"~>").map(|pos| pos + 2)
                }.ok_or_else(|| decode_error("missing ASCII filter EOD marker"))?;
                let input: Vec<_> = data[..end].iter().copied().filter(|&b| !whitespace(b)).collect();
                let bytes = if matches!(self, Self::Hex) {
                    let digits = &input[..input.len() - 1];
                    if !digits.iter().all(u8::is_ascii_hexdigit) {
                        return Err(decode_error("invalid ASCIIHex digit"));
                    }
                    crate::parser::decode_hex(digits)?
                } else {
                    Ascii85Decoder.decode(&input)?
                };
                Ok((end, Some(bytes)))
            },
            Self::RunLength => {
                let end = run_length_end(data)?;
                Ok((end, Some(RunLengthDecoder.decode(&data[..end])?)))
            },
            Self::Dct => jpeg_end(data).map(|end| (end, None)),
            Self::Fax => Err(decode_error("cannot establish an exact boundary for a CCITT filter")),
        }
    }
}

pub(super) fn decode_error(reason: impl Into<String>) -> Error {
    Error::Decode(reason.into())
}

pub(super) fn filter_list(value: Option<&Object>) -> Result<Vec<Filter>> {
    let objects = match value {
        None | Some(Object::Null) => return Ok(Vec::new()),
        Some(Object::Array(items)) => items.as_slice(),
        Some(item) => std::slice::from_ref(item),
    };
    objects.iter().map(|item| {
        let name = item.as_name().ok_or_else(|| decode_error("stream filter must be a name"))?;
        Filter::parse(name)
    }).collect()
}

pub(super) fn decode_params(
    value: Option<&Object>,
    filter_count: usize,
) -> Result<Vec<Option<&Dictionary>>> {
    match value {
        None | Some(Object::Null) => Ok(vec![None; filter_count]),
        Some(Object::Dictionary(dict)) if filter_count == 1 => Ok(vec![Some(dict)]),
        Some(Object::Array(items)) if items.len() == filter_count => items.iter().map(|item| {
            match item {
                Object::Null => Ok(None),
                Object::Dictionary(dict) => Ok(Some(dict)),
                _ => Err(decode_error("invalid stream decode parameters")),
            }
        }).collect(),
        _ => Err(decode_error("decode parameters do not match the filter list")),
    }
}

fn integer(params: Option<&Dictionary>, name: &str, default: i64) -> Result<i64> {
    match params.and_then(|dict| dict.get(name)) {
        None => Ok(default),
        Some(value) => value.as_integer().ok_or_else(|| decode_error(format!("invalid /{name}"))),
    }
}

fn positive_integer(params: Option<&Dictionary>, name: &str, default: i64) -> Result<usize> {
    usize::try_from(integer(params, name, default)?).ok().filter(|&n| n > 0)
        .ok_or_else(|| decode_error(format!("invalid /{name}")))
}

fn append(output: &mut Vec<u8>, bytes: &[u8]) -> Result<()> {
    if bytes.len() > MAX_CONTENT_BYTES - output.len() {
        return Err(decode_error("decoded stream exceeds the content byte limit"));
    }
    output.extend_from_slice(bytes);
    Ok(())
}

fn flate(input: &[u8]) -> Result<(usize, Vec<u8>)> {
    let mut decoder = Decompress::new(true);
    let mut output = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let consumed = decoder.total_in() as usize;
        let written = decoder.total_out() as usize;
        let status = decoder.decompress(&input[consumed..], &mut buffer, FlushDecompress::None)
            .map_err(|err| decode_error(format!("invalid Flate stream: {err}")))?;
        append(&mut output, &buffer[..decoder.total_out() as usize - written])?;
        if status == Status::StreamEnd {
            return Ok((decoder.total_in() as usize, output));
        }
        if decoder.total_in() as usize == consumed && decoder.total_out() as usize == written {
            return Err(decode_error("truncated Flate stream"));
        }
    }
}

fn lzw(input: &[u8], early_change: i64) -> Result<(usize, Vec<u8>)> {
    let mut decoder = match early_change {
        0 => Decoder::new(BitOrder::Msb, 8),
        1 => Decoder::with_tiff_size_switch(BitOrder::Msb, 8),
        _ => return Err(decode_error("invalid LZW /EarlyChange")),
    };
    let mut output = Vec::new();
    let mut buffer = [0; 8192];
    let mut pos = 0;
    loop {
        // weezl can buffer input beyond the EOD code. Supply one byte at a time
        // so an inline image's boundary never includes following PDF syntax.
        let step = decoder.decode_bytes(&input[pos..(pos + 1).min(input.len())], &mut buffer);
        pos += step.consumed_in;
        append(&mut output, &buffer[..step.consumed_out])?;
        match step.status {
            Ok(LzwStatus::Done) => return Ok((pos, output)),
            Ok(LzwStatus::NoProgress) => return Err(decode_error("truncated LZW stream")),
            Ok(LzwStatus::Ok) => {},
            Err(err) => return Err(decode_error(format!("invalid LZW stream: {err}"))),
        }
    }
}

fn run_length_end(input: &[u8]) -> Result<usize> {
    let mut pos = 0;
    let mut size = 0;
    while let Some(&control) = input.get(pos) {
        let (read, write) = match control {
            0..=127 => (usize::from(control) + 1, usize::from(control) + 1),
            128 => return Ok(pos + 1),
            _ => (1, 257 - usize::from(control)),
        };
        pos += 1 + read;
        size += write;
        if size > MAX_CONTENT_BYTES {
            return Err(decode_error("RunLength stream exceeds the content byte limit"));
        }
    }
    Err(decode_error("truncated RunLength stream"))
}

fn jpeg_end(input: &[u8]) -> Result<usize> {
    if !input.starts_with(&[0xff, 0xd8]) {
        return Err(decode_error("missing JPEG SOI marker"));
    }
    let mut pos = 2;
    let mut scan = false;
    let mut saw_scan = false;
    while let Some(rest) = input.get(pos..) {
        if scan {
            let skip = rest.iter().position(|&b| b == 0xff)
                .ok_or_else(|| decode_error("missing JPEG EOI marker"))?;
            pos += skip;
        }
        if input.get(pos) != Some(&0xff) {
            break;
        }
        while input.get(pos) == Some(&0xff) {
            pos += 1;
        }
        let Some(&marker) = input.get(pos) else { break };
        pos += 1;
        match marker {
            0x00 | 0xd0..=0xd7 if scan => continue,
            0xd9 if saw_scan => return Ok(pos),
            0xc0..=0xfe if !matches!(marker, 0xd0..=0xd9) => {
                let Some(&[hi, lo]) = input.get(pos..pos + 2) else { break };
                let length = usize::from(u16::from_be_bytes([hi, lo]));
                if length < 2 {
                    break;
                }
                pos += length;
                scan = marker == 0xda;
                saw_scan |= scan;
            },
            _ => break,
        }
    }
    Err(decode_error("invalid or truncated JPEG marker sequence"))
}

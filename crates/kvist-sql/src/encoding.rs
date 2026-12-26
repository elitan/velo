//! `encode` and `decode` between `bytea` and text, and the text form of `bytea`.

use crate::error::{SqlError, SqlResult};
use crate::extensions::undefined_function;
use crate::types::{DataType, Value};

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
/// The characters of base64 in a line.
const LINE: usize = 76;

pub fn result_type(name: &str) -> Option<DataType> {
    match name {
        "encode" => Some(DataType::Text),
        "decode" => Some(DataType::Bytea),
        _ => None,
    }
}

/// Calls a function that [`result_type`] knows.
pub(crate) fn call(name: &str, args: &[Value]) -> SqlResult<Value> {
    match (name, args) {
        ("encode" | "decode", [Value::Null, _] | [_, Value::Null]) => Ok(Value::Null),
        ("encode", [Value::Bytea(data), Value::Text(format)]) => {
            encode(data, format).map(Value::Text)
        }
        // A literal or parameter that has no type yet.
        ("encode", [Value::Text(data), Value::Text(format)]) => {
            encode(&parse_bytea(data)?, format).map(Value::Text)
        }
        ("decode", [Value::Text(data), Value::Text(format)]) => {
            decode(data, format).map(Value::Bytea)
        }
        _ => Err(undefined_function(name, args)),
    }
}

fn encode(data: &[u8], format: &str) -> SqlResult<String> {
    match format.to_ascii_lowercase().as_str() {
        "hex" => Ok(encode_hex(data)),
        "base64" => Ok(encode_base64(data)),
        "escape" => Ok(encode_escape(data)),
        _ => Err(unknown_format(format)),
    }
}

fn decode(data: &str, format: &str) -> SqlResult<Vec<u8>> {
    match format.to_ascii_lowercase().as_str() {
        "hex" => decode_hex(data),
        "base64" => decode_base64(data),
        "escape" => decode_escape(data),
        _ => Err(unknown_format(format)),
    }
}

/// The input function of `bytea`, which takes both of its formats.
pub(crate) fn parse_bytea(text: &str) -> SqlResult<Vec<u8>> {
    match text.strip_prefix("\\x") {
        Some(hex) => decode_hex(hex),
        None => decode_escape(text),
    }
}

pub(crate) fn encode_hex(data: &[u8]) -> String {
    let digit = |d: u8| char::from(b"0123456789abcdef"[usize::from(d)]);
    data.iter()
        .flat_map(|b| [digit(b >> 4), digit(b & 15)])
        .collect()
}

fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\n' | '\t' | '\r')
}

/// There may be spaces between bytes, but not inside of them.
fn decode_hex(text: &str) -> SqlResult<Vec<u8>> {
    let digit = |c: char| {
        c.to_digit(16)
            .ok_or_else(|| invalid(format!("invalid hexadecimal digit: \"{c}\"")))
    };
    let mut out = Vec::with_capacity(text.len() / 2);
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if is_space(c) {
            continue;
        }
        let high = digit(c)?;
        let low = chars
            .next()
            .ok_or_else(|| invalid("invalid hexadecimal data: odd number of digits"))?;
        out.push((high << 4 | digit(low)?) as u8);
    }
    Ok(out)
}

/// A full line always ends with a newline, even the last one.
fn encode_base64(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4 * (LINE + 1) / LINE + 1);
    for line in data.chunks(LINE / 4 * 3) {
        for group in line.chunks(3) {
            let byte = |i: usize| u32::from(group.get(i).copied().unwrap_or(0));
            let bits = byte(0) << 16 | byte(1) << 8 | byte(2);
            for i in 0..4 {
                out.push(match i <= group.len() {
                    true => BASE64[(bits >> (18 - 6 * i) & 63) as usize].into(),
                    false => '=',
                });
            }
        }
        if line.len() == LINE / 4 * 3 {
            out.push('\n');
        }
    }
    out
}

fn decode_base64(text: &str) -> SqlResult<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let (mut bits, mut count) = (0u32, 0);
    // How many bytes the group with the first `=` has.
    let mut last = None;
    for c in text.chars().filter(|&c| !is_space(c)) {
        let value = if c == '=' {
            if last.is_none() {
                last = match count {
                    2 | 3 => Some(count - 1),
                    _ => return Err(invalid("unexpected \"=\" while decoding base64 sequence")),
                };
            }
            0
        } else {
            let found = BASE64.iter().position(|&b| char::from(b) == c);
            found.ok_or_else(|| {
                invalid(format!(
                    "invalid symbol \"{c}\" found while decoding base64 sequence"
                ))
            })? as u32
        };
        bits = bits << 6 | value;
        count += 1;
        if count == 4 {
            out.extend_from_slice(&bits.to_be_bytes()[1..][..last.unwrap_or(3)]);
            (bits, count) = (0, 0);
        }
    }
    if count != 0 {
        return Err(invalid("invalid base64 end sequence")
            .with_hint("Input data is missing padding, is truncated, or is otherwise corrupted."));
    }
    Ok(out)
}

fn encode_escape(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len());
    for &b in data {
        match b {
            0 | 0x80.. => out.push_str(&format!("\\{b:03o}")),
            b'\\' => out.push_str("\\\\"),
            _ => out.push(b.into()),
        }
    }
    out
}

fn decode_escape(text: &str) -> SqlResult<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    loop {
        rest = match rest {
            [] => return Ok(out),
            [
                b'\\',
                a @ b'0'..=b'3',
                b @ b'0'..=b'7',
                c @ b'0'..=b'7',
                rest @ ..,
            ] => {
                out.push((a - b'0') << 6 | (b - b'0') << 3 | (c - b'0'));
                rest
            }
            [b'\\', b'\\', rest @ ..] => {
                out.push(b'\\');
                rest
            }
            [b'\\', ..] => {
                return Err(SqlError::invalid_value(
                    "invalid input syntax for type bytea",
                ));
            }
            [b, rest @ ..] => {
                out.push(*b);
                rest
            }
        };
    }
}

fn unknown_format(format: &str) -> SqlError {
    invalid(format!("unrecognized encoding: \"{format}\""))
}

fn invalid(message: impl Into<String>) -> SqlError {
    SqlError::Pg {
        code: "22023",
        message: message.into(),
    }
}

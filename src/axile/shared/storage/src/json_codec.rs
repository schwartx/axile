//! 与 Python 互通的 JSON 编解码。历史非有限数只在词法层放行，字符串保持原义。

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

type Result<T> = std::result::Result<T, String>;

fn error(message: impl Into<String>) -> String {
    message.into()
}

// 与 json.dumps(ensure_ascii=False) 的键顺序、分隔符和浮点拼写一致。
pub(crate) fn dumps(value: &Value) -> Result<String> {
    Ok(match value {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::String(s) => serde_json::to_string(s).map_err(invalid)?,
        Value::Number(n) => number_wire(n)?,
        Value::Array(values) => format!(
            "[{}]",
            values
                .iter()
                .map(dumps)
                .collect::<Result<Vec<_>>>()?
                .join(", ")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(key, value)| Ok(format!(
                    "{}: {}",
                    serde_json::to_string(key).map_err(invalid)?,
                    dumps(value)?
                )))
                .collect::<Result<Vec<_>>>()?
                .join(", ")
        ),
    })
}
fn number_wire(n: &serde_json::Number) -> Result<String> {
    let raw = n.to_string();
    let digits = raw.strip_prefix('-').unwrap_or(&raw);
    // 大整数属于冻结证据与哈希，先转 f64 会改变原值。
    if !digits.is_empty() && digits.bytes().all(|value| value.is_ascii_digit()) {
        return Ok(if raw == "-0" { "0".into() } else { raw });
    }
    Ok({
        let f = n
            .as_f64()
            .filter(|value| value.is_finite())
            .ok_or_else(|| invalid("invalid float"))?;
        let raw = serde_json::Number::from_f64(f)
            .ok_or_else(|| invalid("invalid float"))?
            .to_string();
        let negative = raw.starts_with('-');
        let unsigned = raw.trim_start_matches('-');
        let (mantissa, explicit) = if let Some((a, b)) = unsigned.split_once(['e', 'E']) {
            (a, b.parse::<i32>().map_err(invalid)?)
        } else {
            (unsigned, 0)
        };
        let decimal = mantissa.find('.').unwrap_or(mantissa.len()) as i32;
        let digits = mantissa.replace('.', "");
        let first = digits.find(|c| c != '0');
        if let Some(first) = first {
            let exponent = explicit + decimal - first as i32 - 1;
            let significant = digits[first..].trim_end_matches('0');
            let sign = if negative { "-" } else { "" };
            if !(-4..16).contains(&exponent) {
                let mut m = significant[..1].to_string();
                if significant.len() > 1 {
                    m.push('.');
                    m.push_str(&significant[1..]);
                }
                format!(
                    "{sign}{m}e{}{:02}",
                    if exponent < 0 { "-" } else { "+" },
                    exponent.abs()
                )
            } else {
                let point = exponent + 1;
                let mut fixed = if point <= 0 {
                    format!("0.{}{}", "0".repeat((-point) as usize), significant)
                } else if point as usize >= significant.len() {
                    format!(
                        "{}{}.0",
                        significant,
                        "0".repeat(point as usize - significant.len())
                    )
                } else {
                    format!(
                        "{}.{}",
                        &significant[..point as usize],
                        &significant[point as usize..]
                    )
                };
                fixed.insert_str(0, sign);
                fixed
            }
        } else if f.is_sign_negative() {
            "-0.0".into()
        } else {
            "0.0".into()
        }
    })
}

fn invalid(message: impl std::fmt::Display) -> String {
    format!("INVALID_DATA: {message}")
}

pub fn number_value(value: f64) -> Value {
    if value.is_finite() {
        return Value::from(value);
    }
    Value::Number(serde_json::Number::from_string_unchecked(
        if value.is_nan() {
            "NaN"
        } else if value.is_sign_positive() {
            "Infinity"
        } else {
            "-Infinity"
        }
        .into(),
    ))
}

enum Piece<'a> {
    Source(&'a str),
    Number(&'static str),
}

pub(crate) fn parse_bytes(source: &[u8]) -> Result<Value> {
    let (body, width, little) = if source.starts_with(&[0xff, 0xfe, 0, 0]) {
        (&source[4..], 4, true)
    } else if source.starts_with(&[0, 0, 0xfe, 0xff]) {
        (&source[4..], 4, false)
    } else if source.starts_with(&[0xff, 0xfe]) {
        (&source[2..], 2, true)
    } else if source.starts_with(&[0xfe, 0xff]) {
        (&source[2..], 2, false)
    } else if source.starts_with(&[0xef, 0xbb, 0xbf]) {
        (&source[3..], 1, false)
    } else if source.len() >= 4 && source[0] == 0 {
        (source, if source[1] == 0 { 4 } else { 2 }, false)
    } else if source.len() >= 4 && source[1] == 0 {
        (
            source,
            if source[2] == 0 && source[3] == 0 {
                4
            } else {
                2
            },
            true,
        )
    } else if source.len() == 2 && source[0] == 0 {
        (source, 2, false)
    } else if source.len() == 2 && source[1] == 0 {
        (source, 2, true)
    } else {
        (source, 1, false)
    };
    let invalid = || error("Invalid historical JSON encoding");
    let text = match width {
        1 => std::str::from_utf8(body).map_err(|_| invalid())?.to_owned(),
        2 => {
            if body.len() % 2 != 0 {
                return Err(invalid());
            }
            let units = body.chunks_exact(2).map(|chunk| {
                if little {
                    u16::from_le_bytes([chunk[0], chunk[1]])
                } else {
                    u16::from_be_bytes([chunk[0], chunk[1]])
                }
            });
            char::decode_utf16(units)
                .collect::<std::result::Result<String, _>>()
                .map_err(|_| invalid())?
        }
        _ => {
            if body.len() % 4 != 0 {
                return Err(invalid());
            }
            body.chunks_exact(4)
                .map(|chunk| {
                    let bytes = [chunk[0], chunk[1], chunk[2], chunk[3]];
                    char::from_u32(if little {
                        u32::from_le_bytes(bytes)
                    } else {
                        u32::from_be_bytes(bytes)
                    })
                    .ok_or_else(invalid)
                })
                .collect::<Result<String>>()?
        }
    };
    parse(&text)
}

pub(crate) fn parse(source: &str) -> Result<Value> {
    let bytes = source.as_bytes();
    let mut pieces = Vec::new();
    let mut strings = BTreeSet::new();
    let mut index = 0;
    let mut start = 0;
    while index < bytes.len() {
        if bytes[index] == b'"' {
            let begin = index;
            index += 1;
            while index < bytes.len() {
                match bytes[index] {
                    b'\\' => index += 2,
                    b'"' => {
                        index += 1;
                        break;
                    }
                    _ => index += 1,
                }
            }
            let encoded = source
                .get(begin..index)
                .ok_or_else(|| error("Invalid historical JSON string"))?;
            strings.insert(
                serde_json::from_str::<String>(encoded)
                    .map_err(|_| error("Invalid historical JSON string"))?,
            );
            continue;
        }
        let token = [
            ("-Infinity", "-Infinity"),
            ("Infinity", "Infinity"),
            ("NaN", "NaN"),
        ]
        .into_iter()
        .find(|(token, _)| source[index..].starts_with(token));
        if let Some((token, number)) = token {
            if source[index + token.len()..].trim_start().starts_with(':') {
                return Err(error("Invalid historical JSON object key"));
            }
            pieces.push(Piece::Source(&source[start..index]));
            pieces.push(Piece::Number(number));
            index += token.len();
            start = index;
        } else {
            index += 1;
            while index < bytes.len() && !source.is_char_boundary(index) {
                index += 1;
            }
        }
    }
    if pieces.is_empty() {
        return serde_json::from_str(source).map_err(|_| error("Invalid historical JSON"));
    }
    pieces.push(Piece::Source(&source[start..]));
    let mut markers = BTreeMap::new();
    let mut result = String::with_capacity(source.len());
    let mut counter = 0;
    for piece in pieces {
        match piece {
            Piece::Source(text) => result.push_str(text),
            Piece::Number(number) => {
                let marker = loop {
                    let candidate = format!("\u{0}axile-historical-number:{counter}");
                    counter += 1;
                    if !strings.contains(&candidate) {
                        break candidate;
                    }
                };
                result.push_str(
                    &serde_json::to_string(&marker)
                        .map_err(|failure| error(failure.to_string()))?,
                );
                markers.insert(marker, number);
            }
        }
    }
    let mut value: Value =
        serde_json::from_str(&result).map_err(|_| error("Invalid historical JSON"))?;
    restore_numbers(&mut value, &markers);
    Ok(value)
}

fn restore_numbers(value: &mut Value, markers: &BTreeMap<String, &str>) {
    match value {
        Value::String(text) => {
            if let Some(number) = markers.get(text) {
                *value = Value::Number(serde_json::Number::from_string_unchecked((*number).into()));
            }
        }
        Value::Array(values) => {
            for value in values {
                restore_numbers(value, markers);
            }
        }
        Value::Object(values) => {
            for value in values.values_mut() {
                restore_numbers(value, markers);
            }
        }
        _ => {}
    }
}

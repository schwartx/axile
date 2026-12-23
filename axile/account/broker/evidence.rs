//! Convert borrowed broker fields once, before returning control to the plugin.
use super::*;
use axile_accounting::{activity::NativeIdentity, RawPayload};

pub(super) fn identity(value: &AxIdentity) -> Result<Option<NativeIdentity>> {
    let fields = unsafe { slice(value.fields, value.count)? };
    if value.fields.is_null() {
        return Ok(None);
    }
    let mut map = NativeIdentity::with_capacity(fields.len());
    for field in fields {
        let key = text(&field.key)?.to_owned();
        if map.insert(key, text(&field.value)?.to_owned()).is_some() {
            return Err(Error::invalid("委托身份字段重复"));
        }
    }
    Ok(Some(map))
}

// Preserve the public raw text contract for storage and display, including
// numeric lexemes too precise for f64. Never interpret a field as a JSON tree.
fn write_value(
    out: &mut Vec<u8>,
    field: &AxRawField,
    rest: &mut &[AxRawField],
    depth: usize,
) -> Result<()> {
    if field.children != 0 && !matches!(field.kind, AX_RAW_OBJECT | AX_RAW_ARRAY) {
        return Err(Error::invalid("标量凭据不能包含子项"));
    }
    match field.kind {
        AX_RAW_NULL => out.extend_from_slice(b"null"),
        AX_RAW_TRUE => out.extend_from_slice(b"true"),
        AX_RAW_FALSE => out.extend_from_slice(b"false"),
        AX_RAW_STRING => serde_json::to_writer(out, text(&field.text)?)?,
        AX_RAW_INTEGER => serde_json::to_writer(out, &field.integer)?,
        AX_RAW_FLOAT if field.number.is_finite() => serde_json::to_writer(out, &field.number)?,
        AX_RAW_DECIMAL => {
            let token = text(&field.text)?;
            if !matches!(token.as_bytes().first(), Some(b'-' | b'0'..=b'9'))
                || !token.as_bytes().last().is_some_and(u8::is_ascii_digit)
                || serde_json::from_str::<serde::de::IgnoredAny>(token).is_err()
            {
                return Err(Error::invalid("柜台原始凭据数值无效"));
            }
            out.extend_from_slice(token.as_bytes());
        }
        AX_RAW_ARRAY | AX_RAW_OBJECT if depth < 128 => {
            let object = field.kind == AX_RAW_OBJECT;
            out.push(if object { b'{' } else { b'[' });
            for i in 0..field.children {
                write_field(out, rest, object, i != 0, depth + 1)?;
            }
            out.push(if object { b'}' } else { b']' });
        }
        _ => return Err(Error::invalid("柜台原始凭据类型或层级无效")),
    }
    Ok(())
}

fn write_field(
    out: &mut Vec<u8>,
    rest: &mut &[AxRawField],
    object: bool,
    comma: bool,
    depth: usize,
) -> Result<()> {
    let (field, tail) = rest
        .split_first()
        .ok_or_else(|| Error::invalid("柜台原始凭据缺少子项"))?;
    *rest = tail;
    if comma {
        out.push(b',');
    }
    if object {
        serde_json::to_writer(&mut *out, text(&field.key)?)?;
        out.push(b':');
    } else if field.key.len != 0 {
        return Err(Error::invalid("数组元素不能指定键"));
    }
    write_value(out, field, rest, depth)
}

pub(super) fn raw(value: &AxRaw) -> Result<RawPayload> {
    let mut fields = unsafe { slice(value.fields, value.count)? };
    if value.fields.is_null() {
        return Ok(text(&value.original)?.into());
    }
    if value.original.len != 0 {
        return Err(Error::invalid("柜台原始凭据来源重复"));
    }
    let mut out = Vec::with_capacity(2 + fields.len() * 24);
    out.push(b'{');
    while !fields.is_empty() {
        let comma = out.len() != 1;
        write_field(&mut out, &mut fields, true, comma, 0)?;
    }
    out.push(b'}');
    Ok(std::str::from_utf8(&out)
        .map_err(|_| Error::invalid("柜台原始凭据编码无效"))?
        .into())
}

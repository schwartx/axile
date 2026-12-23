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

// Lengths refer to consecutive UTF-8 fragments in a single owned buffer.
// No ABI pointer, exchange object or plugin code survives the callback.
enum ValueKind {
    Null,
    Bool(bool),
    String(usize),
    Decimal(usize),
    Integer(i64),
    Float(f64),
    Array(u32),
    Object(u32),
}

struct Evidence {
    text: String,
    fields: Vec<(usize, ValueKind)>,
}

impl Evidence {
    fn store(&mut self, s: &str) -> usize {
        self.text.push_str(s);
        s.len()
    }

    #[inline]
    fn capture(&mut self, rest: &mut &[AxRawField], object: bool, depth: usize) -> Result<()> {
        let (field, tail) = rest
            .split_first()
            .ok_or_else(|| Error::invalid("柜台原始凭据缺少子项"))?;
        *rest = tail;
        if !object && field.key.len != 0 {
            return Err(Error::invalid("数组元素不能指定键"));
        }
        let key = self.store(text(&field.key)?);
        let value = self.value(field, depth)?;
        self.fields.push((key, value));
        if field.children != 0 {
            self.children(field, rest, depth)?;
        }
        Ok(())
    }

    fn children(
        &mut self,
        field: &AxRawField,
        rest: &mut &[AxRawField],
        depth: usize,
    ) -> Result<()> {
        for _ in 0..field.children {
            self.capture(rest, field.kind == AX_RAW_OBJECT, depth + 1)?;
        }
        Ok(())
    }

    #[inline]
    fn value(&mut self, field: &AxRawField, depth: usize) -> Result<ValueKind> {
        if field.children != 0 && !matches!(field.kind, AX_RAW_OBJECT | AX_RAW_ARRAY) {
            return Err(Error::invalid("标量凭据不能包含子项"));
        }
        Ok(match field.kind {
            AX_RAW_NULL => ValueKind::Null,
            AX_RAW_TRUE | AX_RAW_FALSE => ValueKind::Bool(field.kind == AX_RAW_TRUE),
            AX_RAW_STRING => ValueKind::String(self.store(text(&field.text)?)),
            AX_RAW_INTEGER => ValueKind::Integer(field.integer),
            AX_RAW_FLOAT if field.number.is_finite() => ValueKind::Float(field.number),
            AX_RAW_DECIMAL => {
                let token = text(&field.text)?;
                if !matches!(token.as_bytes().first(), Some(b'-' | b'0'..=b'9'))
                    || !token.as_bytes().last().is_some_and(u8::is_ascii_digit)
                    || serde_json::from_str::<serde::de::IgnoredAny>(token).is_err()
                {
                    return Err(Error::invalid("柜台原始凭据数值无效"));
                }
                ValueKind::Decimal(self.store(token))
            }
            AX_RAW_ARRAY if depth < 128 => ValueKind::Array(field.children),
            AX_RAW_OBJECT if depth < 128 => ValueKind::Object(field.children),
            _ => return Err(Error::invalid("柜台原始凭据类型或层级无效")),
        })
    }

    fn render(self) -> String {
        let mut out = Vec::with_capacity(self.text.len() + self.fields.len() * 9 + 2);
        let mut fields = self.fields.into_iter();
        let mut text = self.text.as_str();
        out.push(b'{');
        while !fields.as_slice().is_empty() {
            let comma = out.len() != 1;
            write_field(&mut out, &mut fields, &mut text, true, comma);
        }
        out.push(b'}');
        String::from_utf8(out).expect("JSON is UTF-8")
    }
}

fn take<'a>(text: &mut &'a str, len: usize) -> &'a str {
    let (part, rest) = text.split_at(len);
    *text = rest;
    part
}

fn write_field(
    out: &mut Vec<u8>,
    fields: &mut std::vec::IntoIter<(usize, ValueKind)>,
    text: &mut &str,
    object: bool,
    comma: bool,
) {
    let (key, value) = fields.next().expect("validated field count");
    if comma {
        out.push(b',');
    }
    if object {
        serde_json::to_writer(&mut *out, take(text, key)).expect("write to Vec");
        out.push(b':');
    }
    match value {
        ValueKind::Null => out.extend_from_slice(b"null"),
        ValueKind::Bool(true) => out.extend_from_slice(b"true"),
        ValueKind::Bool(false) => out.extend_from_slice(b"false"),
        ValueKind::String(n) => serde_json::to_writer(out, take(text, n)).expect("write to Vec"),
        ValueKind::Decimal(n) => out.extend_from_slice(take(text, n).as_bytes()),
        ValueKind::Integer(i) => serde_json::to_writer(out, &i).expect("write to Vec"),
        ValueKind::Float(f) => serde_json::to_writer(out, &f).expect("write to Vec"),
        ValueKind::Array(n) | ValueKind::Object(n) => {
            let object = matches!(value, ValueKind::Object(_));
            out.push(if object { b'{' } else { b'[' });
            for i in 0..n {
                write_field(out, fields, text, object, i != 0);
            }
            out.push(if object { b'}' } else { b']' });
        }
    }
}

pub(super) fn raw(value: &AxRaw) -> Result<RawPayload> {
    let mut fields = unsafe { slice(value.fields, value.count)? };
    if value.fields.is_null() {
        return Ok(text(&value.original)?.into());
    }
    if value.original.len != 0 {
        return Err(Error::invalid("柜台原始凭据来源重复"));
    }
    // Reserve for short exchange keys, with a minimum for small fills whose
    // projected keys (execution_type, realized_pnl, ...) are longer.
    let mut evidence = Evidence {
        text: String::with_capacity((fields.len() * 7).max(64)),
        fields: Vec::with_capacity(fields.len()),
    };
    while !fields.is_empty() {
        evidence.capture(&mut fields, true, 0)?;
    }
    Ok(RawPayload::deferred(move || evidence.render()))
}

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

// A private, in-memory stream. Each field has a one-byte kind, an object key
// (omitted in arrays), then text, a native number or a direct child count.
// No ABI pointer survives the callback. Only validated streams reach render.
struct Evidence(Vec<u8>);

impl Evidence {
    fn length(&mut self, n: usize) {
        if n < 255 {
            self.0.push(n as u8);
        } else {
            self.0.push(255);
            self.0.extend_from_slice(&n.to_ne_bytes());
        }
    }

    fn store(&mut self, text: &str) {
        self.length(text.len());
        self.0.extend_from_slice(text.as_bytes());
    }

    #[inline]
    fn capture(&mut self, rest: &mut &[AxRawField], object: bool, depth: usize) -> Result<()> {
        let (field, tail) = rest
            .split_first()
            .ok_or_else(|| Error::invalid("柜台原始凭据缺少子项"))?;
        *rest = tail;
        if field.children != 0 && !matches!(field.kind, AX_RAW_OBJECT | AX_RAW_ARRAY) {
            return Err(Error::invalid("标量凭据不能包含子项"));
        }
        self.0.push(field.kind as u8);
        if object {
            self.store(text(&field.key)?);
        } else if field.key.len != 0 {
            return Err(Error::invalid("数组元素不能指定键"));
        }
        match field.kind {
            AX_RAW_NULL | AX_RAW_TRUE | AX_RAW_FALSE => {}
            AX_RAW_STRING => self.store(text(&field.text)?),
            AX_RAW_INTEGER => self.0.extend_from_slice(&field.integer.to_ne_bytes()),
            AX_RAW_FLOAT if field.number.is_finite() => {
                self.0.extend_from_slice(&field.number.to_ne_bytes())
            }
            AX_RAW_DECIMAL => {
                let token = text(&field.text)?;
                if !matches!(token.as_bytes().first(), Some(b'-' | b'0'..=b'9'))
                    || !token.as_bytes().last().is_some_and(u8::is_ascii_digit)
                    || serde_json::from_str::<serde::de::IgnoredAny>(token).is_err()
                {
                    return Err(Error::invalid("柜台原始凭据数值无效"));
                }
                self.store(token);
            }
            AX_RAW_ARRAY | AX_RAW_OBJECT if depth < 128 => self.children(field, rest, depth)?,
            _ => return Err(Error::invalid("柜台原始凭据类型或层级无效")),
        }
        Ok(())
    }

    fn children(
        &mut self,
        field: &AxRawField,
        rest: &mut &[AxRawField],
        depth: usize,
    ) -> Result<()> {
        self.length(field.children as usize);
        for _ in 0..field.children {
            self.capture(rest, field.kind == AX_RAW_OBJECT, depth + 1)?;
        }
        Ok(())
    }

    fn render(self) -> String {
        let mut input = Fields(&self.0);
        let mut out = Vec::with_capacity(self.0.len() * 3 / 2 + 2);
        out.push(b'{');
        while !input.0.is_empty() {
            let comma = out.len() != 1;
            input.write_field(&mut out, true, comma);
        }
        out.push(b'}');
        String::from_utf8(out).expect("JSON is UTF-8")
    }
}

struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn bytes<const N: usize>(&mut self) -> [u8; N] {
        let (bytes, rest) = self.0.split_first_chunk().expect("validated field");
        self.0 = rest;
        *bytes
    }

    fn length(&mut self) -> usize {
        match self.bytes::<1>()[0] {
            255 => usize::from_ne_bytes(self.bytes()),
            n => n as usize,
        }
    }

    fn text(&mut self) -> &'a str {
        let len = self.length();
        let bytes = self.0.split_off(..len).expect("validated length");
        std::str::from_utf8(bytes).expect("validated UTF-8")
    }

    fn write_field(&mut self, out: &mut Vec<u8>, object: bool, comma: bool) {
        let kind = u32::from(self.bytes::<1>()[0]);
        if comma {
            out.push(b',');
        }
        if object {
            serde_json::to_writer(&mut *out, self.text()).expect("write to Vec");
            out.push(b':');
        }
        match kind {
            AX_RAW_NULL => out.extend_from_slice(b"null"),
            AX_RAW_TRUE => out.extend_from_slice(b"true"),
            AX_RAW_FALSE => out.extend_from_slice(b"false"),
            AX_RAW_STRING => serde_json::to_writer(out, self.text()).expect("write to Vec"),
            AX_RAW_DECIMAL => out.extend_from_slice(self.text().as_bytes()),
            AX_RAW_INTEGER => {
                serde_json::to_writer(out, &i64::from_ne_bytes(self.bytes())).expect("write to Vec")
            }
            AX_RAW_FLOAT => {
                serde_json::to_writer(out, &f64::from_ne_bytes(self.bytes())).expect("write to Vec")
            }
            AX_RAW_OBJECT | AX_RAW_ARRAY => {
                let object = kind == AX_RAW_OBJECT;
                out.push(if object { b'{' } else { b'[' });
                for i in 0..self.length() {
                    self.write_field(out, object, i != 0);
                }
                out.push(if object { b'}' } else { b']' });
            }
            _ => unreachable!("validated kind"),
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
    // Reserve for short exchange fields or one small fill projection.
    let mut evidence = Evidence(Vec::with_capacity((fields.len() * 10).max(80)));
    while !fields.is_empty() {
        evidence.capture(&mut fields, true, 0)?;
    }
    if evidence.0.capacity() > evidence.0.len() + 32 {
        evidence.0.shrink_to_fit();
    }
    Ok(RawPayload::deferred(move || evidence.render()))
}

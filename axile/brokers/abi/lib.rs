//! Shared declarations generated from the public C header.
include!(concat!(env!("OUT_DIR"), "/abi.rs"));

impl AxStr {
    /// The caller must keep the backing storage alive through the foreign call.
    pub fn borrow(value: &str) -> Self {
        Self {
            data: value.as_ptr(),
            len: value.len(),
        }
    }

    /// # Safety
    /// The producer keeps the slice readable and immutable for the borrow.
    pub unsafe fn text(&self) -> Result<&str, &'static str> {
        if self.len == 0 {
            return Ok("");
        }
        if self.data.is_null() || self.len > isize::MAX as usize {
            return Err("invalid AxStr");
        }
        std::str::from_utf8(std::slice::from_raw_parts(self.data, self.len))
            .map_err(|_| "invalid UTF-8 in AxStr")
    }
}

impl AxIdentity {
    /// Keep the map and this returned field array alive through the call.
    pub fn fields(map: &std::collections::HashMap<String, String>) -> Vec<AxIdentityField> {
        map.iter()
            .map(|(k, v)| AxIdentityField {
                key: AxStr::borrow(k),
                value: AxStr::borrow(v),
            })
            .collect()
    }

    pub fn borrow(fields: Option<&[AxIdentityField]>) -> Self {
        fields.map_or_else(Self::default, |items| Self {
            fields: items.as_ptr(),
            count: items.len(),
        })
    }
}

impl AxRaw {
    /// All underlying strings and the array must outlive the callback.
    pub fn borrow(fields: &[AxRawField]) -> Self {
        Self {
            fields: fields.as_ptr(),
            count: fields.len(),
            ..Self::default()
        }
    }
}

/// Collect one synchronous JSON response (manifest or host lookup).
pub fn json_reply(invoke: impl FnOnce(&AxCall) -> i32) -> (i32, String) {
    unsafe extern "C" fn copy(ctx: *mut std::ffi::c_void, value: AxStr) {
        if let Ok(s) = value.text() {
            *ctx.cast::<String>() = s.to_owned();
        }
    }
    let mut data = String::new();
    let call = AxCall {
        ctx: std::ptr::from_mut(&mut data).cast(),
        result: Some(copy),
        error: Some(copy),
        ..Default::default()
    };
    (invoke(&call), data)
}

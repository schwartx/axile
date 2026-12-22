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

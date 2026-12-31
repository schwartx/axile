//! Shared declarations generated from the public plugin C header.
use std::ffi::c_char;
include!(concat!(env!("OUT_DIR"), "/abi.rs"));

pub use AX_FAILED as FAILED;
pub use AX_INVALID as INVALID;
pub use AX_RECOVERY as RECOVERY;
pub use AX_STALE as STALE;
pub use AX_UNSUPPORTED as UNSUPPORTED;
pub use {
    AxileBytes as Bytes, AxileEventV1 as Event, AxileHostV1 as Host, AxileInitV1 as Init,
    AxilePluginV1 as Plugin, AxileRequestV1 as Request, AXILE_ABI as ABI,
};
pub const START: u32 = AX_START as u32;
pub const QUOTE: u32 = AX_QUOTE as u32;
pub const PROGRESS: u32 = AX_PROGRESS as u32;
pub const ORDER: u32 = AX_ORDER as u32;
pub const LIMIT: u32 = AX_LIMIT as u32;
pub const MARKET: u32 = AX_MARKET as u32;
pub const CANCEL: u32 = AX_CANCEL as u32;
pub const PREPARE_REPLACE: u32 = AX_PREPARE_REPLACE as u32;
pub const REPLACE: u32 = AX_REPLACE as u32;
pub const WAIT_ORDER: u32 = AX_WAIT_ORDER as u32;
pub const WAIT_QUOTE: u32 = AX_WAIT_QUOTE as u32;
pub const TIMER: u32 = AX_TIMER as u32;
pub const TRADE: u32 = AX_TRADE as u32;
pub const TRACE: u32 = AX_TRACE as u32;
pub const FINISH: u32 = AX_FINISH as u32;
pub const ORDERS: u32 = AX_ORDERS as u32;
pub const TRADES: u32 = AX_TRADES as u32;
pub const STREAM_OPEN: u32 = AX_STREAM_OPEN as u32;
pub const STREAM_CLOSE: u32 = AX_STREAM_CLOSE as u32;
pub const MARKET_TRADE: u32 = AX_MARKET_TRADE as u32;
pub const VOLUME: u32 = AX_VOLUME as u32;
pub const MEMORY: u32 = AX_MEMORY as u32;
pub const CLOCK: u32 = AX_CLOCK as u32;
pub const EXERCISE: u32 = AX_EXERCISE as u32;
pub const PROTECTED: u32 = AX_PROTECTED as u32;
pub const PROTECT_POSITION: u32 = AX_PROTECT_POSITION as u32;
pub const CANCEL_PROTECTION: u32 = AX_CANCEL_PROTECTION as u32;
pub const CONDITIONAL_DETAIL: u32 = AX_CONDITIONAL_DETAIL as u32;
pub const RESIDENT: u32 = AX_RESIDENT as u32;
pub const DIRECT: u32 = AX_DIRECT as u32;
pub const WAKE: u32 = AX_WAKE as u32;
impl Request {
    pub fn until(value: impl Into<Option<f64>>) -> Self {
        let value = value.into();
        Self {
            deadline: value.unwrap_or_default(),
            no_deadline: value.is_none().into(),
            ..Self::default()
        }
    }
    pub fn deadline(&self) -> Option<f64> {
        (self.no_deadline == 0).then_some(self.deadline)
    }
    /// Both adapters must reject an explicit zero before the Driver can size an order.
    pub fn valid_input(&self) -> bool {
        self.quantity.is_finite()
            && match self.has_quantity {
                0 => self.quantity == 0.,
                1 => {
                    self.quantity > 0.
                        && matches!(self.op, LIMIT | MARKET | PROTECTED | DIRECT | REPLACE)
                }
                _ => false,
            }
            && (self.has_retry_after == 0
                || self.has_retry_after == 1
                    && self.op == FINISH
                    && self.retry_after.is_finite()
                    && self.retry_after >= 0.)
            && self.retain <= 1
            && (self.retain == 0 || matches!(self.op, LIMIT | MARKET | PROTECTED))
            && self.details <= 1
            && self.market <= 1
            && self.or_quote <= 1
            && self.blocked <= 1
            && (self.stream == 0 || matches!(self.op, WAIT_QUOTE | STREAM_CLOSE))
            && (self.no_deadline == 0
                || self.no_deadline == 1 && self.deadline == 0. && self.op != TIMER)
            && self.deadline.is_finite()
            && self.deadline >= 0.
            && (!(self.op == LIMIT
                || matches!(self.op, REPLACE | PROTECTED | DIRECT) && self.market == 0)
                || self.price.is_finite() && self.price > 0.)
    }
}
impl Bytes {
    pub fn new(data: &[u8]) -> Self {
        Self {
            data: data.as_ptr(),
            len: data.len(),
        }
    }
    /// # Safety
    /// The caller guarantees a readable span for the duration of the borrow.
    pub unsafe fn read(&self) -> &[u8] {
        if self.len == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(self.data, self.len)
        }
    }
}
pub fn put(dst: &mut [c_char], value: &str) {
    let mut n = value.len().min(dst.len() - 1);
    while !value.is_char_boundary(n) {
        n -= 1;
    }
    for (dst, byte) in dst[..n].iter_mut().zip(value.bytes()) {
        *dst = byte as c_char;
    }
    dst[n] = 0;
}
pub fn text(data: &[c_char]) -> &str {
    // C char may be signed. Both representations have byte alignment and size.
    let data = unsafe { std::slice::from_raw_parts(data.as_ptr().cast::<u8>(), data.len()) };
    let n = data.iter().position(|b| *b == 0).unwrap_or(data.len());
    std::str::from_utf8(&data[..n]).unwrap_or("invalid UTF-8")
}
macro_rules! zero_default {
    ($t:ty) => {
        impl Default for $t {
            fn default() -> Self {
                // C record containing only numbers and byte arrays.
                let mut v: Self = unsafe { std::mem::zeroed() };
                v.size = std::mem::size_of::<Self>() as u32;
                v
            }
        }
    };
}
zero_default!(Request);
zero_default!(Event);

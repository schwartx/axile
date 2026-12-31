//! Layout mirror of include/axile_plugin.h. No engine or language-runtime dependencies.
use std::ffi::c_void;
pub const ABI: u32 = 1;
pub const INVALID: i32 = -1;
pub const STALE: i32 = -2;
pub const UNSUPPORTED: i32 = -3;
pub const FAILED: i32 = -4;
pub const START: u32 = 0;
pub const QUOTE: u32 = 1;
pub const PROGRESS: u32 = 2;
pub const ORDER: u32 = 3;
pub const LIMIT: u32 = 4;
pub const MARKET: u32 = 5;
pub const CANCEL: u32 = 6;
pub const PREPARE_REPLACE: u32 = 7;
pub const REPLACE: u32 = 8;
pub const WAIT_ORDER: u32 = 9;
pub const WAIT_QUOTE: u32 = 10;
pub const TIMER: u32 = 11;
pub const TRADE: u32 = 12;
pub const TRACE: u32 = 13;
pub const FINISH: u32 = 14;
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Bytes {
    pub data: *const u8,
    pub len: usize,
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
pub fn put(dst: &mut [u8], value: &str) {
    let mut n = value.len().min(dst.len() - 1);
    while !value.is_char_boundary(n) {
        n -= 1;
    }
    dst[..n].copy_from_slice(&value.as_bytes()[..n]);
    dst[n] = 0;
}
pub fn text(data: &[u8]) -> &str {
    let n = data.iter().position(|b| *b == 0).unwrap_or(data.len());
    std::str::from_utf8(&data[..n]).unwrap_or("invalid UTF-8")
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Request {
    pub size: u32,
    pub op: u32,
    pub handle: u64,
    pub deadline: f64,
    pub quantity: f64,
    pub price: f64,
    pub market: u32,
    pub or_quote: u32,
    pub blocked: u32,
    pub code: [u8; 96],
    pub message: [u8; 512],
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Event {
    pub size: u32,
    pub op: u32,
    pub ticket: u64,
    pub handle: u64,
    pub now: f64,
    pub start: f64,
    pub tick: f64,
    pub bid: f64,
    pub ask: f64,
    pub last: f64,
    pub price: f64,
    pub initial_price: f64,
    pub quantity: f64,
    pub filled: f64,
    pub pending: f64,
    pub remaining: f64,
    pub available: f64,
    pub initial: f64,
    pub target: f64,
    pub position: [f64; 5],
    pub retry_after: f64,
    pub buy: u32,
    pub closing: u32,
    pub clearing: u32,
    pub book_valid: u32,
    pub confirmed: u32,
    pub finished: u32,
    pub blocked: u32,
    pub status: [u8; 32],
    pub code: [u8; 96],
    pub message: [u8; 512],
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
#[repr(C)]
pub struct Host {
    pub abi: u32,
    pub size: u32,
    pub request: unsafe extern "C" fn(u64, *const Request) -> i32,
    pub extension: unsafe extern "C" fn(u64, u32, u32, *mut *const c_void) -> i32,
}
#[repr(C)]
#[derive(Default)]
pub struct Plugin {
    pub abi: u32,
    pub size: u32,
    pub id: Bytes,
    pub version: Bytes,
    pub validate: Option<unsafe extern "C" fn(Bytes) -> i32>,
    pub create: Option<unsafe extern "C" fn(Bytes, Bytes, Bytes) -> *mut c_void>,
    pub on_event: Option<unsafe extern "C" fn(*mut c_void, *const Host, u64, *const Event) -> i32>,
    pub stop: Option<unsafe extern "C" fn(*mut c_void)>,
    pub destroy: Option<unsafe extern "C" fn(*mut c_void)>,
}
pub type Init = unsafe extern "C" fn(*mut Plugin) -> i32;

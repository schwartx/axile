//! Settlement diagnostics borrow the existing report until emit returns.
use super::*;
use std::sync::OnceLock;

static SINK: OnceLock<(u32, AxTraceEmit)> = OnceLock::new();
struct Schemas([AxTraceLayout; 2]);
// SAFETY: descriptors and type codes have static, immutable storage.
unsafe impl Sync for Schemas {}

const fn schema(site: u32, tags: &'static [u8]) -> AxTraceLayout {
    AxTraceLayout {
        site,
        types: AxStr {
            data: tags.as_ptr(),
            len: tags.len(),
        },
    }
}
static SCHEMAS: Schemas = Schemas([
    schema(121, &[6, 5, 5, 5, 5, 5, 5, 5, 5, 5, 1]),
    schema(122, &[6, 5, 5, 5, 5, 5, 1]),
]);

unsafe extern "C" fn ready(base: u32, emit: AxTraceEmit) {
    let _ = SINK.set((base, emit));
}

#[no_mangle]
unsafe extern "C" fn axile_broker_schemas_v1(
    count: *mut usize,
    install: *mut AxTraceReady,
) -> *const AxTraceLayout {
    *count = SCHEMAS.0.len();
    *install = Some(ready);
    SCHEMAS.0.as_ptr()
}

fn text(s: &str) -> AxTraceValue {
    AxTraceValue {
        data: S::borrow(s),
        bits: 0,
    }
}
fn number(v: &Value) -> AxTraceValue {
    AxTraceValue {
        bits: v.as_f64().unwrap_or(f64::NAN).to_bits(),
        ..Default::default()
    }
}
fn flag(v: &Value) -> AxTraceValue {
    AxTraceValue {
        bits: u64::from(*v == true),
        ..Default::default()
    }
}

pub(super) fn settlement(data: &Value) {
    let Some(&(base, Some(emit))) = SINK.get() else {
        return;
    };
    let report = &data["report"];
    let fields = [
        text(data["status"].as_str().unwrap_or_default()),
        number(&data["margin"]),
        number(&data["maintenance"]),
        number(&data["unrealized"]),
        number(&report["fee"]),
        number(&report["funding"]),
        number(&report["realized"]),
        number(&report["settlement"]),
        number(&report["liquidation_fee"]),
        number(&report["shortfall"]),
        flag(&report["liquidated"]),
    ];
    assert_eq!(fields.len(), SCHEMAS.0[0].types.len);
    unsafe { emit((base + 1) * 2, &SCHEMAS.0[0], fields.as_ptr()) };
}

pub(super) fn position(key: &str, leg: &Value, detail: &Value) {
    let Some(&(base, Some(emit))) = SINK.get() else {
        return;
    };
    let fields = [
        text(key),
        number(&detail["notional"]),
        number(&detail["margin"]),
        number(&detail["maintenance"]),
        number(&detail["unrealized"]),
        number(&leg["mark"]),
        flag(&leg["pending"]),
    ];
    assert_eq!(fields.len(), SCHEMAS.0[1].types.len);
    unsafe { emit((base + 2) * 2, &SCHEMAS.0[1], fields.as_ptr()) };
}

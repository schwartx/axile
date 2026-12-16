//! 平仓报单使用渠道提供的同一份库存快照，不按手续费推断成交归属。
use crate::product_index::product_index;
use pyo3::{exceptions::PyValueError, prelude::*, types::PyDict};

const YESTERDAY: &str = "yesterday_first";
const TODAY: &str = "today_first";

#[pyfunction]
fn futures_close_presets(compressed: bool) -> &'static [u8] {
    if compressed {
        include_bytes!(concat!(env!("OUT_DIR"), "/presets.json.zst"))
    } else {
        include_bytes!(concat!(env!("OUT_DIR"), "/presets.json"))
    }
}

#[pyfunction]
fn futures_product(symbol: &str) -> Option<String> {
    let local = symbol.rsplit('.').next()?;
    let split = local.bytes().position(|b| !b.is_ascii_alphabetic())?;
    let (code, month) = local.split_at(split);
    (!code.is_empty() && matches!(month.len(), 3 | 4) && month.bytes().all(|b| b.is_ascii_digit()))
        .then(|| code.to_ascii_uppercase())
}

fn futures_close_priority(product: &str) -> Option<&'static str> {
    let priorities = include_bytes!(concat!(env!("OUT_DIR"), "/priorities.bin"));
    match priorities[product_index(product)?] {
        b'Y' => Some(YESTERDAY),
        b'T' => Some(TODAY),
        _ => None,
    }
}

fn rule_priority(
    product: Option<&str>,
    overrides: &Bound<'_, PyDict>,
    fallback: String,
) -> PyResult<(String, &'static str)> {
    if let Some(code) = product {
        if let Some(priority) = overrides.get_item(code)? {
            return Ok((priority.extract()?, "override"));
        }
        if let Some(priority) = futures_close_priority(code) {
            return Ok((priority.into(), "preset"));
        }
    }
    Ok((fallback, "default"))
}

#[pyfunction]
fn compare_commission(ym: f64, yv: f64, tm: f64, tv: f64) -> Option<&'static str> {
    if ym == tm && yv == tv {
        Some("equal")
    } else if ym <= tm && yv <= tv {
        Some(YESTERDAY)
    } else if tm <= ym && tv <= yv {
        Some(TODAY)
    } else {
        None
    }
}

type Inventory = (f64, f64);

type PositionRow = (f64, f64, f64, f64);
type CloseDecision = (Option<String>, String, &'static str, Option<Inventory>);

#[pyfunction]
#[pyo3(signature = (symbol, volume, rows, overrides, fallback))]
fn prepare_close(
    symbol: &str,
    volume: f64,
    rows: Option<Vec<PositionRow>>,
    overrides: &Bound<'_, PyDict>,
    fallback: String,
) -> PyResult<CloseDecision> {
    if !volume.is_finite() {
        return Err(PyValueError::new_err(format!(
            "{symbol}: 平仓量必须是有限数值"
        )));
    }
    let inventory = rows
        .map(|rows| close_inventory(symbol, volume, rows))
        .transpose()?;
    let product = futures_product(symbol);
    let (priority, source) = rule_priority(product.as_deref(), overrides, fallback)?;
    Ok((product, priority, source, inventory))
}

fn close_inventory(symbol: &str, volume: f64, rows: Vec<PositionRow>) -> PyResult<Inventory> {
    let (mut yesterday, mut available) = (0., 0.);
    for (total, free, td, yd) in rows {
        if !td.is_finite()
            || !yd.is_finite()
            || td < 0.
            || yd < 0.
            || !total.is_finite()
            || !free.is_finite()
            || (td + yd - total).abs() > 1e-6
        {
            return Err(PyValueError::new_err(format!(
                "{symbol}: 今昨仓明细缺失或不一致，拒绝猜测平仓标志"
            )));
        }
        if free < total {
            return Err(PyValueError::new_err(format!(
                "{symbol}: 持仓存在冻结量，无法安全分配今昨平仓"
            )));
        }
        yesterday += yd;
        available += free;
    }
    if volume > available {
        return Err(PyValueError::new_err(format!(
            "{symbol}: 平仓量超过可用持仓"
        )));
    }
    Ok((yesterday, available - yesterday))
}

#[pyfunction]
fn split_close(
    volume: f64,
    priority: &str,
    inventory: Option<Inventory>,
) -> PyResult<Vec<(f64, &'static str)>> {
    if !matches!(priority, YESTERDAY | TODAY) {
        return Err(PyValueError::new_err("无效的平仓顺序"));
    }
    let Some((yd, td)) = inventory else {
        return Ok(vec![(volume, "close")]);
    };
    let mut candidates = [(yd, "close_yesterday"), (td, "close_today")];
    if priority == TODAY {
        candidates.reverse();
    }
    let mut remaining = volume;
    let mut plan = Vec::with_capacity(2);
    for (available, offset) in candidates {
        let quantity = remaining.min(available);
        if quantity > 0. {
            plan.push((quantity, offset));
            remaining -= quantity;
        }
    }
    Ok(plan)
}

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(futures_close_presets, m)?)?;
    m.add_function(wrap_pyfunction!(futures_product, m)?)?;
    m.add_function(wrap_pyfunction!(prepare_close, m)?)?;
    m.add_function(wrap_pyfunction!(compare_commission, m)?)?;
    m.add_function(wrap_pyfunction!(split_close, m)?)?;
    m.add(
        "PRESET_VERSION",
        include_str!(concat!(env!("OUT_DIR"), "/version.txt")),
    )?;
    m.add(
        "PRESET_NOTICE",
        include_str!(concat!(env!("OUT_DIR"), "/notice.txt")),
    )?;
    m.add(
        "CLOSE_EXCHANGES",
        include_str!(concat!(env!("OUT_DIR"), "/exchanges.txt"))
            .split(',')
            .collect::<Vec<_>>(),
    )?;
    Ok(())
}

//! 管理端按需读 SQLite，下载交给指定账户。
use super::{
    proto::{Instruments, InstrumentsRequest},
    rpc, Process,
};
use crate::{instrument, runtime::price::PyPrice};
use pyo3::prelude::*;
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc, time::Duration};

pyo3::create_exception!(_core, CatalogError, pyo3::exceptions::PyException);

pub(super) fn source_timeout() -> PyResult<Duration> {
    Ok(match std::env::var("AXILE_CATALOG_SOURCE_TIMEOUT") {
        Ok(v) => v
            .parse()
            .ok()
            .and_then(|s| Duration::try_from_secs_f64(s).ok())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| {
                pyo3::exceptions::PyValueError::new_err("无效 AXILE_CATALOG_SOURCE_TIMEOUT")
            })?,
        Err(_) => Duration::from_secs(60),
    })
}

pub(super) async fn products(
    process: &Process,
    products: Vec<String>,
    save_products: bool,
    timeout: Duration,
) -> PyResult<Instruments> {
    let request = InstrumentsRequest {
        products,
        save_products,
        ..Default::default()
    };
    process
        .call("GetInstruments", request, Some(timeout))
        .await
        .map_err(rpc::error)
}

pub(super) async fn download_products(
    process: &Process,
    products: Vec<String>,
    timeout: Duration,
) -> PyResult<Value> {
    let Instruments { rows, kept } =
        self::products(process, products.clone(), true, timeout).await?;
    if rows.is_empty() {
        return Err(CatalogError::new_err((
            "所选品种没有返回有效的在市期货规格",
            "CATALOG.NOT_FOUND",
        )));
    }
    let missing: Vec<_> = products
        .iter()
        .filter(|p| {
            !rows
                .iter()
                .any(|r| p.eq_ignore_ascii_case(&format!("{}.{}", r.exchange, r.product)))
        })
        .map(|p| p.split('.').next_back().unwrap().to_ascii_lowercase())
        .collect();
    Ok(json!({"saved": rows.len() - kept as usize, "kept": kept, "missing": missing}))
}

pub(super) async fn enrich(
    path: String,
    process: Option<Arc<Process>>,
    mut quotes: HashMap<String, PyPrice>,
    deadline: tokio::time::Instant,
) -> PyResult<HashMap<String, PyPrice>> {
    let date = instrument::catalog_date();
    let year = date[..4].parse().unwrap();
    let keys: HashMap<_, _> = quotes
        .iter()
        .filter_map(|(k, q)| q.instrument_key(year).map(|s| (k.clone(), s)))
        .collect();
    let requested: Vec<_> = keys.values().cloned().collect();
    let mut rows = tokio::task::spawn_blocking(move || instrument::load(&path, &date, &requested))
        .await
        .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?
        .map_err(axile_storage::python::raise)?;
    if let Some(process) = process {
        let symbols: Vec<_> = keys
            .values()
            .filter(|s| !rows.contains_key(*s))
            .cloned()
            .collect();
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if !symbols.is_empty() && !left.is_zero() {
            let request = InstrumentsRequest {
                symbols,
                ..Default::default()
            };
            // 补查失败仍返回已有行情，缺少的规格由试跑界面提示。
            if let Ok(reply) = process
                .call::<Instruments>("GetInstruments", request, Some(left))
                .await
            {
                rows.extend(reply.rows.into_iter().map(|r| (r.key(), r)));
            }
        }
    }
    for (key, symbol) in keys {
        if let Some(row) = rows.get(&symbol) {
            quotes.get_mut(&key).unwrap().use_specs(row);
        }
    }
    Ok(quotes)
}

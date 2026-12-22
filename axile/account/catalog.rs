//! 按批读取 SQLite，缺失时只向当前会话查询。结果归调用方所有。
use super::{
    pb::{self, Instrument},
    Account, Error, Result,
};
use crate::instrument::{self, Rows};
use axile_accounting::market::MarketSchedule;
#[cfg(feature = "python")]
use pyo3::prelude::*;
use std::{collections::HashSet, sync::Arc, time::Duration};

fn failure(code: &str, message: impl Into<String>) -> Error {
    let mut e = Error::unavailable(message);
    e.details["code"] = code.into();
    e
}

fn lookup<'a>(rows: &'a Rows, key: &str) -> Result<Option<&'a Instrument>> {
    Instrument::lookup(rows, key).map_err(|e| failure("CATALOG.AMBIGUOUS", e))
}

impl Account {
    pub(super) fn instrument_kind(&self) -> &str {
        if self.plugin.manifest["signal"] != true {
            return self.plugin.manifest["instrument_kind"].as_str().unwrap();
        }
        match self.market_schedule {
            MarketSchedule::CnStock => "stock",
            MarketSchedule::CnFutures => "futures",
            MarketSchedule::Unrestricted => "spot",
        }
    }

    pub(super) fn uses_catalog(&self) -> bool {
        self.plugin.manifest["signal"] != true
            && instrument::is_domestic_future(self.instrument_kind())
    }

    fn download(&self, keys: Vec<String>, products: bool) -> Result<Vec<Instrument>> {
        let epoch = self.instrument_epoch.lock().unwrap().clone();
        if epoch.is_empty() {
            return Err(Error::unavailable("合约查询会话不可用"));
        }
        let rows = self.broker()?.instruments(keys, products)?;
        if *self.instrument_epoch.lock().unwrap() != epoch {
            return Err(Error::unavailable("合约查询会话已失效"));
        }
        Ok(rows)
    }

    // 手动下载和品种费率取样共用柜台查询，取样不改库。
    pub(super) fn instruments(
        self: &Arc<Self>,
        request: pb::InstrumentsRequest,
    ) -> Result<pb::Instruments> {
        if request.products.is_empty() {
            let rows = self
                .resolve(&request.symbols, "", false)?
                .into_values()
                .collect();
            return Ok(pb::Instruments { rows, kept: 0 });
        }
        let mut rows = self.download(request.products.clone(), true)?;
        let date = self.clock.shanghai().format("%Y%m%d").to_string();
        let mut seen = HashSet::new();
        rows.retain(|r| {
            r.kind == "FUTURE"
                && r.validate_at(&date).is_ok()
                && request
                    .products
                    .iter()
                    .any(|p| p.eq_ignore_ascii_case(&format!("{}.{}", r.exchange, r.product)))
                && seen.insert(r.key())
        });
        let kept = if request.save_products && !rows.is_empty() {
            instrument::save(&self.path, &rows, self.plugin.id(), self.clock.time_us())?.len()
                as u32
        } else {
            0
        };
        Ok(pb::Instruments { rows, kept })
    }

    pub(super) fn resolve(
        self: &Arc<Self>,
        keys: &[String],
        day: &str,
        local_only: bool,
    ) -> Result<Rows> {
        self.require_active()?;
        let date = self.clock.shanghai().format("%Y%m%d").to_string();
        let valid = |row: &Instrument| day.is_empty() || row.limits_day == day;
        let mut rows = instrument::load(&self.path, &date, keys)?;
        rows.retain(|_, r| valid(r));
        if local_only {
            return Ok(rows);
        }
        let mut needed = Vec::new();
        for key in keys {
            if lookup(&rows, key)?.is_none() && !needed.contains(key) {
                needed.push(key.clone());
            }
        }
        if needed.is_empty() {
            return Ok(rows);
        }
        let mut fresh = self.fetch(needed.clone())?;
        fresh.retain(|row| row.current(&date));
        for row in &fresh {
            row.validate_at(&date)
                .map_err(|e| failure("CATALOG.UNAVAILABLE", e))?;
            if !valid(row) {
                return Err(failure(
                    "CATALOG.UNAVAILABLE",
                    "合约来源与请求账户交易日不一致",
                ));
            }
        }
        for key in &needed {
            let mut matches = fresh.iter().filter(|r| r.symbol == *key || r.key() == *key);
            let first = matches
                .next()
                .ok_or_else(|| failure("CATALOG.NOT_FOUND", format!("合约资料不存在: {key}")))?;
            if matches.any(|r| r != first) {
                return Err(failure(
                    "CATALOG.AMBIGUOUS",
                    format!("合约代码存在交易所歧义: {key}"),
                ));
            }
        }
        let kept = instrument::save(&self.path, &fresh, self.plugin.id(), self.clock.time_us())
            .unwrap_or_else(|e| {
                axile_storage::logging::native_event(
                    "instrument_catalog_save",
                    Default::default(),
                    "ERROR",
                    Some("failed"),
                    &[],
                    Some(e.to_string()),
                );
                HashSet::new()
            });
        rows.extend(fresh.into_iter().map(|r| (r.key(), r)));
        // 并发下载时，使用数据库实际保留的 CTP 规格。
        if !kept.is_empty() {
            rows.extend(instrument::load(
                &self.path,
                &date,
                &kept.into_iter().collect::<Vec<_>>(),
            )?);
        }
        Ok(rows)
    }

    fn fetch(self: &Arc<Self>, keys: Vec<String>) -> Result<Vec<Instrument>> {
        let session = self.risk.primary();
        let result = self.runtime.block_on(async {
            let task = self.blocking(move |a| a.download(keys, false));
            tokio::pin!(task);
            loop {
                self.require_active()?;
                if let Some(guard) = &session {
                    guard.checkpoint()?;
                }
                tokio::select! {
                    result = &mut task => return Ok::<_, Error>(result),
                    _ = tokio::time::sleep(Duration::from_millis(100)) => ()
                }
            }
        })?;
        result.map_err(|e| {
            if e.code == tonic::Code::DeadlineExceeded {
                failure("CATALOG.TIMEOUT", "合约资料查询超时")
            } else {
                failure("CATALOG.UNAVAILABLE", "柜台合约查询未完成")
            }
        })
    }
}

/// 仅在本轮使用的交易所规格。价格和名义金额保留合约计价币。
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[cfg_attr(
    feature = "python",
    pyclass(
        frozen,
        from_py_object,
        get_all,
        module = "axile.shared._native._trading"
    )
)]
pub(crate) struct InstrumentRules {
    pub tick: Option<f64>,
    pub multiplier: f64,
    pub quantity_step: Option<f64>,
    pub min_quantity: Option<f64>,
    pub min_notional: Option<f64>,
    pub quote_asset: Option<String>,
}

#[cfg(feature = "python")]
#[pymethods]
impl InstrumentRules {
    fn _snapshot_json(&self) -> PyResult<String> {
        serde_json::to_string(self)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))
    }

    #[new]
    #[pyo3(signature=(*, tick, multiplier=1., quantity_step=None, min_quantity=None, min_notional=None, quote_asset=None))]
    fn new(
        tick: Option<f64>,
        multiplier: f64,
        quantity_step: Option<f64>,
        min_quantity: Option<f64>,
        min_notional: Option<f64>,
        quote_asset: Option<String>,
    ) -> Self {
        Self {
            tick,
            multiplier,
            quantity_step,
            min_quantity,
            min_notional,
            quote_asset,
        }
    }
}

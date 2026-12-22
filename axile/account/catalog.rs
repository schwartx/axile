//! 按批读取 SQLite，缺失时只向当前会话查询。结果归调用方所有。
use super::{
    id,
    pb::{self, Instrument},
    Account, Error, Result,
};
use crate::instrument::{self, Rows};
use pyo3::{
    exceptions::{PyConnectionError, PyValueError},
    prelude::*,
};
use std::{
    collections::HashSet,
    sync::{Arc, Weak},
    time::Duration,
};

fn failure(code: &str, message: impl Into<String>) -> Error {
    let mut e = Error::unavailable(message);
    e.details["code"] = code.into();
    e
}

fn lookup<'a>(rows: &'a Rows, key: &str) -> Result<Option<&'a Instrument>> {
    Instrument::lookup(rows, key).map_err(|e| failure("CATALOG.AMBIGUOUS", e))
}

impl Account {
    fn download(&self, keys: Vec<String>, products: bool) -> Result<Vec<Instrument>> {
        let epoch = self.instrument_epoch.lock().unwrap().clone();
        if epoch.is_empty() {
            return Err(Error::unavailable("合约查询会话不可用"));
        }
        let mut rows = self.broker.download_instruments(keys, products)?;
        if self.broker_type == "ctp" {
            let day = crate::runtime::schedule::trading_day(self.clock.shanghai())?;
            for row in &mut rows {
                row.limits_day.clone_from(&day);
            }
        }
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
            instrument::save(&self.path, &rows, &self.broker_type, self.clock.time_us())?.len()
                as u32
        } else {
            0
        };
        Ok(pb::Instruments { rows, kept })
    }

    fn resolve(self: &Arc<Self>, keys: &[String], day: &str, local_only: bool) -> Result<Rows> {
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
        let kept = instrument::save(&self.path, &fresh, &self.broker_type, self.clock.time_us())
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
        let guard = session.as_ref().and_then(|s| s.account.as_ref());
        let deadline = (self.broker_type == "tq").then(|| self.clock.monotonic() + 15.);
        let result = pyo3_async_runtimes::tokio::get_runtime().block_on(async {
            let task = self.blocking(move |a| a.download(keys, false));
            tokio::pin!(task);
            loop {
                self.require_active()?;
                if let Some(guard) = guard {
                    if let Some(control) = &guard.control {
                        guard.book.read(|b| control.checkpoint(b.interruption()))?;
                    }
                }
                tokio::select! {
                    result = &mut task => return Ok(result),
                    _ = self.clock.wait_deadline(deadline.unwrap_or_default()), if deadline.is_some() =>
                        return Err(failure("CATALOG.TIMEOUT", "合约资料查询超时")),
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
#[derive(Clone)]
#[pyclass(frozen, from_py_object, get_all, module = "axile.shared._native._trading")]
pub(super) struct InstrumentRules {
    pub tick: Option<f64>,
    pub multiplier: f64,
    pub quantity_step: Option<f64>,
    pub min_quantity: Option<f64>,
    pub min_notional: Option<f64>,
    pub quote_asset: Option<String>,
}

#[pymethods]
impl InstrumentRules {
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
        Self { tick, multiplier, quantity_step, min_quantity, min_notional, quote_asset }
    }
}

#[derive(Clone)]
#[pyclass(frozen, skip_from_py_object)]
pub(super) struct Instruments {
    pub owner: Weak<Account>,
}

impl Instruments {
    fn account(&self) -> PyResult<Arc<Account>> {
        self.owner
            .upgrade()
            .ok_or_else(|| PyConnectionError::new_err("账户已关闭"))
    }
    fn issue(&self, py: Python<'_>, message: &str, code: &str) -> PyResult<PyErr> {
        let err = crate::supervisor::catalog::CatalogError::new_err(message.to_owned());
        err.value(py).setattr("reason_code", code)?;
        err.value(py).setattr("execution_error", message)?;
        Ok(err)
    }

    fn read(&self, py: Python<'_>, keys: &[String], day: &str, local_only: bool) -> PyResult<Rows> {
        let account = self.account()?;
        match py.detach(|| account.resolve(keys, day, local_only)) {
            Ok(rows) => Ok(rows),
            Err(e) => match e.reason() {
                Some(code) if code.starts_with("CATALOG.") => {
                    Err(self.issue(py, &e.message, code)?)
                }
                _ => Err(e.into()),
            },
        }
    }

    fn select(
        &self,
        py: Python<'_>,
        symbols: Vec<String>,
        day: &str,
        local_only: bool,
    ) -> PyResult<Rows> {
        let rows = self.read(py, &symbols, day, local_only)?;
        let mut selected = Rows::new();
        for key in symbols {
            match Instrument::lookup(&rows, &key) {
                Ok(Some(row)) => {
                    selected.insert(key, row.clone());
                }
                Ok(None) if local_only => (),
                Ok(None) => {
                    return Err(self.issue(
                        py,
                        &format!("缺少合约资料: {key}"),
                        "CATALOG.NOT_FOUND",
                    )?)
                }
                Err(e) => return Err(self.issue(py, &e, "CATALOG.AMBIGUOUS")?),
            }
        }
        Ok(selected)
    }

    pub(super) fn prepare<'a>(
        &self,
        py: Python<'_>,
        symbols: impl ExactSizeIterator<Item = &'a str>,
    ) -> PyResult<Rows> {
        let account = self.account()?;
        if !instrument::domestic(&account.broker_type) || symbols.len() == 0 {
            return Ok(Rows::new());
        }
        let day = if account.broker_type == "ctp" {
            crate::runtime::schedule::trading_day(account.clock.shanghai())?
        } else {
            String::new()
        };
        self.select(py, symbols.map(str::to_owned).collect(), &day, false)
    }

    pub(super) fn check_current(&self, py: Python<'_>, row: &Instrument) -> PyResult<()> {
        let account = self.account()?;
        let now = account.clock.shanghai();
        if !row.current(&now.format("%Y%m%d").to_string())
            || (account.broker_type == "ctp"
                && row.limits_day != crate::runtime::schedule::trading_day(now)?)
        {
            return Err(self.issue(
                py,
                &format!("合约资料已过期，需重新生成计划: {}", row.key()),
                "CATALOG.EXPIRED",
            )?);
        }
        Ok(())
    }
}

#[pymethods]
impl Instruments {
    fn bind(&self) -> PyResult<()> {
        *self.account()?.instrument_epoch.lock().unwrap() = id();
        Ok(())
    }
    fn close(&self) -> PyResult<()> {
        self.account()?.instrument_epoch.lock().unwrap().clear();
        Ok(())
    }
    #[pyo3(signature=(symbols, *, local_only=false))]
    fn load(&self, py: Python<'_>, symbols: Vec<String>, local_only: bool) -> PyResult<Rows> {
        self.select(py, symbols, "", local_only)
    }

    fn option(&self, py: Python<'_>, symbol: &str) -> PyResult<Instrument> {
        let row = self
            .select(py, vec![symbol.to_owned()], "", false)?
            .remove(symbol)
            .unwrap();
        let underlying = row
            .dependency()
            .ok_or_else(|| PyValueError::new_err(format!("缺少期权标的: {symbol}")))?;
        self.read(py, &[underlying], "", false)?;
        Ok(row)
    }
}

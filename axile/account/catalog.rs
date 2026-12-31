//! 按批读取 SQLite，缺失时只向当前会话查询。结果归调用方所有。
use super::{
    pb::{self, Instrument},
    Account, Error, Result,
};
use crate::instrument::{self, Rows};
use axile_accounting::market::MarketSchedule;
use std::{collections::HashSet, sync::Arc, time::Duration};
use tonic::Code;

fn failure(code: &str, message: impl Into<String>) -> Error {
    let mut e = match code {
        "CATALOG.NOT_FOUND" => Error::missing(message),
        "CATALOG.AMBIGUOUS" => Error::invalid(message),
        "CATALOG.TIMEOUT" => Error::new(Code::DeadlineExceeded, message),
        _ => Error::new(Code::Unavailable, message),
    };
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
        let broker = self.broker()?;
        let rows = broker
            .query_json(
                "instruments",
                serde_json::json!({"keys":keys, "by_product":products}),
            )
            .map_err(|e| {
                // 按品种下载沿用原错误，按合约补查也不能覆盖明确的断线或执行终止。
                if products
                    || e.interrupts_execution()
                    || e.details["error_scope"] == "account_connection"
                    || e.details["trader_disconnected"] == true
                    || e.details["not_initialized"] == true
                {
                    e
                } else if e.code == Code::DeadlineExceeded {
                    failure("CATALOG.TIMEOUT", "合约资料查询超时")
                } else {
                    failure("CATALOG.UNAVAILABLE", "柜台合约查询未完成")
                }
            })?;
        if !Arc::ptr_eq(&broker, &self.broker()?) {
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
        // 旧缓存和其他接口的规格不含天勤开仓限制。天勤即使没有专用下限也会返回一手。
        let opening_limits = self.plugin.id() == "tq" && !local_only;
        let valid = |row: &Instrument| {
            (day.is_empty() || row.limits_day == day)
                && (!opening_limits || row.open_min_limit.is_some())
        };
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
            .unwrap_or_else(|_| {
                // @trace 保存合约目录失败
                trace!();
                HashSet::new()
            });
        rows.extend(fresh.into_iter().map(|r| (r.key(), r)));
        // 并发下载时，使用数据库实际保留的 CTP 规格。
        if !kept.is_empty() && !opening_limits {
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
        // 保护任务已在后台线程，沿用其非阻塞流控。另开会话可能排在本组的平仓请求后面。
        if session
            .as_ref()
            .is_some_and(|s| s.operation_source() == "conditional")
        {
            return self.download(keys, false);
        }
        self.runtime.block_on(async {
            let task = self.blocking(move |a| a.download(keys, false));
            tokio::pin!(task);
            loop {
                self.require_active()?;
                if let Some(guard) = &session {
                    guard.checkpoint()?;
                }
                tokio::select! {
                    result = &mut task => return result,
                    _ = tokio::time::sleep(Duration::from_millis(100)) => ()
                }
            }
        })
    }
}

/// 仅在本轮使用的交易所规格。价格和名义金额保留合约计价币。
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct InstrumentRules {
    pub tick: Option<f64>,
    pub multiplier: f64,
    pub quantity_step: Option<f64>,
    pub min_quantity: Option<f64>,
    pub min_notional: Option<f64>,
    pub quote_asset: Option<String>,
}

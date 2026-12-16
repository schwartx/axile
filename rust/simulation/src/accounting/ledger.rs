//! 账户级 PyO3 边界。每个调用方持有独立实例，不保留 Python 对象。
mod session;
use crate::futures_close::{plan_close, CloseDecision};
use axile_accounting::futures::{Quantities as FuturesQuantities, TargetPlan};
use axile_accounting::{
    Account, AccountLedger, ConfirmedFill, Holding, Leg, Mark, Market, Offset, Snapshot, Status,
    WalletKey, WalletRow,
};
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
    types::{PyDict, PyList},
};
use session::{Fields, Fill, FillKey, Row, Session};

#[pyclass(name = "AccountLedger", module = "axile.server._native._simulation")]
pub(super) struct PyLedger {
    account: Account,
    session: Session,
}

type Key = (String, String);

type SnapshotRow = (
    String,
    bool,
    f64,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    f64,
    bool,
);
type PositionRow<'a> = (&'a str, bool, f64, Option<f64>, Option<f64>, f64);
type QuoteRow = (Option<f64>, Option<f64>, bool, bool);

// 位置和金额分别打包，Python 只需将这两组数据映射到页面字段。
type Quantities = (f64, Option<f64>, Option<f64>, f64, f64);
type Amounts = (
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
);
type Marked<'a> = (&'a str, bool, Quantities, Amounts, bool, bool);
type Updates<'a> = (Option<f64>, Vec<(usize, Marked<'a>)>, bool, bool);

fn sign(long: bool) -> i8 {
    if long {
        1
    } else {
        -1
    }
}

fn snapshot(balance: f64, rows: &Bound<'_, PyList>) -> PyResult<AccountLedger> {
    let mut book = AccountLedger::new(balance, Vec::with_capacity(rows.len()));
    for row in rows.iter() {
        let (
            symbol,
            long,
            qty,
            today,
            cost,
            previous_settlement,
            price,
            profit,
            unit,
            frozen,
            expired,
        ): SnapshotRow = row.extract()?;
        if !(qty > 0. && qty.is_finite() && today.is_none_or(|n| n >= 0. && n <= qty)) {
            return Err(PyValueError::new_err("合约持仓数量或今仓无效"));
        }
        book.restore(
            symbol,
            sign(long),
            Snapshot {
                qty,
                today: today.unwrap_or_default(),
                cost,
                previous_settlement,
                price,
                profit,
            },
            unit,
            frozen,
            expired,
        );
        if today.is_none() {
            book.legs.last_mut().unwrap().position.today = None;
        }
    }
    Ok(book)
}

fn marked(leg: &Leg<Holding>, mark: Mark) -> Marked<'_> {
    let p = &leg.position;
    let frozen = leg.data.frozen_volume().max(0.);
    (
        leg.symbol.as_str(),
        leg.sign > 0,
        (
            p.qty,
            p.today,
            p.today.map(|n| p.qty - n),
            frozen,
            (p.qty - frozen).max(0.),
        ),
        (
            mark.value,
            p.cost(mark.unit),
            p.average(mark.unit),
            mark.daily,
            mark.change,
        ),
        mark.closed,
        mark.valid,
    )
}

#[pymethods]
impl PyLedger {
    #[new]
    fn new() -> Self {
        Self {
            account: Account::default(),
            session: Session::new(0, Some("账户委托尚未同步".into())),
        }
    }

    fn plan_close(
        &self,
        symbol: &str,
        sell: bool,
        volume: f64,
        exchange: &str,
        overrides: &Bound<'_, PyDict>,
        fallback: String,
    ) -> PyResult<CloseDecision> {
        plan_close(
            &self.account,
            symbol,
            sell,
            volume,
            exchange,
            overrides,
            fallback,
        )
    }

    fn plan_target(&self, symbol: &str, target: f64, clear: bool) -> PyResult<TargetPlan> {
        self.account
            .futures(symbol, None)
            .and_then(|p| p.plan(target, clear))
            .map_err(|error| PyValueError::new_err(format!("{symbol}: {error}")))
    }

    fn futures_position(&self, symbol: &str) -> PyResult<FuturesQuantities> {
        self.account
            .futures(symbol, None)
            .and_then(|p| p.quantities(false))
            .map_err(|error| PyValueError::new_err(format!("{symbol}: {error}")))
    }

    fn validate_futures_order(
        &self,
        symbol: &str,
        sell: bool,
        volume: f64,
        close: bool,
        protect_today: bool,
    ) -> PyResult<()> {
        self.account
            .futures(symbol, None)
            .and_then(|p| p.validate_order(sell, volume, close, protect_today))
            .map_err(|error| PyValueError::new_err(format!("{symbol}: {error}")))
    }

    /// 整份 REST 快照带资金；用户流只替换变化行，不给可用资金补猜测值。
    /// 版本检查和写入在一次借用内完成，返回安装版本供后续缓存柜台明细时核对。
    #[pyo3(signature = (balance, rows, cash, *, timestamp=None, times=None, expected_revision=None))]
    fn sync_wallet(
        &mut self,
        balance: f64,
        rows: Vec<WalletRow>,
        cash: Option<(f64, f64)>,
        timestamp: Option<i64>,
        times: Option<std::collections::HashMap<WalletKey, i64>>,
        expected_revision: Option<u64>,
    ) -> PyResult<Option<u64>> {
        if expected_revision.is_some_and(|revision| revision != self.account.revision) {
            return Ok(None);
        }
        if !balance.is_finite()
            || cash.is_some_and(|(total, available)| !total.is_finite() || !available.is_finite())
            || rows.iter().any(|(_, side, amount, price, rate)| {
                !amount.is_finite()
                    || (*amount != 0. && side.is_some_and(|long| long != (*amount > 0.)))
                    || !rate.is_finite()
                    || *rate < 0.
                    || (*amount != 0. && price.is_some_and(|v| !v.is_finite() || v <= 0.))
            })
        {
            return Err(PyValueError::new_err("钱包观测无效"));
        }
        if let Some(cash) = cash {
            if !self
                .account
                .sync_wallet(cash, &rows, times.unwrap_or_default())
            {
                return Err(PyValueError::new_err("钱包快照早于已确认的成交"));
            }
        } else if !self.valid() {
            return Err(PyValueError::new_err("钱包尚未同步"));
        }
        let live = self.account.live.as_mut().unwrap();
        if !live.update_wallet(balance, rows, timestamp) {
            self.account.invalidate();
            return Err(PyValueError::new_err("钱包持仓推送早于已确认的持仓"));
        }
        self.account.revision += 1;
        Ok(Some(self.account.revision))
    }

    fn wallet_trade(
        &mut self,
        key: Key,
        id: String,
        fill: (f64, f64),
        side: Option<bool>,
        time: i64,
        rate: f64,
    ) -> bool {
        self.account.wallet_trade(key, id, fill, side, time, rate)
    }

    fn defer(&mut self, total: f64) {
        self.account.defer(total);
    }

    fn missing_orders(&self) -> Vec<(&str, &str)> {
        self.account
            .missing_orders()
            .into_iter()
            .map(|(s, id)| (s.as_str(), id.as_str()))
            .collect()
    }

    fn needs_fills(&self, traded: f64) -> bool {
        self.account.needs_fills(traded)
    }

    #[pyo3(signature = (cash, rows, *, traded=None, confirmed=None))]
    fn sync(
        &mut self,
        cash: (f64, f64),
        rows: &Bound<'_, PyList>,
        traded: Option<f64>,
        confirmed: Option<Vec<ConfirmedFill>>,
    ) -> PyResult<bool> {
        let book = snapshot(cash.0, rows)?;
        Ok(self.account.sync(book, cash.1, traded, confirmed))
    }

    #[pyo3(signature = (message=None))]
    fn disconnect(&mut self, message: Option<String>) {
        self.account.disconnect();
        let version = self.session.version + 1;
        self.session = Session::new(version, message);
    }

    #[getter]
    fn execution(&self) -> Option<&str> {
        self.session.execution.id.as_deref()
    }

    #[setter]
    fn set_execution(&mut self, id: Option<String>) {
        self.session.execution = session::Execution {
            id,
            ..Default::default()
        };
        self.session.fresh_at = None;
    }

    #[getter]
    fn interruption(&self) -> Option<&str> {
        self.session.execution.interruption.as_deref()
    }

    fn register_submission(&mut self, key: Key) {
        let run = &mut self.session.execution;
        if run.id.is_some() {
            run.unclaimed.remove(&key);
            run.owned.insert(key);
        }
    }

    fn owns_order(&self, key: Key) -> bool {
        self.session.execution.owned.contains(&key)
    }

    fn begin_send(&mut self, symbol: String) {
        *self.session.execution.sending.entry(symbol).or_default() += 1;
    }

    fn end_send(&mut self, symbol: &str) -> bool {
        let run = &mut self.session.execution;
        let Some(count) = run.sending.get_mut(symbol) else {
            return false;
        };
        *count -= 1;
        if *count != 0 {
            return false;
        }
        run.sending.remove(symbol);
        let key = run.unclaimed.iter().find(|k| k.0 == symbol).cloned();
        key.is_some_and(|k| run.external(k))
    }

    fn external(&mut self, key: Key) -> bool {
        self.session.execution.external(key)
    }

    #[getter]
    fn order_version(&self) -> u64 {
        self.session.version
    }

    fn touch_orders(&mut self) {
        self.session.version += 1;
    }

    #[getter]
    fn complete(&self) -> bool {
        self.session.complete
    }

    #[getter]
    fn error(&self) -> Option<&str> {
        self.session.error.as_deref()
    }

    #[setter]
    fn set_error(&mut self, message: Option<String>) {
        self.session.error = message;
    }

    fn invalidate_orders(&mut self, message: String) {
        self.account.invalidate();
        self.session.invalidate(message);
    }

    fn idle_version(&self) -> Option<u64> {
        self.session.idle().then_some(self.session.version)
    }

    fn order_fields(&self, key: Key) -> Option<Fields> {
        self.session.get(&key).cloned()
    }

    fn active_orders(&self, symbol: Option<&str>, include_missing: bool) -> Vec<Row> {
        self.session.active(symbol, include_missing)
    }

    fn resolved_orders(&self) -> Vec<Row> {
        self.session.resolved()
    }

    fn orders_fresh(&self, now: f64) -> bool {
        self.session
            .fresh_at
            .is_some_and(|t| (0.0..1.0).contains(&(now - t)))
    }

    fn expire_orders(&mut self) {
        self.session.fresh_at = None;
        self.session.version += 1;
        self.session.invalidated = self.session.version;
    }

    fn accepts_sync(&self, watermark: u64) -> bool {
        watermark >= self.session.baseline
    }

    fn reconcile_orders(
        &mut self,
        keys: Vec<Key>,
        watermark: u64,
        drop_missing: bool,
        symbol: Option<&str>,
        started: Option<f64>,
    ) -> Vec<Key> {
        self.finish_sync(
            keys.into_iter().collect(),
            watermark,
            drop_missing,
            symbol,
            started,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn report(
        &mut self,
        row: Row,
        terminal: bool,
        canceled: bool,
        closing: Option<bool>,
        queried: bool,
        submitted: bool,
        watermark: Option<u64>,
        changed: bool,
    ) -> (bool, bool, Option<Key>) {
        let (key, fields) = &row;
        if submitted {
            self.register_submission(key.clone());
        }
        let reject = (false, false, None);
        if !self.accepts(key, fields.5, watermark) {
            return reject;
        }
        let previous = self.session.get(key);
        let increased = fields.5 > previous.map_or(0., |r| r.5);
        let revision = self.account.revision;
        if submitted && fields.4 == "已报" {
            if previous.is_some() {
                return reject;
            }
        } else if fields.4 == "状态未知" {
            if self.session.is_terminal(key) {
                return reject;
            }
        } else if !self.order(
            key.clone(),
            fields.2,
            fields.5,
            terminal,
            canceled,
            closing,
            queried,
        ) {
            return reject;
        }
        let interrupt = !submitted
            && revision != self.account.revision
            && (!terminal || (increased && !(queried && self.account.order_ready(key))))
            && self.session.execution.external(key.clone());
        let removed = if changed || self.session.missing(key) {
            self.publish(row, terminal)
        } else {
            None
        };
        (true, interrupt, removed)
    }

    fn fill_fields(&self, key: FillKey) -> Option<Fill> {
        self.session.fills.get(&key).cloned()
    }

    fn store_fill(&mut self, key: FillKey, fields: Fill) {
        self.session.fills.insert(key, fields);
    }

    fn forget_fill(&mut self, key: FillKey) {
        self.session.fills.remove(&key);
    }

    #[setter]
    fn set_cash(&mut self, cash: (f64, f64)) -> PyResult<()> {
        if !cash.0.is_finite() || !cash.1.is_finite() {
            return Err(PyValueError::new_err("账户资金无效"));
        }
        let live = self
            .account
            .live
            .as_mut()
            .ok_or_else(|| PyValueError::new_err("账户持仓尚未初始化"))?;
        live.cash = cash;
        self.account.revision += 1;
        Ok(())
    }

    #[getter]
    fn cash(&self) -> Option<(f64, f64)> {
        self.account.live.as_ref().map(|live| live.cash)
    }

    #[getter]
    fn revision(&self) -> u64 {
        self.account.revision
    }

    fn invalidate(&mut self) {
        self.account.invalidate();
    }

    #[getter]
    fn valid(&self) -> bool {
        self.account.valid()
    }

    #[getter]
    fn settled(&self) -> bool {
        self.account.settled(None)
    }

    #[getter]
    fn reconciling(&self) -> bool {
        self.account.reconciling()
    }

    fn order_ready(&self, key: Key) -> bool {
        self.account.order_ready(&key)
    }

    fn replacement(&self, key: Key) -> Option<(f64, f64)> {
        self.account.replacement(&key)
    }

    fn submit(&mut self, key: Key, volume: f64, parent: Option<(String, f64)>) -> bool {
        if !self.account.submit(key.clone(), volume, parent) {
            return false;
        }
        self.register_submission(key);
        true
    }

    fn not_sent(&mut self, key: Key, parent: Option<String>) {
        self.session.execution.owned.remove(&key);
        self.account.not_sent(key, parent);
    }

    #[pyo3(signature = (key, volume, filled, terminal, canceled, closing, *, queried=false))]
    #[allow(clippy::too_many_arguments)]
    fn order(
        &mut self,
        key: Key,
        volume: f64,
        filled: f64,
        terminal: bool,
        canceled: bool,
        closing: Option<bool>,
        queried: bool,
    ) -> bool {
        let status = if canceled {
            Status::Canceled
        } else if terminal {
            Status::Closed
        } else {
            Status::Active
        };
        self.account
            .order(key, volume, filled, status, closing.map(sign), queried)
    }

    #[pyo3(signature = (key, identity, fill, side, unit, *, freeze_open=false, require_close_split=true))]
    #[allow(clippy::too_many_arguments)]
    fn trade(
        &mut self,
        key: Key,
        identity: (String, String),
        fill: (f64, f64),
        side: Option<(bool, bool, Option<f64>)>,
        unit: Option<f64>,
        freeze_open: bool,
        require_close_split: bool,
    ) -> bool {
        let side = side.map(|(long, opening, today)| {
            let offset = if opening {
                Offset::Open { today: true }
            } else if let Some(today) = today {
                Offset::Close { today }
            } else {
                Offset::AutoClose {
                    strict: require_close_split,
                }
            };
            (sign(long), offset)
        });
        self.account
            .trade(key, identity, fill, side, unit, freeze_open)
    }

    #[getter]
    fn symbols(&self) -> Vec<&str> {
        self.account
            .live
            .iter()
            .flat_map(|live| live.book().legs.iter().map(|leg| leg.symbol.as_str()))
            .collect()
    }

    #[pyo3(signature = (symbol=None))]
    fn readable(&self, symbol: Option<&str>) -> bool {
        self.account.readable(symbol)
    }

    /// 同一次借用读取净仓、多空与可平量，不要求股票或钱包提供今昨仓。
    fn position_quantities(&self, symbol: &str) -> PyResult<(f64, f64, f64, f64, f64)> {
        let legs = self
            .account
            .readable_legs(Some(symbol))
            .ok_or_else(|| PyRuntimeError::new_err(format!("{symbol}: 账户持仓与成交尚未核清")))?;
        let (mut long, mut short, mut free_long, mut free_short) = (0., 0., 0., 0.);
        for leg in legs {
            if leg.position.qty == 0. {
                continue;
            }
            let qty = leg.position.qty;
            let available = (qty - leg.data.frozen_volume()).max(0.);
            if leg.sign > 0 {
                long += qty;
                free_long += available;
            } else {
                short += qty;
                free_short += available;
            }
        }
        Ok((long - short, long, short, free_long, free_short))
    }

    /// 品种线程只核对并返回本品种，阶段收尾读取整个账户。
    #[pyo3(signature = (symbol=None))]
    fn positions(&self, symbol: Option<&str>) -> Option<Vec<PositionRow<'_>>> {
        Some(
            self.account
                .readable_legs(symbol)?
                .filter(|leg| leg.position.qty > 0.)
                .map(|leg| {
                    let p = &leg.position;
                    (
                        leg.symbol.as_str(),
                        leg.sign > 0,
                        p.qty,
                        p.today,
                        p.cost(leg.data.unit),
                        leg.data.frozen_volume(),
                    )
                })
                .collect(),
        )
    }

    fn mark_updates(&mut self, quotes: &Bound<'_, PyDict>) -> PyResult<Updates<'_>> {
        let live = self
            .account
            .live
            .as_mut()
            .ok_or_else(|| PyValueError::new_err("账户持仓尚未初始化"))?;
        for (symbol, row) in quotes {
            let (price, unit, closed, valid): QuoteRow = row.extract()?;
            live.update(
                symbol.extract()?,
                Market {
                    price,
                    unit,
                    closed,
                    valid,
                },
            );
        }
        let mut rows = Vec::with_capacity(quotes.len());
        let (equity, expired, projected) =
            live.mark(|index, leg, mark| rows.push((index, marked(leg, mark))));
        Ok((equity, rows, expired, projected))
    }
}

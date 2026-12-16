//! 账户级 PyO3 边界。标准字段由 Rust 管理，渠道扩展载荷只在边界保留。
mod activity;
mod assets;
mod session;
use crate::futures_close::{plan_close, CloseDecision};
use activity::{Failure, Order, OrderRow, Query, TradeRow, LIMIT};
use assets::{Basis, BasisRow, Detail, Header};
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
use session::{Fields, Fill, FillKey, Session};

#[pyclass(name = "AccountLedger", module = "axile.server._native._simulation")]
pub(super) struct PyLedger {
    account: Account,
    session: Session,
}

type Key = (String, String);
type AssetView<'a> = (Header, Vec<Detail>, Vec<PositionRow<'a>>);
type OrderView = (
    Vec<OrderRow>,
    Vec<OrderRow>,
    bool,
    Option<String>,
    u64,
    String,
);
type ActivityView = (
    Vec<OrderRow>,
    Vec<TradeRow>,
    Vec<Failure>,
    String,
    usize,
    bool,
    Option<Query>,
);
type PositionQuantities = (f64, f64, f64, f64, f64);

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
    #[pyo3(signature = (started=None))]
    fn new(started: Option<String>) -> Self {
        let mut session = Session::new(0, Some("账户委托尚未同步".into()));
        session.sampled = started.unwrap_or_default();
        session.activity.started.clone_from(&session.sampled);
        Self {
            account: Account::default(),
            session,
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

    #[pyo3(signature = (message=None, started=None))]
    fn disconnect(&mut self, message: Option<String>, started: Option<String>) {
        self.account.disconnect();
        let version = self.session.version + 1;
        let activity_version = self.session.activity.version + 1;
        self.session = Session::new(version, message);
        self.session.sampled = started.unwrap_or_default();
        self.session
            .activity
            .started
            .clone_from(&self.session.sampled);
        self.session.activity.version = activity_version;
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

    fn begin_send(&mut self, symbol: String) -> PyResult<Option<String>> {
        let Some(id) = self.session.execution.id.clone() else {
            return Ok(None);
        };
        self.require_run(Some(&id))?;
        *self.session.execution.sending.entry(symbol).or_default() += 1;
        Ok(Some(id))
    }

    fn end_send(&mut self, symbol: &str, execution: Option<&str>) -> bool {
        if execution.is_none() || execution != self.execution() {
            return false;
        }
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

    #[getter]
    fn order_version(&self) -> u64 {
        self.session.version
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
        if !self.session.complete && self.session.error.as_ref() == Some(&message) {
            return;
        }
        self.account.invalidate();
        self.session.invalidate(message);
    }

    fn idle_version(&self) -> Option<u64> {
        self.session.idle().then_some(self.session.version)
    }

    fn require_execution(&self, execution: Option<&str>) -> PyResult<()> {
        if self.execution() != execution {
            return Err(PyRuntimeError::new_err(
                "账户执行已切换，禁止继续使用旧会话",
            ));
        }
        self.require_run(execution)
    }

    fn check_submission(&self, symbol: &str) -> PyResult<()> {
        self.require_run(None)?;
        if (self.execution().is_some() || self.session.basis.is_some())
            && !self.readable(Some(symbol))
        {
            return Err(PyRuntimeError::new_err(
                "账户持仓与成交尚未核清，已阻断本次下单",
            ));
        }
        Ok(())
    }

    fn install_assets(
        &mut self,
        basis: BasisRow,
        degraded: bool,
        execution: Option<String>,
        revision: Option<u64>,
        rows: Option<&Bound<'_, PyList>>,
        confirmed: Option<Vec<ConfirmedFill>>,
    ) -> PyResult<bool> {
        if self.execution().is_some() {
            return Ok(false);
        }
        if revision.is_some_and(|r| r != self.account.revision) {
            return Err(PyRuntimeError::new_err(
                "账户快照已被新回报更新，请重新读取账户",
            ));
        }
        if let Some(rows) = rows {
            if !self.sync((basis.0 .0, basis.0 .1), rows, None, confirmed)? {
                return Err(PyRuntimeError::new_err(
                    "账户查询与委托或成交回报未对齐，请重新读取账户",
                ));
            }
        }
        if !self.readable(None) {
            return Err(PyRuntimeError::new_err(
                "账户账本尚未核清，无法使用本次快照",
            ));
        }
        self.session.basis = Some(Basis::new(self.account.revision, degraded, basis));
        self.set_execution(execution);
        Ok(true)
    }

    #[getter]
    fn basis_current(&self) -> bool {
        self.session
            .basis
            .as_ref()
            .is_some_and(|b| b.revision == self.account.revision)
    }

    #[getter]
    fn has_basis(&self) -> bool {
        self.session.basis.is_some()
    }

    fn valuation_basis(&self, py: Python<'_>, stock: bool) -> PyResult<Option<assets::Prices>> {
        self.session
            .basis
            .as_ref()
            .map(|b| b.prices(py, stock))
            .transpose()
    }

    fn execution_position(
        &self,
        symbol: &str,
        execution: Option<&str>,
    ) -> PyResult<Option<PositionQuantities>> {
        if execution.is_none() {
            return Err(PyRuntimeError::new_err("当前执行未绑定账户"));
        }
        self.require_run(execution)?;
        if self.session.basis.as_ref().is_none_or(|b| b.degraded) {
            return Ok(None);
        }
        self.position_quantities(symbol).map(Some)
    }

    fn read_assets(
        &self,
        py: Python<'_>,
        symbol: Option<&str>,
        execution: Option<&str>,
    ) -> PyResult<AssetView<'_>> {
        self.require_run(execution)?;
        let unavailable = || PyRuntimeError::new_err("账户持仓与成交尚未核清，禁止按旧快照执行");
        let basis = self.session.basis.as_ref().ok_or_else(unavailable)?;
        let mut header = basis.header(py);
        (header.0, header.1) = self.cash().ok_or_else(unavailable)?;
        if self.basis_current() {
            if !self.readable(symbol) {
                return Err(unavailable());
            }
            let rows = basis.details(py, symbol);
            if symbol.is_some() {
                header.2 = rows.iter().map(|r| r.4).sum();
            }
            return Ok((header, rows, Vec::new()));
        }
        let rows = self.positions(symbol).ok_or_else(unavailable)?;
        header.2 = rows.is_empty().then_some(0.);
        Ok((header, Vec::new(), rows))
    }

    fn refresh_cash(
        &mut self,
        py: Python<'_>,
        revision: u64,
        cash: (f64, f64),
    ) -> PyResult<Option<AssetView<'_>>> {
        if revision != self.account.revision {
            return Ok(None);
        }
        self.require_run(None)?;
        if self.session.basis.is_none() || !self.readable(None) {
            return Err(PyRuntimeError::new_err(
                "账户持仓与成交尚未核清，禁止按旧快照执行",
            ));
        }
        self.set_cash(cash)?;
        if let Some(basis) = self
            .session
            .basis
            .as_mut()
            .filter(|b| b.revision == revision)
        {
            basis.revision = self.account.revision;
        }
        self.read_assets(py, None, None).map(Some)
    }

    fn known_symbols(&self) -> PyResult<Vec<String>> {
        self.session.known_symbols()
    }

    fn terminal_order(&self, py: Python<'_>, key: Key) -> Option<OrderRow> {
        self.session
            .get(&key)
            .filter(|o| o.terminal())
            .map(|o| o.row(py, &key))
    }

    fn pending(
        &self,
        py: Python<'_>,
        symbol: Option<&str>,
        now: Option<f64>,
    ) -> Option<Vec<OrderRow>> {
        if now.is_some_and(|n| {
            !self
                .session
                .fresh_at
                .is_some_and(|t| (0.0..1.0).contains(&(n - t)))
        }) {
            return None;
        }
        Some(self.session.active(py, symbol, false))
    }

    fn order_snapshot(&self, py: Python<'_>) -> PyResult<OrderView> {
        let mut active = self.session.active(py, None, true);
        let complete = self.session.complete
            && active
                .iter()
                .all(|r| matches!(r.1 .4.as_str(), "待成交" | "已报" | "部分成交"));
        let count = active.len();
        active.extend(self.session.resolved(py));
        self.session.activity.enrich(py, &mut active)?;
        let resolved = active.split_off(count);
        Ok((
            active,
            resolved,
            complete,
            self.session.error.clone(),
            self.session.version + self.session.activity.version,
            self.session.sampled.clone(),
        ))
    }

    fn expire_orders(&mut self) {
        self.session.fresh_at = None;
        self.session.version += 1;
        self.session.invalidated = self.session.version;
    }

    #[getter]
    fn invalidated_version(&self) -> u64 {
        self.session.invalidated
    }

    #[allow(clippy::too_many_arguments)]
    fn reconcile_orders(
        &mut self,
        py: Python<'_>,
        rows: Vec<(OrderRow, Option<bool>)>,
        watermark: u64,
        drop_missing: bool,
        symbol: Option<&str>,
        started: Option<f64>,
        sampled: String,
    ) -> PyResult<bool> {
        if watermark < self.session.baseline.max(self.session.invalidated) {
            return Ok(false);
        }
        let mut keys = std::collections::HashSet::new();
        let mut interrupted = false;
        let mut incoming = Vec::new();
        for (row, closing) in rows.into_iter().rev() {
            if symbol.is_none_or(|s| s == row.0 .0) && keys.insert(row.0.clone()) {
                incoming.push((row, closing));
            }
        }
        for (row, closing) in incoming.into_iter().rev() {
            interrupted |= self
                .accept_report(
                    py,
                    row,
                    closing,
                    true,
                    false,
                    Some(watermark),
                    sampled.clone(),
                )?
                .1;
        }
        self.finish_sync(keys, watermark, drop_missing, symbol, started);
        self.session.sampled = sampled;
        Ok(interrupted)
    }

    fn report(
        &mut self,
        py: Python<'_>,
        row: OrderRow,
        closing: Option<bool>,
        queried: bool,
        submitted: bool,
        sampled: String,
    ) -> PyResult<(bool, bool)> {
        self.accept_report(py, row, closing, queried, submitted, None, sampled)
    }

    fn remember_metadata(&mut self, py: Python<'_>, key: Key, data: Py<PyDict>) -> PyResult<()> {
        if let Some(old) = self.session.metadata.get(&key) {
            if !old.bind(py).eq(data.bind(py))? {
                self.session.version += 1;
            }
        } else {
            self.session.version += 1;
        }
        self.session.metadata.put(key, data, 4096);
        Ok(())
    }

    fn metadata(&self, py: Python<'_>, id: String, symbol: Option<String>) -> Option<Py<PyDict>> {
        let rows = &self.session.metadata;
        if let Some(s) = &symbol {
            if let Some(value) = rows.get(&(s.clone(), id.clone())) {
                return Some(value.clone_ref(py));
            }
        }
        let mut found = rows.iter().filter(|(key, _)| key.1 == id);
        let (key, data) = found.next()?;
        if found.next().is_some() || (symbol.is_some() && !key.0.is_empty()) {
            return None;
        }
        Some(data.clone_ref(py))
    }

    #[getter]
    fn activity_version(&self) -> u64 {
        self.session.activity.version
    }

    fn activity_symbols(&self) -> Vec<String> {
        self.session.activity.symbols()
    }

    fn observe_order(&mut self, py: Python<'_>, row: OrderRow) -> PyResult<()> {
        let (key, fields, extra) = row;
        let activity = &mut self.session.activity;
        let old = activity.orders.get(&key).map(|o| o.as_ref());
        let order = Order::merge(py, old, fields, extra)?;
        activity.observe(key, std::sync::Arc::new(order));
        Ok(())
    }

    fn observe_trade(&mut self, py: Python<'_>, row: TradeRow, historical: bool) -> PyResult<()> {
        self.session.activity.trade(py, row, historical)
    }

    fn reconcile_trades(
        &self,
        py: Python<'_>,
        rows: Vec<TradeRow>,
        key: Key,
        since: u64,
    ) -> Vec<TradeRow> {
        self.session.activity.reconcile(py, rows, key, since)
    }

    fn record_failure(&mut self, failure: Failure) {
        let a = &mut self.session.activity;
        if a.failures.get(&failure.0).is_none() {
            a.dropped |= a.failures.put(failure.0.clone(), failure, LIMIT);
        }
    }

    fn mark_query(&mut self, symbol: String, query: Query) {
        self.session.activity.queries.insert(symbol, query);
    }

    fn enrich_order(&self, py: Python<'_>, mut row: OrderRow) -> PyResult<OrderRow> {
        self.session
            .activity
            .enrich(py, std::slice::from_mut(&mut row))?;
        Ok(row)
    }

    fn activity_snapshot(&self, py: Python<'_>, symbol: Option<&str>) -> PyResult<ActivityView> {
        let a = &self.session.activity;
        let mut orders: Vec<_> = a
            .orders
            .iter()
            .filter(|(k, _)| symbol.is_none_or(|s| s == k.0))
            .map(|(k, o)| o.row(py, k))
            .collect();
        let failures = a
            .failures
            .iter()
            .filter(|(_, f)| symbol.is_none_or(|s| s == f.3))
            .map(|(_, f)| f.clone())
            .collect();
        a.enrich(py, &mut orders)?;
        Ok((
            orders,
            a.records(py, symbol),
            failures,
            a.started.clone(),
            LIMIT,
            a.dropped,
            a.queries.get(symbol.unwrap_or_default()).cloned(),
        ))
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

    #[allow(clippy::too_many_arguments)]
    fn record_trade(
        &mut self,
        key: Key,
        identity: (String, String),
        fill: (f64, f64),
        side: Option<(bool, bool, Option<f64>)>,
        unit: Option<f64>,
        freeze_open: bool,
        require_close_split: bool,
    ) -> (bool, bool) {
        if key.1.is_empty() || identity.1.is_empty() {
            self.account.invalidate();
            return (false, false);
        }
        let revision = self.account.revision;
        let delivered = self.trade(
            key.clone(),
            identity,
            fill,
            side,
            unit,
            freeze_open,
            require_close_split,
        );
        let interrupt =
            delivered && revision != self.account.revision && self.session.execution.external(key);
        (delivered, interrupt)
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
    fn position_quantities(&self, symbol: &str) -> PyResult<PositionQuantities> {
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

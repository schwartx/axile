//! Python 仅负责参数提取与错误类型映射。
use crate::futures_close::{plan_close, CloseDecision};
use axile_accounting::channels::{Audit, BalanceUpdate, Identity, Origin};
use axile_accounting::execution::{self, Dispatch, Evidence, Positions, Slice};
use axile_accounting::valuation;
use axile_accounting::{
    activity::{Failure, OrderRow, Query, TradeRow},
    assets::{self, BasisRow},
    futures::{Quantities as FuturesQuantities, TargetPlan},
    resident::*,
    ConfirmedFill, WalletKey, WalletRow,
};
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
    types::PyDict,
};
use std::collections::{HashMap, HashSet};

fn error(e: Error) -> PyErr {
    match e {
        Error::Invalid(s) => PyValueError::new_err(s),
        Error::Runtime(s) => PyRuntimeError::new_err(s),
    }
}

#[pyclass(name = "AccountLedger", module = "axile.server._native._simulation")]
pub(super) struct PyLedger(Resident);

#[pymethods]
impl PyLedger {
    #[new]
    #[pyo3(signature = (started=None))]
    fn new(started: Option<String>) -> Self {
        Self(Resident::new(started))
    }
    #[staticmethod]
    fn outcome(
        start: f64,
        final_qty: f64,
        target: f64,
        orders: Vec<Evidence>,
        trades: Vec<(String, f64)>,
    ) -> execution::Outcome {
        let any = !trades.is_empty();
        execution::outcome(start, final_qty, target, orders, trades, any)
    }
    fn execution_outcome(
        &self,
        symbol: &str,
        start: f64,
        final_qty: f64,
        target: f64,
    ) -> execution::Outcome {
        self.0.execution_outcome(symbol, start, final_qty, target)
    }
    fn size_target(
        &self,
        target: axile_accounting::sizing::Target,
        market: axile_accounting::sizing::Market,
        rules: axile_accounting::sizing::Rules,
    ) -> PyResult<axile_accounting::sizing::Size> {
        self.0.size_target(target, market, rules).map_err(error)
    }
    #[staticmethod]
    fn quantize(volume: f64, step: f64) -> PyResult<f64> {
        axile_accounting::sizing::quantize(volume, step).map_err(error)
    }
    fn clear_targets(&self, futures: bool) -> PyResult<(Positions, Positions)> {
        self.0.clear_targets(futures).map_err(error)
    }
    fn plan_target(&self, symbol: &str, target: f64, clear: bool) -> PyResult<TargetPlan> {
        self.0.plan_target(symbol, target, clear).map_err(error)
    }
    fn futures_position(&self, symbol: &str) -> PyResult<FuturesQuantities> {
        self.0.futures_position(symbol).map_err(error)
    }
    fn validate_futures_order(
        &self,
        symbol: &str,
        sell: bool,
        volume: f64,
        close: bool,
        protect_today: bool,
    ) -> PyResult<()> {
        self.0
            .validate_futures_order(symbol, sell, volume, close, protect_today)
            .map_err(error)
    }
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
        self.0
            .sync_wallet(balance, rows, cash, timestamp, times, expected_revision)
            .map_err(error)
    }
    fn wallet_trade(
        &mut self,
        row: TradeRow,
        buy: bool,
        side: Option<bool>,
        time: i64,
        rate: f64,
    ) -> PyResult<bool> {
        self.0
            .wallet_trade(row, buy, side, time, rate)
            .map_err(error)
    }
    fn defer(&mut self, total: f64) {
        self.0.defer(total)
    }
    fn missing_orders(&self) -> Vec<(&str, &str)> {
        self.0.missing_orders()
    }
    fn needs_fills(&self, traded: f64) -> bool {
        self.0.needs_fills(traded)
    }
    #[pyo3(signature = (cash, rows, *, traded=None, confirmed=None, market=None))]
    fn sync(
        &mut self,
        cash: (f64, f64),
        rows: Vec<SnapshotRow>,
        traded: Option<f64>,
        confirmed: Option<&PyFills>,
        market: Option<(
            String,
            HashMap<String, axile_accounting::channels::Price>,
            f64,
        )>,
    ) -> PyResult<bool> {
        let accepted = self
            .0
            .sync(cash, rows, traded, confirmed.map(|fills| fills.0.clone()))
            .map_err(error)?;
        if accepted {
            if let Some((day, snapshots, limit)) = market {
                self.0.ctp_basis(day, snapshots, limit);
            }
        }
        Ok(accepted)
    }
    #[pyo3(signature = (message=None, started=None))]
    fn disconnect(&mut self, message: Option<String>, started: Option<String>) {
        self.0.disconnect(message, started)
    }
    #[getter]
    fn execution(&self) -> Option<&str> {
        self.0.execution()
    }
    #[setter]
    fn set_execution(&mut self, id: Option<String>) {
        self.0.set_execution(id)
    }
    #[getter]
    fn interruption(&self) -> Option<&str> {
        self.0.interruption()
    }
    fn register_submission(&mut self, key: Key) {
        self.0.register_submission(key)
    }
    fn owns_order(&self, key: Key) -> bool {
        self.0.owns_order(key)
    }
    fn begin_send(&mut self, symbol: String) -> PyResult<Option<String>> {
        self.0.begin_send(symbol).map_err(error)
    }
    fn end_send(&mut self, symbol: &str, execution: Option<&str>) -> bool {
        self.0.end_send(symbol, execution)
    }
    #[getter]
    fn order_version(&self) -> u64 {
        self.0.order_version()
    }
    #[getter]
    fn complete(&self) -> bool {
        self.0.complete()
    }
    #[getter]
    fn error(&self) -> Option<&str> {
        self.0.error()
    }
    #[setter]
    fn set_error(&mut self, message: Option<String>) {
        self.0.set_error(message)
    }
    fn invalidate_orders(&mut self, message: String) {
        self.0.invalidate_orders(message)
    }
    fn idle_version(&self) -> Option<u64> {
        self.0.idle_version()
    }
    fn require_execution(&self, execution: Option<&str>) -> PyResult<()> {
        self.0.require_execution(execution).map_err(error)
    }
    fn check_submission(&self, symbol: &str) -> PyResult<()> {
        self.0.check_submission(symbol).map_err(error)
    }
    fn install_assets(
        &mut self,
        basis: BasisRow,
        degraded: bool,
        execution: Option<String>,
        revision: Option<u64>,
        rows: Option<Vec<SnapshotRow>>,
        confirmed: Option<Vec<axile_accounting::channels::FillInput>>,
    ) -> PyResult<bool> {
        self.0
            .install_assets(basis, degraded, execution, revision, rows, confirmed)
            .map_err(error)
    }
    #[getter]
    fn basis_current(&self) -> bool {
        self.0.basis_current()
    }
    #[getter]
    fn has_basis(&self) -> bool {
        self.0.has_basis()
    }
    #[getter]
    fn observed_at(&self) -> Option<&str> {
        self.0.observed_at()
    }
    fn estimate_last(
        &mut self,
        stock: bool,
        closed: bool,
        quotes: HashMap<String, assets::Quote>,
        window: assets::QuoteWindow,
    ) -> PyResult<Option<assets::Estimate<'_>>> {
        self.0
            .estimate_last(stock, closed, quotes, window)
            .map_err(error)
    }
    fn execution_position(
        &self,
        symbol: &str,
        execution: Option<&str>,
    ) -> PyResult<Option<PositionQuantities>> {
        self.0.execution_position(symbol, execution).map_err(error)
    }
    fn read_assets(
        &self,
        symbol: Option<&str>,
        execution: Option<&str>,
    ) -> PyResult<AssetView<'_>> {
        self.0.read_assets(symbol, execution).map_err(error)
    }
    fn refresh_cash(&mut self, revision: u64, cash: (f64, f64)) -> PyResult<Option<AssetView<'_>>> {
        self.0.refresh_cash(revision, cash).map_err(error)
    }
    fn known_symbols(&self) -> PyResult<Vec<String>> {
        self.0.known_symbols().map_err(error)
    }
    fn terminal_order(&self, key: Key) -> Option<OrderRow> {
        self.0.terminal_order(key)
    }
    fn pending(&self, symbol: Option<&str>, now: Option<f64>) -> Option<Vec<OrderRow>> {
        self.0.pending(symbol, now)
    }
    fn order_snapshot(&self) -> PyResult<OrderView> {
        self.0.order_snapshot().map_err(error)
    }
    fn expire_orders(&mut self) {
        self.0.expire_orders()
    }
    #[getter]
    fn invalidated_version(&self) -> u64 {
        self.0.invalidated_version()
    }
    #[allow(clippy::too_many_arguments)]
    fn reconcile_orders(
        &mut self,
        rows: Vec<OrderRow>,
        watermark: u64,
        drop_missing: bool,
        symbol: Option<&str>,
        started: Option<f64>,
        sampled: String,
    ) -> PyResult<bool> {
        self.0
            .reconcile_orders(rows, watermark, drop_missing, symbol, started, sampled)
            .map_err(error)
    }
    fn report(
        &mut self,
        row: OrderRow,
        closing: Option<bool>,
        queried: bool,
        sampled: String,
    ) -> PyResult<(bool, bool)> {
        self.0
            .report(row, closing, queried, false, sampled)
            .map_err(error)
    }
    fn remember_metadata(&mut self, key: Key, data: String) {
        self.0.remember_metadata(key, data)
    }
    fn metadata(&self, id: String, symbol: Option<String>) -> Option<String> {
        self.0.metadata(id, symbol)
    }
    #[getter]
    fn activity_version(&self) -> u64 {
        self.0.activity_version()
    }
    fn activity_symbols(&self) -> Vec<String> {
        self.0.activity_symbols()
    }
    fn observe_order(&mut self, row: OrderRow) -> PyResult<()> {
        self.0.observe_order(row).map_err(error)
    }
    fn observe_trade(&mut self, row: TradeRow, historical: bool) -> PyResult<()> {
        self.0.observe_trade(row, historical).map_err(error)
    }
    fn reconcile_trades(&self, rows: Vec<TradeRow>, key: Key, since: u64) -> Vec<TradeRow> {
        self.0.reconcile_trades(rows, key, since)
    }
    fn record_failure(&mut self, failure: Failure) {
        self.0.record_failure(failure)
    }
    fn mark_query(&mut self, symbol: String, query: Query) {
        self.0.mark_query(symbol, query)
    }
    fn enrich_order(&self, row: OrderRow) -> PyResult<OrderRow> {
        self.0.enrich_order(row).map_err(error)
    }
    fn activity_snapshot(&self, symbol: Option<&str>) -> PyResult<ActivityView> {
        self.0.activity_snapshot(symbol).map_err(error)
    }
    #[setter]
    fn set_cash(&mut self, cash: (f64, f64)) -> PyResult<()> {
        self.0.set_cash(cash).map_err(error)
    }
    #[getter]
    fn cash(&self) -> Option<(f64, f64)> {
        self.0.cash()
    }
    #[getter]
    fn revision(&self) -> u64 {
        self.0.revision()
    }
    fn invalidate(&mut self) {
        self.0.invalidate()
    }
    #[getter]
    fn valid(&self) -> bool {
        self.0.valid()
    }
    #[getter]
    fn settled(&self) -> bool {
        self.0.settled()
    }
    #[getter]
    fn reconciling(&self) -> bool {
        self.0.reconciling()
    }
    fn order_ready(&self, key: Key) -> bool {
        self.0.order_ready(key)
    }
    fn replacement(&self, key: Key) -> Option<(f64, f64)> {
        self.0.replacement(key)
    }
    fn submit(&mut self, key: Key, volume: f64, parent: Option<(String, f64)>) -> bool {
        self.0.submit(key, volume, parent)
    }
    fn not_sent(&mut self, key: Key, parent: Option<String>) {
        self.0.not_sent(key, parent)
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
        self.0
            .order(key, volume, filled, terminal, canceled, closing, queried)
    }
    #[allow(clippy::too_many_arguments)]
    fn record_trade(
        &mut self,
        row: TradeRow,
        side: Option<axile_accounting::channels::FillSide>,
        unit: Option<f64>,
        freeze_open: bool,
        require_close_split: bool,
    ) -> PyResult<(bool, bool)> {
        self.0
            .record_trade(row, side, unit, freeze_open, require_close_split)
            .map_err(error)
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
        self.0.trade(
            key,
            identity,
            fill,
            side,
            unit,
            freeze_open,
            require_close_split,
        )
    }
    #[getter]
    fn symbols(&self) -> Vec<&str> {
        self.0.symbols()
    }
    #[pyo3(signature = (symbol=None))]
    fn readable(&self, symbol: Option<&str>) -> bool {
        self.0.readable(symbol)
    }
    fn position_quantities(&self, symbol: &str) -> PyResult<PositionQuantities> {
        self.0.position_quantities(symbol).map_err(error)
    }
    #[pyo3(signature = (symbol=None))]
    fn positions(&self, symbol: Option<&str>) -> Option<Vec<PositionRow<'_>>> {
        self.0.positions(symbol)
    }
    fn held_symbols(&self) -> PyResult<HashSet<String>> {
        self.0.held_symbols().map_err(error)
    }
    fn mark_updates(
        &mut self,
        quotes: std::collections::HashMap<String, QuoteRow>,
    ) -> PyResult<Updates<'_>> {
        self.0.mark_updates(quotes).map_err(error)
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
            &self.0.account,
            symbol,
            sell,
            volume,
            exchange,
            overrides,
            fallback,
        )
    }

    fn dispatch(
        &mut self,
        symbol: String,
        target: f64,
        lock: bool,
        clear: bool,
    ) -> PyResult<Dispatch> {
        self.0.dispatch(symbol, target, lock, clear).map_err(error)
    }
    fn net(&self, symbol: &str) -> PyResult<f64> {
        self.0.net(symbol).map_err(error)
    }
    fn reduction(&self, symbol: &str, target: f64) -> PyResult<(f64, Option<f64>, &'static str)> {
        self.0.reduction(symbol, target).map_err(error)
    }
    fn begin_recovery(&mut self, positions: Positions) {
        self.0.recovery.begin(positions)
    }
    fn recover_orders(
        &mut self,
        symbol: String,
        review: &PyReview,
    ) -> PyResult<(Option<f64>, Positions)> {
        self.0.recover_orders(symbol, &review.0).map_err(error)
    }
    fn resolve(&mut self, skip: HashSet<String>, degraded: bool) -> Positions {
        self.0.resolve(skip, degraded)
    }
    fn resolved_positions(&self) -> Positions {
        self.0.recovery.resolved.clone()
    }
    fn has_pending_positions(&self) -> bool {
        !self.0.recovery.pending.is_empty()
    }
    fn clear_pending_positions(&mut self) {
        self.0.recovery.pending.clear()
    }
    fn checkpoint_positions(&mut self) -> Positions {
        self.0.checkpoint_positions()
    }
    fn finish_phase(
        &mut self,
        symbols: Vec<String>,
    ) -> PyResult<Vec<(f64, Option<f64>, Option<bool>)>> {
        self.0.finish_phase(symbols).map_err(error)
    }
    fn ready_for_opening(&self) -> bool {
        self.0.ready_for_opening()
    }
    fn unchanged(&self, symbol: &str, target: f64) -> bool {
        self.0.unchanged(symbol, target)
    }
    fn start_futures(
        &mut self,
        symbol: String,
        target: f64,
        clear: bool,
        protect: bool,
    ) -> PyResult<f64> {
        self.0
            .start_futures(symbol, target, clear, protect)
            .map_err(error)
    }
    fn futures_step(
        &mut self,
        symbol: &str,
        advance: bool,
    ) -> PyResult<(f64, bool, Option<execution::LegCommand>)> {
        self.0.futures_step(symbol, advance).map_err(error)
    }
    fn begin_cancel(&mut self) -> Vec<Key> {
        self.0.begin_cancel()
    }
    fn cancel_deltas(&self) -> HashMap<Key, f64> {
        self.0.cancel_deltas()
    }
    fn settle_cancel(&mut self, recovered: HashSet<Key>) -> PyResult<bool> {
        self.0.settle_cancel(recovered).map_err(error)
    }
    fn begin_phase(&mut self, symbol: String, target: f64) {
        self.0.begin_phase(symbol, target)
    }
    fn reserve_submission(
        &mut self,
        symbol: &str,
        buy: bool,
        qty: f64,
        offset: &str,
    ) -> PyResult<Option<u64>> {
        self.0.reserve(symbol, buy, qty, offset).map_err(error)
    }
    fn sending(&mut self, symbol: &str, token: u64) -> PyResult<()> {
        self.0.sending(symbol, token).map_err(error)
    }
    fn check_sell(&self, symbol: &str, qty: f64, broker: Option<f64>) -> PyResult<()> {
        self.0.check_sell(symbol, qty, broker).map_err(error)
    }
    fn fail_send(&mut self, symbol: &str, token: u64, rejected: bool) -> PyResult<bool> {
        self.0
            .finish_send(symbol, token, None, !rejected)
            .map_err(error)
    }
    fn submitted(
        &mut self,
        symbol: &str,
        token: Option<u64>,
        row: OrderRow,
        sampled: String,
    ) -> PyResult<()> {
        self.0.submitted(symbol, token, row, sampled).map_err(error)
    }
    fn ctp_order_fields(&self, key: Key) -> PyResult<Option<String>> {
        self.0.ctp_order_fields(&key).map_err(error)
    }
    fn stock_tick(&mut self, symbol: String, price: f64, timestamp: f64, stamp: String) {
        self.0.stock_tick(symbol, price, timestamp, stamp)
    }
    fn clear_stock_ticks(&mut self) {
        self.0.channels.stock_ticks.clear()
    }
    fn ctp_associate(&mut self, key: Identity, id: String) -> bool {
        self.0.channels.associate(key, id)
    }
    fn ctp_resolve(&self, key: Identity) -> (Option<String>, bool) {
        self.0.channels.resolve(&key)
    }
    fn ctp_blocked(&self) -> bool {
        self.0.channels.blocked()
    }
    fn ctp_restore(&mut self, facts: HashMap<String, Py<PyAny>>) {
        self.0.channels.restore(
            facts
                .into_iter()
                .map(|(id, fact)| (id, Box::new(fact) as axile_accounting::channels::Payload)),
        )
    }
    fn ctp_submission(&self, py: Python<'_>, id: &str) -> Option<Py<PyAny>> {
        self.0
            .channels
            .submission(id)
            .map(|v| v.downcast_ref::<Py<PyAny>>().unwrap().clone_ref(py))
    }
    fn ctp_reported(&mut self, id: &str, fact: Option<Py<PyAny>>) {
        self.0.channels.reported(
            id,
            fact.map(|f| Box::new(f) as axile_accounting::channels::Payload),
        )
    }
    fn ctp_hold(&mut self, key: Identity, payload: Py<PyAny>) {
        self.0.channels.unresolved.insert(key, Box::new(payload));
    }
    fn ctp_release(&mut self, key: Identity) {
        self.0.channels.unresolved.remove(&key);
    }
    fn ctp_waiting(&self, py: Python<'_>) -> Vec<Py<PyAny>> {
        self.0
            .channels
            .unresolved
            .values()
            .map(|v| v.downcast_ref::<Py<PyAny>>().unwrap().clone_ref(py))
            .collect()
    }
    fn claim_terminal(&mut self, key: Key) -> bool {
        self.0.session.execution.terminal_audits.insert(key)
    }
    fn release_terminal(&mut self, key: Key, execution: Option<String>) {
        if self.0.session.execution.id == execution {
            self.0.session.execution.terminal_audits.remove(&key);
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn estimate_ctp(
        &mut self,
        revision: u64,
        day: String,
        limit: f64,
        inputs: HashMap<String, valuation::CtpInput>,
    ) -> PyResult<Option<valuation::CtpView<'_>>> {
        self.0
            .estimate_ctp(revision, day, limit, inputs)
            .map_err(error)
    }
    fn wallet_mark(&mut self, symbol: String, price: f64, time: i64, now: i64, age: u64) {
        self.0.wallet_mark(symbol, price, time, now, age)
    }
    fn clear_marks(&mut self, symbol: Option<&str>) {
        self.0.clear_marks(symbol)
    }
    fn estimate_wallet(
        &mut self,
        now: i64,
        age: u64,
    ) -> PyResult<Option<valuation::WalletView<'_>>> {
        self.0.estimate_wallet(now, age).map_err(error)
    }
    #[staticmethod]
    fn position_values(rows: Vec<valuation::ValueInput>) -> valuation::Values {
        valuation::values(rows)
    }
    fn wallet_snapshot(
        &mut self,
        wallet: HashMap<String, f64>,
        pnl: Vec<(f64, f64)>,
        rows: Vec<WalletRow>,
        cash: (f64, f64),
        times: HashMap<WalletKey, i64>,
        revision: u64,
    ) -> PyResult<Option<u64>> {
        self.0
            .wallet_snapshot(wallet, pnl, rows, cash, times, revision)
            .map_err(error)
    }
    fn wallet_update(
        &mut self,
        updates: Vec<BalanceUpdate>,
        positions: Vec<WalletRow>,
        time: i64,
        order: bool,
    ) -> PyResult<bool> {
        self.0
            .wallet_update(updates, positions, time, order)
            .map_err(error)
    }
}

#[pyclass(name = "TerminalAudit", module = "axile.server._native._simulation")]
pub(super) struct PyAudit(Audit);

#[pymethods]
impl PyAudit {
    #[new]
    fn new() -> Self {
        Self(Audit::default())
    }
    fn register(&mut self, id: String, origin: Origin) {
        self.0.register(id, origin)
    }
    fn discard(&mut self, id: &str) {
        self.0.discard(id)
    }
    fn enqueue(&mut self, id: String, symbol: &str, filled: f64) -> bool {
        self.0.enqueue(id, symbol, filled)
    }
    fn origin(&self, id: &str) -> Option<Origin> {
        self.0.origins.get(id).cloned()
    }
    fn idle(&self) -> bool {
        self.0.pending.is_empty()
    }
    fn finish(&mut self, id: String, filled: f64, volume: f64, written: bool) -> bool {
        self.0.finish(id, filled, volume, written)
    }
}

use axile_accounting::{session::FillKey, tracking::Scope};

#[pyclass(name = "OrderScope", module = "axile.server._native._simulation")]
pub(super) struct PyScope(Scope);

#[pymethods]
impl PyScope {
    #[new]
    fn new() -> Self {
        Self(Scope::default())
    }
    fn buffer_order(&mut self, ids: Vec<String>, row: OrderRow) {
        self.0.buffer_order(ids, row)
    }
    fn buffer_trade(&mut self, ids: Vec<String>, row: TradeRow) {
        self.0.buffer_trade(ids, row)
    }
    fn buffer_link(&mut self, book: &PyLedger, ids: Vec<String>, key: Key) -> bool {
        self.0.buffer_link(&book.0, ids, key)
    }
    fn buffer_fill(&mut self, book: &PyLedger, ids: Vec<String>, key: FillKey) -> bool {
        self.0.buffer_fill(&book.0, ids, key)
    }
    fn absorb(&mut self, id: &str, ids: Vec<String>) -> PyResult<Option<OrderRow>> {
        self.0.absorb(id, ids).map_err(error)
    }
    fn snapshot(&self, start: f64) -> (Option<f64>, Vec<OrderRow>) {
        self.0.snapshot(start)
    }
    fn reconcile(
        &mut self,
        book: &PyLedger,
        key: Key,
        since: u64,
        keys: Vec<FillKey>,
    ) -> Vec<usize> {
        self.0.reconcile(&book.0, key, since, keys)
    }
    fn early_terminal(&self, symbol: &str, id: &str) -> Option<OrderRow> {
        self.0.early_terminal(symbol, id)
    }
    fn checkpoint(&self, terminal: bool, refresh: bool) -> Vec<(u64, OrderRow)> {
        self.0.checkpoint(terminal, refresh)
    }
    fn acknowledge(&mut self, versions: Vec<(String, u64)>) {
        self.0.acknowledge(versions)
    }
    fn link(&mut self, book: &PyLedger, key: Key, id: String) -> bool {
        self.0.link(&book.0, key, id)
    }
    fn observe(&mut self, row: OrderRow) -> PyResult<()> {
        self.0.observe(row).map_err(error)
    }
    fn link_fill(&mut self, book: &PyLedger, id: &str, key: FillKey) -> Option<bool> {
        self.0.link_fill(&book.0, id, key)
    }
    fn fill(&mut self, id: &str, row: TradeRow) -> bool {
        self.0.fill(id, row)
    }
    fn complete(&mut self, id: &str) {
        self.0.complete(id)
    }
    fn ids(&self, done: bool) -> Vec<String> {
        self.0.ids(done)
    }
    fn get(&self, id: &str, position: bool) -> Option<OrderRow> {
        self.0.get(id, position)
    }
    fn remaining(&self, id: &str) -> f64 {
        self.0.remaining(id)
    }
    fn missing(&self) -> Vec<String> {
        self.0.missing()
    }
    fn trades(&self, id: Option<&str>) -> Vec<TradeRow> {
        self.0.trades(id)
    }
    fn prepare_live_order(
        &self,
        book: &PyLedger,
        symbol: &str,
        execution: &str,
        start: Option<f64>,
        request: execution::Request,
    ) -> PyResult<Option<(f64, f64, bool, bool)>> {
        book.0.require_execution(Some(execution)).map_err(error)?;
        let current = book.0.net(symbol).map_err(error)?;
        Ok(self
            .0
            .prepare_order(start, current, request, HashSet::new()))
    }
    fn prepare_order(
        &self,
        start: Option<f64>,
        current: f64,
        request: execution::Request,
        skip: HashSet<String>,
    ) -> Option<(f64, f64, bool, bool)> {
        self.0.prepare_order(start, current, request, skip)
    }
    fn resolve(&self, ids: Vec<String>, trade: bool) -> PyResult<Option<String>> {
        self.0.resolve(ids, trade).map_err(error)
    }
    fn contains(&self, id: &str, done: bool) -> bool {
        self.0.contains(id, done)
    }

    fn outcome(&self, start: f64, final_qty: f64, target: f64) -> execution::Outcome {
        self.0.outcome(start, final_qty, target)
    }
    fn plan_slice(
        &self,
        book: &PyLedger,
        symbol: &str,
        run: &str,
        start: Option<f64>,
        intent: execution::Intent,
    ) -> PyResult<Option<Slice>> {
        let positions = book
            .0
            .execution_position(symbol, Some(run))
            .map_err(error)?
            .ok_or_else(|| PyValueError::new_err("持仓尚未确认"))?;
        Ok(self.0.plan_slice(
            positions,
            start,
            intent,
            book.0.opening_leg(symbol, intent.0),
        ))
    }
    fn plan_simulated_slice(
        &self,
        positions: PositionQuantities,
        start: Option<f64>,
        intent: execution::Intent,
    ) -> Option<Slice> {
        self.0.plan_slice(positions, start, intent, false)
    }
}

use axile_accounting::recovery::{Basis as ReviewBasis, Review};
#[pyclass(name = "OrderReview", module = "axile.server._native._simulation")]
pub(super) struct PyReview(Review);
#[pymethods]
impl PyReview {
    #[new]
    fn new(base: ReviewBasis, recorded: Option<ReviewBasis>) -> Self {
        Self(Review::new(base, recorded))
    }
    fn missing(&self) -> Vec<String> {
        self.0.missing()
    }
    fn accept(&mut self, row: Evidence) -> f64 {
        self.0.accept(row)
    }
}

use axile_accounting::channels::{FillInput, TotalsInput, Turnover};
#[pyclass(name = "Turnover", module = "axile.server._native._simulation")]
pub(super) struct PyTurnover(Turnover);
#[pymethods]
impl PyTurnover {
    #[staticmethod]
    fn aggregate(rows: Vec<TotalsInput>) -> Option<Self> {
        Turnover::new(rows).map(Self)
    }
    #[getter]
    fn volume(&self) -> f64 {
        self.0.volume
    }
    fn match_trades(&self, rows: Vec<(FillInput, f64)>) -> Option<PyFills> {
        self.0.match_trades(rows).map(PyFills)
    }
}

#[pyclass(name = "ConfirmedFills", module = "axile.server._native._simulation")]
pub(super) struct PyFills(Vec<ConfirmedFill>);

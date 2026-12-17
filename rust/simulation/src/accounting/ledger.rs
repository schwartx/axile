//! Python 仅负责参数提取与错误类型映射。
use super::engine::{
    answer, condition, failure, intent, Answer, ErrorRow, Notification, PyCommand, Request,
};
use axile_accounting::channels::{
    Audit, BalanceUpdate, Identity, Origin, WalletDetail, WalletFunds, WalletSnapshot,
};
use axile_accounting::control::{
    Bucket, Groups, Operations, QueueRow, Quota, Receipt, Stamp, Ticket, Usage,
};
use axile_accounting::engine::{self, Intent};
use axile_accounting::execution::{Evidence, Positions};
use axile_accounting::sizing::{Size, Specification};
use axile_accounting::valuation;
use axile_accounting::{
    activity::{Failure, OrderRow, Query, TradeRow},
    assets::{self, BasisRow},
    resident::*,
    WalletRow,
};
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
};
use std::collections::{HashMap, HashSet};

#[pyclass(name = "ControlUsage", module = "axile.server._native._simulation")]
pub(super) struct PyUsage(Usage);
#[pymethods]
impl PyUsage {
    #[new]
    fn new(timezone: &str, ops: Operations, groups: Groups) -> PyResult<Self> {
        let tz = timezone
            .parse()
            .map_err(|_| PyValueError::new_err("流控时区无效"))?;
        Ok(Self(Usage::new(tz, ops, groups)))
    }
    fn rows(&self) -> Vec<((Bucket, String), i64)> {
        self.0.deltas.iter().map(|(k, v)| (k.clone(), *v)).collect()
    }
}

#[pyclass(frozen)]
struct QuotaView(Quota);
#[pymethods]
impl QuotaView {
    fn waiting(&self) -> Vec<QueueRow> {
        self.0.waiting()
    }
    fn names(&self) -> (HashSet<String>, HashSet<String>) {
        let (ops, symbols) = self.0.names();
        (
            ops.into_iter().map(str::to_owned).collect(),
            symbols.into_iter().map(str::to_owned).collect(),
        )
    }
    #[pyo3(signature=(ops,symbol,date,kind,start))]
    fn count(
        &self,
        ops: Vec<String>,
        symbol: Option<&str>,
        date: &str,
        kind: &str,
        start: &str,
    ) -> i64 {
        self.0.count(&ops, symbol, date, kind, start)
    }
    #[pyo3(signature=(ops,symbol))]
    fn last(&self, ops: Vec<String>, symbol: Option<&str>) -> Option<i64> {
        self.0.last(&ops, symbol)
    }
}

type Advance = (
    Vec<PyCommand>,
    Vec<Notification>,
    Option<f64>,
    bool,
    Option<u64>,
    Vec<(Option<String>, Receipt)>,
);

fn error(e: Error) -> PyErr {
    match e {
        Error::Invalid(s) => PyValueError::new_err(s),
        Error::Runtime(s) => PyRuntimeError::new_err(s),
    }
}

// PyErr 延迟到归还账本借用后再构造 Python 异常。不能在这里触发可能释放 GIL 的异常归一化。
pyo3::create_exception!(_simulation, LedgerCommandError, PyRuntimeError);

fn command_error(e: Error) -> PyErr {
    let f = engine::Failure::from(e);
    LedgerCommandError::new_err((f.message, f.code, f.retry_after))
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
    fn futures_scope(symbol: &str, products: Vec<(String, String)>) -> Option<String> {
        engine::futures_scope(symbol, &products)
    }
    fn start_engine(
        &mut self,
        run: &str,
        deadline: Option<f64>,
        flags: (bool, bool, bool, bool),
        parallel: usize,
        targets: engine::Input,
    ) -> PyResult<()> {
        self.0
            .start_engine(run, deadline, flags, parallel, targets.into())
            .map_err(error)
    }
    #[pyo3(signature=(ticket,op,symbol,order))]
    fn consume_operation(
        &mut self,
        ticket: u64,
        op: &str,
        symbol: Option<&str>,
        order: Option<&str>,
    ) -> PyResult<Receipt> {
        self.0
            .consume_operation(ticket, op, symbol, order)
            .map_err(error)
    }
    fn discard_operation(&mut self, ticket: u64) -> Option<(Option<String>, Receipt)> {
        self.0.discard_operation(ticket)
    }
    fn load_control(
        &mut self,
        identity: (String, String),
        counts: Vec<(Bucket, i64)>,
        last: Vec<(Stamp, i64)>,
    ) -> PyResult<()> {
        self.0.quota.bind(identity).map_err(error)?;
        self.0.quota.load(counts, last);
        Ok(())
    }
    fn control_view(&self) -> QuotaView {
        QuotaView(self.0.quota.clone())
    }
    #[pyo3(signature=(kind,now,deadline=None))]
    fn broker_limit(&mut self, kind: &str, now: i64, deadline: Option<i64>) -> PyResult<()> {
        self.0.quota.feedback(kind, now, deadline).map_err(error)
    }
    #[pyo3(signature=(usage,op,symbol,ms))]
    fn request_operation(
        &mut self,
        usage: &PyUsage,
        op: String,
        symbol: Option<String>,
        ms: i64,
    ) -> Ticket {
        self.0.quota.request(&usage.0, op, symbol, ms)
    }
    fn release_operation(&mut self, ticket: Ticket, ms: i64) -> Option<u64> {
        self.0.quota.release(ticket, ms)
    }
    fn next_operation(&self, ms: i64) -> Option<u64> {
        self.0.quota.next(ms)
    }
    #[pyo3(signature=(usage,ticket,ms,source,remaining))]
    fn resume_operation(
        &mut self,
        mut usage: PyRefMut<'_, PyUsage>,
        ticket: Ticket,
        ms: i64,
        source: &str,
        remaining: Option<f64>,
    ) -> PyResult<(Option<Receipt>, Option<f64>)> {
        let w = usage.0.window(ms).map_err(error)?;
        self.0
            .quota
            .resume(&mut usage.0, ticket, &w, source, remaining)
            .map_err(|e| pyo3::exceptions::PyTimeoutError::new_err(e))
    }
    #[pyo3(signature=(run,now,control=None))]
    fn advance(
        &mut self,
        run: &str,
        now: f64,
        mut control: Option<(PyRefMut<'_, PyUsage>, i64, String)>,
    ) -> PyResult<Advance> {
        let context = control
            .as_mut()
            .map(|(usage, ms, source)| (&mut usage.0, *ms, source.as_str()));
        let batch = self.0.advance(run, now, context).map_err(error)?;
        let commands = batch.commands.into_iter().map(PyCommand).collect();
        let notices = batch
            .completed
            .into_iter()
            .map(|n| {
                (
                    n.ticket,
                    n.status,
                    n.handle,
                    n.error
                        .map(|f| (f.code, f.message, f.blocked, f.retry_after)),
                    n.trade,
                )
            })
            .collect();
        let (wake, denied) = control
            .map(|(mut usage, ms, _)| (self.0.quota.next(ms), std::mem::take(&mut usage.0.denied)))
            .unwrap_or_default();
        Ok((commands, notices, batch.wake, batch.finished, wake, denied))
    }
    fn respond(
        &mut self,
        run: &str,
        cmd: &PyCommand,
        reply: Answer,
        now: f64,
    ) -> PyResult<engine::Projection> {
        self.0
            .respond(run, &cmd.0, answer(reply), now)
            .map_err(error)
    }
    fn strategy_finished(&mut self, run: &str, leg: u64, issue: Option<ErrorRow>) -> PyResult<()> {
        self.0
            .strategy_finished(run, leg, issue.map(failure))
            .map_err(error)
    }
    fn stop_engine(&mut self, run: &str, cancel: bool) -> PyResult<()> {
        self.0.stop_engine(run, cancel).map_err(error)
    }
    fn command_deadline(&self, run: &str, cmd: &PyCommand) -> PyResult<Option<f64>> {
        self.0.command_deadline(run, &cmd.0).map_err(error)
    }
    #[pyo3(signature = (run,leg,ticket,now,cancel=None))]
    fn check_command(
        &self,
        run: &str,
        leg: u64,
        ticket: u64,
        now: f64,
        cancel: Option<(String, String)>,
    ) -> PyResult<bool> {
        self.0
            .check_command(run, leg, ticket, now, cancel.as_ref(), None)
            .map_err(|e| LedgerCommandError::new_err((e.message, e.code, e.retry_after)))
    }
    fn engine_deadline(&self, run: &str) -> PyResult<Option<f64>> {
        self.0.engine_deadline(run).map_err(error)
    }
    fn engine_results(&self, run: &str) -> PyResult<engine::Summary> {
        self.0.engine_results(run).map_err(error)
    }
    fn strategy_position(&self, run: &str, leg: u64) -> PyResult<engine::PositionView> {
        self.0.strategy_position(run, leg).map_err(error)
    }
    fn strategy_volume(
        &mut self,
        run: &str,
        leg: u64,
        volume: Option<f64>,
        cumulative_at: Option<i64>,
    ) -> PyResult<Option<f64>> {
        self.0
            .strategy_volume(run, leg, volume, cumulative_at)
            .map_err(error)
    }
    fn strategy_orders(&self, run: &str, leg: u64) -> PyResult<Vec<u64>> {
        self.0.strategy_orders(run, leg).map_err(error)
    }
    fn strategy_trades(&self, run: &str, leg: u64, handle: Option<u64>) -> PyResult<Vec<TradeRow>> {
        self.0.strategy_trades(run, leg, handle).map_err(error)
    }
    fn strategy_order(&self, run: &str, leg: u64, handle: u64) -> PyResult<engine::OrderView> {
        self.0.strategy_order(run, leg, handle).map_err(error)
    }
    fn watch(
        &mut self,
        run: &str,
        leg: u64,
        kind: &str,
        index: u64,
        deadline: Option<f64>,
        ready: bool,
    ) -> PyResult<u64> {
        self.0
            .watch(run, leg, condition(kind, index, ready)?, deadline)
            .map_err(error)
    }
    fn withdraw(&mut self, run: &str, leg: u64, ticket: u64) {
        self.0.withdraw(run, leg, ticket)
    }
    fn market_event(&mut self, run: &str, leg: u64, trade: bool, volume: Option<f64>) -> bool {
        self.0.market_event(run, leg, trade, volume)
    }
    fn request(
        &mut self,
        run: &str,
        leg: u64,
        kind: &str,
        handle: u64,
        q: Request,
        deadline: Option<f64>,
    ) -> PyResult<u64> {
        self.0
            .request(run, leg, intent(kind, handle, q)?, deadline)
            .map_err(error)
    }
    fn request_exercise(
        &mut self,
        run: &str,
        leg: u64,
        request: (String, u64, bool, f64),
        deadline: f64,
    ) -> PyResult<u64> {
        let (action, qty, check, interval) = request;
        self.0
            .request(
                run,
                leg,
                Intent::Exercise(action, qty, check, interval),
                Some(deadline),
            )
            .map_err(error)
    }
    #[staticmethod]
    fn linear_order(
        volume: f64,
        step: f64,
        buy: bool,
        closing: bool,
    ) -> PyResult<(f64, &'static str)> {
        Ok((
            axile_accounting::sizing::quantize(volume, step).map_err(error)?,
            engine::position_side(buy, closing),
        ))
    }
    fn clear_targets(&self, include_frozen: bool) -> PyResult<(Positions, Positions)> {
        self.0.clear_targets(include_frozen).map_err(error)
    }
    fn wallet_trade(
        &mut self,
        row: TradeRow,
        buy: bool,
        side: Option<bool>,
        time: i64,
        asset: String,
    ) -> PyResult<bool> {
        self.0
            .wallet_trade(row, buy, side, time, asset)
            .map_err(error)
    }
    fn missing_orders(&self) -> Vec<(&str, &str)> {
        self.0.missing_orders()
    }
    fn needs_fills(&self, totals: &PyTurnover) -> bool {
        self.0.needs_fills(&totals.0)
    }
    #[pyo3(signature = (message=None, started=None))]
    fn disconnect(&mut self, message: Option<String>, started: Option<String>) {
        self.0.disconnect(message, started)
    }
    #[getter]
    fn execution(&self) -> Option<&str> {
        self.0.execution()
    }
    fn prepare_execution(&mut self, id: &str) -> PyResult<()> {
        self.0.prepare_execution(id).map_err(error)
    }
    fn end_execution(&mut self) {
        self.0.end_execution();
    }
    #[getter]
    fn interruption(&self) -> Option<&str> {
        self.0.interruption()
    }
    fn begin_send(&mut self, symbol: String, reservation: Option<u64>) -> PyResult<Option<String>> {
        self.0.begin_send(symbol, reservation).map_err(error)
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
        session: (Option<String>, Option<u64>),
        rows: Vec<SnapshotRow>,
        confirmed: Option<Vec<FillInput>>,
        ctp: Option<PyCtpSnapshot<'_>>,
    ) -> PyResult<bool> {
        let totals;
        let market = if let Some((turnover, day, quotes, limit)) = ctp {
            totals = turnover;
            Some((totals.as_ref().map(|t| &t.0), day, quotes, limit))
        } else {
            None
        };
        self.0
            .install_assets(basis, degraded, session, rows, confirmed, market)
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
    fn terminal_order(&self, key: Key) -> PyResult<Option<OrderRow>> {
        self.0.terminal_order(key).map_err(error)
    }
    fn pending(&self, symbol: Option<&str>) -> Vec<OrderRow> {
        self.0.pending(symbol)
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
        sampled: String,
    ) -> PyResult<(bool, Vec<usize>)> {
        self.0
            .reconcile_orders(rows, watermark, drop_missing, symbol, sampled)
            .map_err(error)
    }
    #[pyo3(signature = (row, closing, queried, sampled, watermark=None))]
    fn report(
        &mut self,
        row: OrderRow,
        closing: Option<bool>,
        queried: bool,
        sampled: String,
        watermark: Option<u64>,
    ) -> PyResult<(bool, bool)> {
        self.0
            .accept_report(row, closing, queried, false, watermark, sampled)
            .map_err(error)
    }
    fn remember_metadata(&mut self, key: Key, data: String) {
        self.0.remember_metadata(key, data)
    }
    fn metadata(&self, id: String, symbol: Option<String>) -> Option<String> {
        self.0.metadata(id, symbol)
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
    fn order_trades(&self, key: Key) -> Vec<TradeRow> {
        self.0.order_trades(key)
    }
    fn record_failure(&mut self, failure: Failure) {
        self.0.record_failure(failure)
    }
    fn mark_query(&mut self, symbol: String, query: Query) {
        self.0.mark_query(symbol, query)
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
    fn submit(&mut self, key: Key, volume: f64) -> bool {
        self.0.submit(key, volume)
    }
    fn not_sent(&mut self, key: Key) {
        self.0.not_sent(key)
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
    fn net(&self, symbol: &str) -> PyResult<f64> {
        self.0.net(symbol).map_err(error)
    }
    fn single_close_offset(
        &self,
        symbol: &str,
        sell: bool,
        volume: f64,
        policy: (String, HashMap<String, String>, String),
    ) -> PyResult<&'static str> {
        let (exchange, overrides, fallback) = policy;
        let rules = crate::futures_close::policy(symbol, &exchange, &overrides, fallback);
        axile_accounting::futures::single_offset(&self.0, symbol, sell, volume, &rules)
            .map_err(PyValueError::new_err)
    }
    fn begin_recovery(&mut self, positions: Positions) {
        self.0.recovery.begin(positions)
    }
    fn recover_orders(
        &mut self,
        symbol: String,
        review: &mut PyReview,
    ) -> PyResult<(Option<f64>, Positions)> {
        self.0.recover_orders(symbol, &mut review.0).map_err(error)
    }
    fn has_pending_positions(&self) -> bool {
        self.0.recovery.has_pending()
    }
    // A portfolio preview is one read of the resident ledger. It cannot start or alter a plan.
    fn preview_weights(&self, inputs: Vec<(String, f64, Specification)>) -> PyResult<Vec<Size>> {
        inputs
            .into_iter()
            .map(|(symbol, weight, spec)| self.0.size_target(&symbol, weight, &spec).map_err(error))
            .collect()
    }
    fn unchanged(&self, symbol: &str, weight: f64, spec: Specification) -> PyResult<bool> {
        self.0.unchanged(symbol, weight, &spec).map_err(error)
    }
    fn begin_cancel(&mut self) -> Vec<Key> {
        self.0.begin_cancel()
    }
    fn cancel_deltas(&mut self) -> HashMap<Key, f64> {
        self.0.cancel_deltas()
    }
    fn sending(&mut self, symbol: &str, token: u64) -> PyResult<()> {
        self.0.sending(symbol, token).map_err(command_error)
    }
    fn gm_order_id(
        &mut self,
        symbol: String,
        client: String,
        exchange: String,
    ) -> PyResult<String> {
        self.0.gm_order_id(symbol, client, exchange).map_err(error)
    }
    fn check_sell(&self, symbol: &str, qty: f64, broker: Option<f64>) -> PyResult<()> {
        self.0.check_sell(symbol, qty, broker).map_err(error)
    }
    fn fail_send(&mut self, symbol: &str, token: u64, rejected: bool) -> PyResult<bool> {
        self.0.fail_send(symbol, token, rejected).map_err(error)
    }
    fn submitted(
        &mut self,
        symbol: &str,
        token: Option<u64>,
        row: OrderRow,
        sampled: String,
    ) -> PyResult<()> {
        self.0
            .submitted(symbol, token, row, sampled)
            .map_err(command_error)
    }
    fn ctp_order_fields(&self, key: Key) -> PyResult<Option<HashMap<String, String>>> {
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
    fn ctp_hold(
        &mut self,
        key: axile_accounting::session::FillKey,
        order: Identity,
        payload: Py<PyAny>,
    ) {
        self.0.channels.hold(key, order, Box::new(payload));
    }
    fn ctp_ready_trades(&self, py: Python<'_>, day: &str) -> Vec<(Py<PyAny>, String)> {
        self.0
            .channels
            .ready_trades(day)
            .map(|(v, id)| {
                (
                    v.downcast_ref::<Py<PyAny>>().unwrap().clone_ref(py),
                    id.clone(),
                )
            })
            .collect()
    }
    fn claim_terminal(
        &mut self,
        key: Key,
        filled: f64,
    ) -> Option<(Option<String>, Option<String>)> {
        self.0.session.claim_terminal(key, filled)
    }
    fn finish_terminal(&mut self, key: Key, execution: Option<String>, filled: f64, written: bool) {
        self.0
            .session
            .execution
            .finish_terminal(key, execution, filled, written);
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
        wallet: WalletSnapshot,
        funds: WalletFunds,
        details: Vec<WalletDetail>,
        revision: u64,
        scope: (Option<String>, bool),
    ) -> PyResult<Option<AssetView<'_>>> {
        self.0
            .wallet_snapshot(wallet, funds, details, revision, scope)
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
        self.0.idle()
    }
    fn finish(&mut self, id: String, filled: f64, volume: f64, written: bool) -> bool {
        self.0.finish(id, filled, volume, written)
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
    fn accept(&mut self, row: Evidence) {
        self.0.accept(row);
    }
    fn accept_terminal(&mut self, book: &PyLedger, key: Key) -> Option<f64> {
        self.0.accept_terminal(&book.0, key)
    }
}

use axile_accounting::channels::{FillInput, Price, TotalsInput, Turnover};
type PyCtpSnapshot<'a> = (
    Option<PyRef<'a, PyTurnover>>,
    String,
    HashMap<String, Price>,
    f64,
);
#[pyclass(name = "Turnover", module = "axile.server._native._simulation")]
pub(super) struct PyTurnover(Turnover);
#[pymethods]
impl PyTurnover {
    #[staticmethod]
    fn aggregate(rows: Vec<TotalsInput>) -> Option<Self> {
        Turnover::new(rows).map(Self)
    }
}

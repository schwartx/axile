//! 每个账户持有一份常驻账本。交易接口只交付回报，账户负责变更通知。
#[macro_use]
pub mod snapshot;
use super::{replay, Error, Result};
use axile_accounting::activity::OrderRow;
use axile_accounting::resident::Key;
use axile_accounting::{activity::TradeRow, assets::DEGRADED_SOURCES, resident::Resident};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Clone)]
pub struct Ledger {
    inner: Arc<State>,
}

struct State {
    residents: std::sync::OnceLock<std::sync::Weak<super::resident::Runtime>>,
    resident: Mutex<Resident>,
    sender: Mutex<Option<Arc<axile_storage::TradeSender>>>,
    replay: Mutex<Option<Arc<crate::runtime::replay::Binding>>>,
    cancelling: Mutex<std::collections::HashSet<Key>>,
}

pub struct TradeWriter(
    std::thread::JoinHandle<std::result::Result<(), axile_storage::error::AnalysisError>>,
);

impl Ledger {
    pub fn new(started: Option<String>) -> Self {
        Self {
            inner: Arc::new(State {
                residents: Default::default(),
                resident: Mutex::new(Resident::new(started)),
                sender: Default::default(),
                replay: Default::default(),
                cancelling: Default::default(),
            }),
        }
    }
    pub(super) fn attach_residents(&self, residents: std::sync::Weak<super::resident::Runtime>) {
        self.inner.residents.set(residents).unwrap();
    }

    fn residents(&self) -> Option<Arc<super::resident::Runtime>> {
        self.inner.residents.get()?.upgrade()
    }

    pub fn lock(&self) -> MutexGuard<'_, Resident> {
        self.inner.resident.lock().unwrap()
    }
    pub fn read<T>(&self, f: impl FnOnce(&Resident) -> T) -> T {
        f(&self.lock())
    }
    pub fn write<T>(&self, f: impl FnOnce(&mut Resident) -> T) -> T {
        f(&mut self.lock())
    }
    pub fn start_writer(&self, path: &str, id: i64) -> Result<TradeWriter> {
        let (send, worker) = axile_storage::start_trade_writer(path.into(), id, |account, _| {
            crate::runtime::trace::Operation::start(account, "ledger").run(|| {
                // @trace 写入成交失败，保留本批重试
                trace!()
            });
        })?;
        *self.inner.sender.lock().unwrap() = Some(send);
        Ok(TradeWriter(worker))
    }
    pub fn close_writer(&self, writer: TradeWriter) -> Result<()> {
        let result = {
            let mut book = self.lock();
            let result = self.publish_trades(&mut book);
            self.inner.sender.lock().unwrap().take();
            result
        };
        writer
            .0
            .join()
            .map_err(|_| Error::internal("账户成交写入线程异常退出"))??;
        result
    }
    // 在同一次账本更新内排队，跨日清账不能越过尚未交付的成交。写盘由接收端负责。
    pub fn publish_trades(&self, book: &mut Resident) -> Result<()> {
        if let Some(send) = self.inner.sender.lock().unwrap().as_ref() {
            let rows = book.take_account_trades();
            if !rows.is_empty() {
                send.send((rows, None))
                    .map_err(|_| Error::internal("账户成交接收端已退出"))?;
            }
        }
        Ok(())
    }
    pub fn trading_day(&self, day: String) -> Result<bool> {
        let mut book = self.lock();
        self.publish_trades(&mut book)?;
        let changed = book.trading_day(day);
        if changed {
            self.disconnect_residents();
        }
        Ok(changed)
    }
    pub fn trades(
        &self,
        rows: impl Iterator<Item = (TradeRow, Option<f64>)>,
        errors: &mut Vec<String>,
    ) -> Result<()> {
        let mut book = self.lock();
        for (row, unit) in rows {
            if let Err(error) = book.historical_trade(row, unit) {
                errors.push(Error::from(error).message);
            }
        }
        self.publish_trades(&mut book)
    }
    pub(crate) fn begin_cancel(&self, key: Key) -> bool {
        self.inner.cancelling.lock().unwrap().insert(key)
    }

    pub(crate) fn end_cancel(&self, key: &Key) {
        self.inner.cancelling.lock().unwrap().remove(key);
    }

    pub fn execution_orders(&self, id: &str) -> Vec<axile_accounting::activity::OrderRow> {
        let book = self.lock();
        if book.execution() == Some(id) {
            book.result_orders(None).0
        } else {
            Vec::new()
        }
    }
    pub fn disconnect(&self, message: Option<String>, stamp: String) {
        let mut book = self.lock();
        book.disconnect(message, Some(stamp));
        self.disconnect_residents();
        self.capture_invalidated(book);
    }

    pub(crate) fn expire_orders(&self) {
        let mut book = self.lock();
        book.expire_orders();
        self.capture_invalidated(book);
    }

    // Hold the book until all previous grants are revoked. Reconciliation
    // takes the same lock before it can publish a replacement snapshot.
    fn disconnect_residents(&self) {
        if let Some(runtime) = self.residents() {
            runtime.disconnect();
        }
    }

    fn invalidate_residents(&self) {
        if let Some(runtime) = self.residents() {
            runtime.invalidate();
        }
    }

    pub(super) fn invalidate_assets(&self, mut book: MutexGuard<'_, Resident>) {
        book.invalidate();
        self.invalidate_residents();
    }

    pub fn invalidate_orders(&self, reason: &str) {
        let mut book = self.lock();
        let version = book.order_version();
        book.invalidate_orders(reason.into());
        if version != book.order_version() {
            self.invalidate_residents();
            self.capture_invalidated(book);
        }
    }
    pub fn clear_targets(&self, include_frozen: bool) -> Result<(Value, Value)> {
        let (current, previous) = self.read(|book| book.clear_targets(include_frozen))?;
        Ok((json!(current), json!(previous)))
    }
    pub fn notification_assets(&self, current: &Value, snapshot: &Value) -> Result<Value> {
        let degraded = |assets: &Value| {
            assets["source"]
                .as_str()
                .is_some_and(|source| DEGRADED_SOURCES.contains(&source))
        };
        if degraded(current) && !snapshot["assets"].is_null() && !degraded(&snapshot["assets"]) {
            return Ok(snapshot["assets"].clone());
        }
        let mut assets = current.clone();
        if !degraded(current)
            && current["market_value"].is_null()
            && snapshot["unit_values"].is_object()
        {
            if let Some(positions) = assets.get_mut("positions").and_then(Value::as_array_mut) {
                for pos in positions.iter_mut().filter(|p| p["market_value"].is_null()) {
                    let price =
                        &snapshot["unit_values"][pos["symbol"].as_str().unwrap_or_default()];
                    if let (Some(unit), Some(size)) = (price.as_f64(), pos["volume"].as_f64()) {
                        pos["market_value"] = json!(size * unit);
                    }
                }
                let total: Option<f64> = positions.iter().map(|p| p["market_value"].as_f64()).sum();
                assets["market_value"] = json!(total);
            }
        }
        Ok(assets)
    }
}

#[derive(Clone)]
pub struct OrderData {
    pub row: OrderRow,
    pub execution_id: Option<String>,
}

impl From<OrderRow> for OrderData {
    fn from(row: OrderRow) -> Self {
        Self {
            row,
            execution_id: None,
        }
    }
}

pub(in crate::runtime) type Cursor = (
    (u64, u64, bool),
    replay::Cursor,
    Option<(Arc<super::resident::Runtime>, usize)>,
);

impl Ledger {
    // 从读取变更前状态到录制回报都持有同一份账本，防止另一条回报提前覆盖它。
    pub fn begin_report(&self) -> (MutexGuard<'_, Resident>, Cursor) {
        let mut book = self.lock();
        let pending = self.replay().map(|r| r.cursor(&book)).unwrap_or_default();
        let events = self
            .residents()
            .filter(|r| r.watching())
            .map(|r| (r, book.begin_events()));
        let before = (book.change_cursor(), pending, events);
        (book, before)
    }

    fn capture_invalidated(&self, book: MutexGuard<'_, Resident>) {
        if let Some(replay) = self.replay() {
            let keys: Vec<_> = book.session.active_keys().cloned().collect();
            // 不持有账本锁写录制队列。
            drop(book);
            replay.capture_invalidated(&keys);
        }
    }

    pub fn replay(&self) -> Option<Arc<replay::Binding>> {
        self.inner.replay.lock().unwrap().clone()
    }

    // 部分回报会在返回错误或拒绝快照前改变账本状态。只要开始合并，
    // 就必须在释放锁前交付已采纳的事实并撤销失效的授权。
    pub(super) fn apply_report<T>(
        &self,
        apply: impl FnOnce(&mut Resident, &mut replay::Cursor) -> Result<T>,
    ) -> Result<(T, bool)> {
        let (mut book, mut before) = self.begin_report();
        let result = apply(&mut book, &mut before.1);
        let changed = self.finish_report(book, before)?;
        Ok((result?, changed))
    }

    pub fn finish_report(
        &self,
        mut book: MutexGuard<'_, Resident>,
        before: Cursor,
    ) -> Result<bool> {
        if let Some(replay) = self.replay() {
            replay.capture_resolved(&book, before.1);
        }
        if let Some((runtime, since)) = before.2 {
            use super::resident::Event;
            let (orders, fills) = book.finish_events(since);
            // Use the same ledger verdict to revoke and resume. Publish the
            // withdrawal before the report and the new position after it.
            let mut positions = Vec::new();
            for symbol in runtime.symbols() {
                let position = book.reconciled_position(&symbol);
                if let Some(position) = position {
                    positions.push((symbol, position));
                } else {
                    runtime.publish(&symbol, Event::Position(None));
                }
            }
            for row in orders {
                let row = Arc::new(row);
                runtime.publish(&row.key.0, Event::Order(row.clone()));
            }
            for row in fills {
                let row = Arc::new(row);
                runtime.publish(&row.0 .0, Event::Fill(row.clone()));
            }
            for (symbol, position) in positions {
                runtime.publish(&symbol, Event::Position(Some(position)));
            }
        }
        let result = self.publish_trades(&mut book);
        let changed = book.change_cursor() != before.0;
        let resolved = book.take_resolved_traces();
        drop(book);
        super::trace::bind_resolved(resolved);
        result.map(|_| changed)
    }

    pub fn set_replay(&self, binding: Option<replay::Binding>) {
        let book = self.lock();
        if let Some(replay) = &binding {
            replay.seed(&book);
        }
        *self.inner.replay.lock().unwrap() = binding.map(Arc::new);
    }
}

//! 常驻账户。所有状态转换都在同一实例上完成。
use crate::activity::{Failure, Order, OrderRow, Query, TradeRow, LIMIT};
use crate::assets::{Basis, BasisRow, Detail, Header};
use crate::futures::{Quantities as FuturesQuantities, TargetPlan};
use crate::session::{self, Session};
use crate::{
    Account, AccountLedger, ConfirmedFill, Holding, Leg, Mark, Market, Offset, Snapshot, WalletKey,
    WalletRow,
};
#[derive(Debug)]
pub enum Error {
    Invalid(String),
    Runtime(String),
}
pub type LedgerResult<T> = Result<T, Error>;
pub fn invalid(s: impl Into<String>) -> Error {
    Error::Invalid(s.into())
}
pub fn runtime(s: impl Into<String>) -> Error {
    Error::Runtime(s.into())
}
pub struct Resident {
    pub account: Account,
    pub session: Session,
    pub recovery: crate::execution::Recovery,
    pub channels: crate::channels::Channels,
}

pub type Key = (String, String);
pub type AssetView<'a> = (Header, Vec<Detail>, Vec<PositionRow<'a>>);
pub type OrderView = (
    Vec<OrderRow>,
    Vec<OrderRow>,
    bool,
    Option<String>,
    u64,
    String,
);
pub type ActivityView = (
    Vec<OrderRow>,
    Vec<TradeRow>,
    Vec<Failure>,
    String,
    usize,
    bool,
    Option<Query>,
);
pub type PositionQuantities = (f64, f64, f64, f64, f64);

pub type SnapshotRow = (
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
pub type PositionRow<'a> = (
    &'a str,
    bool,
    f64,
    Option<f64>,
    Option<f64>,
    f64,
    Option<f64>,
    f64,
);
pub type QuoteRow = (Option<f64>, Option<f64>, bool, bool);

// 位置和金额分别打包，Python 只需将这两组数据映射到页面字段。
pub type Quantities = (f64, Option<f64>, Option<f64>, f64, f64);
pub type Amounts = (
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
);
pub type Marked<'a> = (&'a str, bool, Quantities, Amounts, bool, bool);
pub type Updates<'a> = (Option<f64>, Vec<(usize, Marked<'a>)>, bool, bool);

pub(crate) fn sign(long: bool) -> i8 {
    if long {
        1
    } else {
        -1
    }
}

fn snapshot(balance: f64, rows: Vec<SnapshotRow>) -> LedgerResult<AccountLedger> {
    let mut book = AccountLedger::new(balance, Vec::with_capacity(rows.len()));
    for row in rows {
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
        ): SnapshotRow = row;
        if !(qty > 0. && qty.is_finite() && today.is_none_or(|n| n >= 0. && n <= qty)) {
            return Err(invalid("合约持仓数量或今仓无效"));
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

fn quantities(leg: &Leg<Holding>) -> Quantities {
    let p = &leg.position;
    let frozen = leg.data.frozen_volume().max(0.);
    (
        p.qty,
        p.today,
        p.today.map(|n| p.qty - n),
        frozen,
        (p.qty - frozen).max(0.),
    )
}
pub(crate) fn marked(leg: &Leg<Holding>, mark: Mark) -> Marked<'_> {
    let p = &leg.position;
    (
        leg.symbol.as_str(),
        leg.sign > 0,
        quantities(leg),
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

impl Resident {
    pub fn new(started: Option<String>) -> Self {
        let mut session = Session::new(0, Some("账户委托尚未同步".into()));
        session.sampled = started.unwrap_or_default();
        session.activity.started.clone_from(&session.sampled);
        Self {
            account: Account::default(),
            session,
            recovery: Default::default(),
            channels: Default::default(),
        }
    }

    pub fn plan_target(&self, symbol: &str, target: f64, clear: bool) -> LedgerResult<TargetPlan> {
        self.account
            .futures(symbol, None)
            .and_then(|p| p.plan(target, clear))
            .map_err(|error| invalid(format!("{symbol}: {error}")))
    }

    pub fn futures_position(&self, symbol: &str) -> LedgerResult<FuturesQuantities> {
        self.account
            .futures(symbol, None)
            .and_then(|p| p.quantities(false))
            .map_err(|error| invalid(format!("{symbol}: {error}")))
    }

    pub fn validate_futures_order(
        &self,
        symbol: &str,
        sell: bool,
        volume: f64,
        close: bool,
        protect_today: bool,
    ) -> LedgerResult<()> {
        self.account
            .futures(symbol, None)
            .and_then(|p| p.validate_order(sell, volume, close, protect_today))
            .map_err(|error| invalid(format!("{symbol}: {error}")))
    }

    /// 整份 REST 快照带资金；用户流只替换变化行，不给可用资金补猜测值。
    /// 版本检查和写入在一次借用内完成，返回安装版本供后续缓存柜台明细时核对。

    pub(crate) fn sync_wallet(
        &mut self,
        balance: f64,
        rows: Vec<WalletRow>,
        cash: Option<(f64, f64)>,
        timestamp: Option<i64>,
        times: Option<std::collections::HashMap<WalletKey, i64>>,
        expected_revision: Option<u64>,
    ) -> LedgerResult<Option<u64>> {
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
            return Err(invalid("钱包观测无效"));
        }
        if let Some(cash) = cash {
            if !self
                .account
                .sync_wallet(cash, &rows, times.unwrap_or_default())
            {
                return Err(invalid("钱包快照早于已确认的成交"));
            }
        } else if !self.valid() {
            return Err(invalid("钱包尚未同步"));
        }
        let live = self.account.live.as_mut().unwrap();
        if !live.update_wallet(balance, rows, timestamp) {
            self.account.invalidate();
            return Err(invalid("钱包持仓推送早于已确认的持仓"));
        }
        self.account.revision += 1;
        Ok(Some(self.account.revision))
    }

    pub fn wallet_trade(
        &mut self,
        row: TradeRow,
        buy: bool,
        side: Option<bool>,
        time: i64,
        rate: f64,
        asset: String,
    ) -> LedgerResult<bool> {
        let key = (row.0 .0.clone(), row.1 .0.clone());
        let id = (row.0 .2.clone(), row.0 .3.trim().to_owned());
        let fill = (if buy { row.1 .2 } else { -row.1 .2 }, row.1 .3);

        let revision = self.account.revision;
        let delivered = self
            .account
            .wallet_trade(key.clone(), id, fill, side, time, rate, asset);
        if delivered && self.account.revision != revision {
            self.session.execution.external(key);
        }
        if delivered {
            self.observe_trade(row, false)?;
        }
        Ok(delivered)
    }

    pub fn defer(&mut self, total: f64) {
        self.account.defer(total);
    }

    pub fn missing_orders(&self) -> Vec<(&str, &str)> {
        self.account
            .missing_orders()
            .into_iter()
            .map(|(s, id)| (s.as_str(), id.as_str()))
            .collect()
    }

    pub fn needs_fills(&self, traded: f64) -> bool {
        self.account.needs_fills(traded)
    }

    pub fn sync(
        &mut self,
        cash: (f64, f64),
        rows: Vec<SnapshotRow>,
        traded: Option<f64>,
        confirmed: Option<Vec<ConfirmedFill>>,
    ) -> LedgerResult<bool> {
        let book = snapshot(cash.0, rows)?;
        let accepted = self.account.sync(book, cash.1, traded, confirmed);
        if accepted {
            let live = self.account.live.as_ref().unwrap();
            self.channels
                .stock_ticks
                .retain(|s, _| !live.indices(s).is_empty());
            self.channels
                .prices
                .retain(|s, _| !live.indices(s).is_empty());
        }
        Ok(accepted)
    }

    pub fn disconnect(&mut self, message: Option<String>, started: Option<String>) {
        self.account.disconnect();
        self.channels = Default::default();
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

    pub fn execution(&self) -> Option<&str> {
        self.session.execution.id.as_deref()
    }

    pub fn set_execution(&mut self, id: Option<String>) {
        self.session.execution = session::Execution {
            id,
            ..Default::default()
        };
        self.trim_terminal();
        self.session.fresh_at = None;
    }

    pub fn interruption(&self) -> Option<&str> {
        self.session.execution.interruption.as_deref()
    }

    pub(crate) fn register_submission(&mut self, key: Key) {
        let run = &mut self.session.execution;
        if run.id.is_some() {
            run.unclaimed.remove(&key);
            let phase = run.symbols.get(&key.0).map_or(0, |task| task.phase);
            run.owned.entry(key).or_insert(phase);
        }
    }

    pub fn owns_order(&self, key: Key) -> bool {
        self.session.execution.owned.contains_key(&key)
    }

    pub fn begin_send(&mut self, symbol: String) -> LedgerResult<Option<String>> {
        let Some(id) = self.session.execution.id.clone() else {
            return Ok(None);
        };
        self.require_run(Some(&id))?;
        *self.session.execution.sending.entry(symbol).or_default() += 1;
        Ok(Some(id))
    }

    pub fn end_send(&mut self, symbol: &str, execution: Option<&str>) -> bool {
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

    pub fn order_version(&self) -> u64 {
        self.session.version
    }

    pub fn complete(&self) -> bool {
        self.session.complete
    }

    pub fn error(&self) -> Option<&str> {
        self.session.error.as_deref()
    }

    pub fn set_error(&mut self, message: Option<String>) {
        self.session.error = message;
    }

    pub fn invalidate_orders(&mut self, message: String) {
        if !self.session.complete && self.session.error.as_ref() == Some(&message) {
            return;
        }
        self.account.invalidate();
        self.session.invalidate(message);
    }

    pub fn idle_version(&self) -> Option<u64> {
        self.session.idle().then_some(self.session.version)
    }

    pub fn require_execution(&self, execution: Option<&str>) -> LedgerResult<()> {
        if self.execution() != execution {
            return Err(runtime("账户执行已切换，禁止继续使用旧会话"));
        }
        self.require_run(execution)
    }

    pub fn check_submission(&self, symbol: &str) -> LedgerResult<()> {
        if self.recovery.unknown.contains(symbol) {
            return Err(runtime("上次发送结果未确认"));
        }
        if let Some(order) = self
            .session
            .execution
            .symbols
            .get(symbol)
            .and_then(|task| task.reservation)
        {
            self.validate_reservation(symbol, order)?;
        }
        self.require_run(None)?;
        if (self.execution().is_some() || self.session.basis.is_some())
            && !self.readable(Some(symbol))
        {
            return Err(runtime("账户持仓与成交尚未核清，已阻断本次下单"));
        }
        Ok(())
    }

    pub fn install_assets(
        &mut self,
        basis: BasisRow,
        degraded: bool,
        execution: Option<String>,
        revision: Option<u64>,
        rows: Option<Vec<SnapshotRow>>,
        confirmed: Option<Vec<crate::channels::FillInput>>,
    ) -> LedgerResult<bool> {
        if self.execution().is_some() {
            return Ok(false);
        }
        if revision.is_some_and(|r| r != self.account.revision) {
            return Err(runtime("账户快照已被新回报更新，请重新读取账户"));
        }
        if let Some(rows) = rows {
            let confirmed = confirmed
                .map(|rows| {
                    rows.into_iter()
                        .map(crate::channels::confirmed)
                        .collect::<LedgerResult<Vec<_>>>()
                })
                .transpose()?;
            if !self.sync((basis.0 .0, basis.0 .1), rows, None, confirmed)? {
                return Err(runtime("账户查询与委托或成交回报未对齐，请重新读取账户"));
            }
        }
        if !self.readable(None) {
            return Err(runtime("账户账本尚未核清，无法使用本次快照"));
        }
        self.session.basis = Some(Basis::new(self.account.revision, degraded, basis));
        if self.session.idle() && !degraded && !self.channels.blocked() {
            self.recovery.unknown.clear();
        }
        self.set_execution(execution);
        Ok(true)
    }

    pub fn basis_current(&self) -> bool {
        self.session
            .basis
            .as_ref()
            .is_some_and(|b| b.revision == self.account.revision)
    }

    pub fn has_basis(&self) -> bool {
        self.session.basis.is_some()
    }

    pub fn execution_position(
        &self,
        symbol: &str,
        execution: Option<&str>,
    ) -> LedgerResult<Option<PositionQuantities>> {
        if execution.is_none() {
            return Err(runtime("当前执行未绑定账户"));
        }
        self.require_run(execution)?;
        if self.session.basis.as_ref().is_none_or(|b| b.degraded) {
            return Ok(None);
        }
        self.position_quantities(symbol).map(Some)
    }

    pub fn read_assets(
        &self,
        symbol: Option<&str>,
        execution: Option<&str>,
    ) -> LedgerResult<AssetView<'_>> {
        self.require_run(execution)?;
        let unavailable = || runtime("账户持仓与成交尚未核清，禁止按旧快照执行");
        let basis = self.session.basis.as_ref().ok_or_else(unavailable)?;
        let mut header = basis.header();
        (header.0, header.1) = self.cash().ok_or_else(unavailable)?;
        if self.basis_current() {
            if !self.readable(symbol) {
                return Err(unavailable());
            }
            let rows = basis.details(symbol);
            if symbol.is_some() {
                header.2 = rows.iter().map(|r| r.4).sum();
            }
            return Ok((header, rows, Vec::new()));
        }
        let rows = self.positions(symbol).ok_or_else(unavailable)?;
        header.2 = rows.is_empty().then_some(0.);
        Ok((header, Vec::new(), rows))
    }

    pub fn refresh_cash(
        &mut self,
        revision: u64,
        cash: (f64, f64),
    ) -> LedgerResult<Option<AssetView<'_>>> {
        if revision != self.account.revision {
            return Ok(None);
        }
        self.require_run(None)?;
        if self.session.basis.is_none() || !self.readable(None) {
            return Err(runtime("账户持仓与成交尚未核清，禁止按旧快照执行"));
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
        self.read_assets(None, None).map(Some)
    }

    pub fn known_symbols(&self) -> LedgerResult<Vec<String>> {
        self.session.known_symbols()
    }

    pub fn terminal_order(&self, key: Key) -> Option<OrderRow> {
        self.session
            .get(&key)
            .filter(|o| o.terminal())
            .map(|o| o.row(&key))
    }

    pub fn pending(&self, symbol: Option<&str>, now: Option<f64>) -> Option<Vec<OrderRow>> {
        if now.is_some_and(|n| {
            !self
                .session
                .fresh_at
                .is_some_and(|t| (0.0..1.0).contains(&(n - t)))
        }) {
            return None;
        }
        Some(self.session.active(symbol, false))
    }

    pub fn order_snapshot(&self) -> LedgerResult<OrderView> {
        let mut active = self.session.active(None, true);
        let complete = self.session.complete
            && active
                .iter()
                .all(|r| matches!(r.1 .4.as_str(), "待成交" | "已报" | "部分成交"));
        let count = active.len();
        active.extend(self.session.resolved());
        self.session.activity.enrich(&mut active)?;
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

    pub fn expire_orders(&mut self) {
        self.session.fresh_at = None;
        self.session.version += 1;
        self.session.invalidated = self.session.version;
    }

    pub fn invalidated_version(&self) -> u64 {
        self.session.invalidated
    }

    #[allow(clippy::too_many_arguments)]
    pub fn reconcile_orders(
        &mut self,
        rows: Vec<OrderRow>,
        watermark: u64,
        drop_missing: bool,
        symbol: Option<&str>,
        started: Option<f64>,
        sampled: String,
    ) -> LedgerResult<(bool, Vec<usize>)> {
        if watermark < self.session.baseline.max(self.session.invalidated) {
            return Ok((false, Vec::new()));
        }
        let mut keys = std::collections::HashSet::new();
        let mut interrupted = false;
        let mut incoming = Vec::new();
        for (index, row) in rows.into_iter().enumerate().rev() {
            if symbol.is_none_or(|s| s == row.0 .0) && keys.insert(row.0.clone()) {
                incoming.push((index, row));
            }
        }
        let mut accepted = Vec::with_capacity(incoming.len());
        for (index, row) in incoming.into_iter().rev() {
            let (applied, interrupt) = self.accept_report(row, None, true, false, Some(watermark), sampled.clone())?;
            interrupted |= interrupt;
            if applied {
                accepted.push(index);
            }
        }
        self.finish_sync(keys, watermark, drop_missing, symbol, started);
        self.session.sampled = sampled;
        Ok((interrupted, accepted))
    }

    pub fn report(
        &mut self,
        row: OrderRow,
        closing: Option<bool>,
        queried: bool,
        submitted: bool,
        sampled: String,
    ) -> LedgerResult<(bool, bool)> {
        self.accept_report(row, closing, queried, submitted, None, sampled)
    }

    pub fn remember_metadata(&mut self, key: Key, data: String) {
        if self.session.metadata.get(&key) != Some(&data) {
            self.session.version += 1;
        }
        self.session.metadata.put(key, data, 4096);
    }

    pub fn metadata(&self, id: String, symbol: Option<String>) -> Option<String> {
        let rows = &self.session.metadata;
        if let Some(s) = &symbol {
            if let Some(value) = rows.get(&(s.clone(), id.clone())) {
                return Some(value.clone());
            }
        }
        let mut found = rows.iter().filter(|(key, _)| key.1 == id);
        let (key, data) = found.next()?;
        if found.next().is_some() || (symbol.is_some() && !key.0.is_empty()) {
            return None;
        }
        Some(data.clone())
    }

    pub fn activity_version(&self) -> u64 {
        self.session.activity.version
    }

    pub fn activity_symbols(&self) -> Vec<String> {
        self.session.activity.symbols()
    }

    pub fn observe_order(&mut self, row: OrderRow) -> LedgerResult<()> {
        let (key, fields, extra) = row;
        // 历史查询不允许覆盖柜台实时回报。
        if let Some(entity) = self.session.reference(&key) {
            self.session.activity.observe(key, entity);
            return Ok(());
        }
        let activity = &mut self.session.activity;
        let entity = activity.orders.get(&key).cloned().unwrap_or_default();
        {
            let mut old = entity.write();
            if (old.terminal() && !crate::activity::terminal(&fields.4)) || old.fields.5 > fields.5
            {
                return Ok(());
            }
            let next = Order::merge((old.revision > 0).then_some(&*old), fields, extra)?;
            old.update(next);
        }
        activity.observe(key, entity);
        Ok(())
    }

    pub fn observe_trade(&mut self, mut row: TradeRow, historical: bool) -> LedgerResult<()> {
        row.0 .3 = row.0 .3.trim().to_owned();
        let key = &row.0;
        let id = key.3.clone();
        let booked = self
            .account
            .trades
            .get(&(key.0.clone(), key.2.clone(), id))
            .filter(|t| {
                let trade = t.read();
                trade.fields.0 == row.1 .0 && trade.fields.2 == row.1 .2
                    && (!historical || trade.version == 0)
            })
            .cloned();
        if let Some(t) = &booked {
            let order_id = t.read().fields.0.clone();
            if let Some(o) = self.account.orders.get(&(key.0.clone(), order_id)) {
                let mut order = o.write();
                if let Some((k, _)) = order.fills.iter_mut().find(|(_, v)| v.same(t)) {
                    if k.1.is_empty() {
                        *k = key.clone();
                    }
                }
            }
        }
        self.session.activity.trade(row, historical, booked)
    }

    pub fn reconcile_trades(&self, rows: Vec<TradeRow>, key: Key, since: u64) -> Vec<TradeRow> {
        self.session.activity.reconcile(rows, key, since)
    }

    pub fn record_failure(&mut self, failure: Failure) {
        let a = &mut self.session.activity;
        if a.failures.get(&failure.0).is_none() {
            a.dropped |= a.failures.put(failure.0.clone(), failure, LIMIT);
        }
    }

    pub fn mark_query(&mut self, symbol: String, query: Query) {
        self.session.activity.queries.insert(symbol, query);
    }

    pub fn enrich_order(&self, mut row: OrderRow) -> LedgerResult<OrderRow> {
        self.session
            .activity
            .enrich(std::slice::from_mut(&mut row))?;
        Ok(row)
    }

    pub fn activity_snapshot(&self, symbol: Option<&str>) -> LedgerResult<ActivityView> {
        let a = &self.session.activity;
        let mut orders: Vec<_> = a
            .orders
            .iter()
            .filter(|(k, _)| symbol.is_none_or(|s| s == k.0))
            .map(|(k, o)| o.read().row(k))
            .collect();
        let failures = a
            .failures
            .iter()
            .filter(|(_, f)| symbol.is_none_or(|s| s == f.3))
            .map(|(_, f)| f.clone())
            .collect();
        a.enrich(&mut orders)?;
        Ok((
            orders,
            a.records(symbol),
            failures,
            a.started.clone(),
            LIMIT,
            a.dropped,
            a.queries.get(symbol.unwrap_or_default()).cloned(),
        ))
    }

    pub fn set_cash(&mut self, cash: (f64, f64)) -> LedgerResult<()> {
        if !cash.0.is_finite() || !cash.1.is_finite() {
            return Err(invalid("账户资金无效"));
        }
        let live = self
            .account
            .live
            .as_mut()
            .ok_or_else(|| invalid("账户持仓尚未初始化"))?;
        live.cash = cash;
        self.account.revision += 1;
        Ok(())
    }

    pub fn cash(&self) -> Option<(f64, f64)> {
        self.account.live.as_ref().map(|live| live.cash)
    }

    pub fn revision(&self) -> u64 {
        self.account.revision
    }

    pub fn invalidate(&mut self) {
        self.account.invalidate();
    }

    pub fn valid(&self) -> bool {
        self.account.valid()
    }

    pub fn settled(&self) -> bool {
        self.account.settled(None)
    }

    pub fn reconciling(&self) -> bool {
        self.account.reconciling()
    }

    pub fn order_ready(&self, key: Key) -> bool {
        self.account.order_ready(&key)
    }

    pub fn replacement(&self, key: Key) -> Option<(f64, f64)> {
        self.account.replacement(&key)
    }

    pub fn submit(&mut self, key: Key, volume: f64, parent: Option<(String, f64)>) -> bool {
        if !self.account.submit(key.clone(), volume, parent) {
            if let Some(order) = self
                .session
                .execution
                .symbols
                .get_mut(&key.0)
                .and_then(|s| s.reservation.as_mut())
            {
                order.sending = false;
            }
            return false;
        }
        self.register_submission(key);
        true
    }

    pub fn not_sent(&mut self, key: Key, parent: Option<String>) {
        self.session.execution.owned.remove(&key);
        self.account.not_sent(key, parent);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_trade(
        &mut self,
        row: TradeRow,
        side: Option<crate::channels::FillSide>,
        unit: Option<f64>,
        freeze_open: bool,
        require_close_split: bool,
    ) -> LedgerResult<(bool, bool)> {
        let key = (row.0 .0.clone(), row.1 .0.clone());
        let identity = (row.0 .2.clone(), row.0 .3.trim().to_owned());
        self.channels.release(&row.0 .1, &identity.0, &identity.1);
        let fill = (row.1 .2, row.1 .3);
        let side = side.and_then(|s| crate::channels::side(&identity.0, fill.0, s));

        if key.1.is_empty() || identity.1.is_empty() {
            self.account.invalidate();
            return Ok((false, false));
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
        if delivered {
            self.observe_trade(row, false)?;
        }
        Ok((delivered, interrupt))
    }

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

    pub fn symbols(&self) -> Vec<&str> {
        self.account
            .live
            .iter()
            .flat_map(|live| live.book().legs.iter().map(|leg| leg.symbol.as_str()))
            .collect()
    }

    pub fn readable(&self, symbol: Option<&str>) -> bool {
        self.account.readable(symbol)
    }

    /// 同一次借用读取净仓、多空与可平量，不要求股票或钱包提供今昨仓。
    pub fn position_quantities(&self, symbol: &str) -> LedgerResult<PositionQuantities> {
        let legs = self
            .account
            .readable_legs(Some(symbol))
            .ok_or_else(|| runtime(format!("{symbol}: 账户持仓与成交尚未核清")))?;
        let (mut long, mut short, mut free_long, mut free_short) = (0., 0., 0., 0.);
        for leg in legs {
            if leg.position.qty == 0. {
                continue;
            }
            let qty = leg.position.qty;
            let available = quantities(leg).4;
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

    pub fn held_symbols(&self) -> LedgerResult<std::collections::HashSet<String>> {
        Ok(self
            .account
            .readable_legs(None)
            .ok_or_else(|| runtime("持仓尚未核清"))?
            .filter(|leg| leg.position.qty > 0.)
            .map(|leg| leg.symbol.clone())
            .collect())
    }
    pub fn positions(&self, symbol: Option<&str>) -> Option<Vec<PositionRow<'_>>> {
        Some(
            self.account
                .readable_legs(symbol)?
                .filter(|leg| leg.position.qty > 0.)
                .map(|leg| {
                    let (volume, today, yesterday, frozen, available) = quantities(leg);
                    (
                        leg.symbol.as_str(),
                        leg.sign > 0,
                        volume,
                        today,
                        leg.position.cost(leg.data.unit),
                        frozen,
                        yesterday,
                        available,
                    )
                })
                .collect(),
        )
    }

    pub fn mark_updates(
        &mut self,
        quotes: std::collections::HashMap<String, QuoteRow>,
    ) -> LedgerResult<Updates<'_>> {
        let live = self
            .account
            .live
            .as_mut()
            .ok_or_else(|| invalid("账户持仓尚未初始化"))?;
        let mut rows = Vec::with_capacity(quotes.len());
        for (symbol, row) in quotes {
            let (price, unit, closed, valid): QuoteRow = row;
            live.update(
                &symbol,
                Market {
                    price,
                    unit,
                    closed,
                    valid,
                },
            );
        }
        let (equity, expired, projected) =
            live.mark(|index, leg, mark| rows.push((index, marked(leg, mark))));
        Ok((equity, rows, expired, projected))
    }
}

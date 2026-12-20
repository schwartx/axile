//! 常驻账户。所有状态转换都在同一实例上完成。
use crate::activity::{Failure, Order, OrderRow, Query, TradeRow, LIMIT};
use crate::assets::{Basis, BasisRow, Detail, Header};
use crate::futures::TargetPlan;
use crate::session::{self, OrderMetadata, Session};
use crate::{
    Account, AccountLedger, Holding, Leg, Mark, Market, Offset, Snapshot, WalletKey, WalletRow,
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
    pub quota: crate::control::Quota,
    pub controls: std::collections::BTreeMap<String, crate::control::ControlSession>,
    pub account: Account,
    pub session: Session,
    pub unknown: std::collections::HashSet<String>,
    pub(crate) serial: u64,
    trading_day: String,
    pub channels: crate::channels::Channels,
}

pub type Key = (String, String);

pub enum TradeTerms {
    Instrument {
        unit: Option<f64>,
        cash_stock: bool,
        require_close_split: bool,
    },
    Wallet(String),
}
pub type AssetView<'a> = (Header, Vec<Detail>, Vec<PositionRow<'a>>);
pub type ActiveOrder = (OrderRow, Option<String>);
pub type ClosedSession<O = ActiveOrder> = (&'static str, Option<&'static str>, Vec<O>);
pub type OrderView<A = ActiveOrder, R = OrderRow> =
    (Vec<A>, Vec<R>, bool, Option<String>, u64, String);
pub type ActivityView<O = OrderRow, T = TradeRow> = (
    Vec<O>,
    Vec<T>,
    Vec<Failure>,
    String,
    usize,
    bool,
    Option<Query>,
);
pub type PositionQuantities = (f64, f64, f64, f64, f64);

pub type SnapshotRow = (
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    bool,
);
pub type CtpSnapshot<'a> = (Option<&'a crate::channels::Turnover>, &'a str, f64);
pub type PositionRow<'a> = (
    &'a str,
    bool,
    f64,
    Option<f64>,
    Option<f64>,
    f64,
    Option<f64>,
    f64,
    Option<f64>,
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

fn snapshot(basis: &BasisRow) -> LedgerResult<AccountLedger> {
    let mut book = AccountLedger::new(basis.0 .0, Vec::with_capacity(basis.1.len()));
    for detail in &basis.1 {
        let (ref symbol, long, qty, available, _, _, _, price, ..) = *detail;
        let (today, cost, previous_settlement, profit, unit, expired) = detail.9 .0;
        if qty == 0. {
            continue;
        }
        let frozen = qty - available;
        if !(qty > 0. && qty.is_finite() && today.is_none_or(|n| n >= 0. && n <= qty)) {
            return Err(invalid("合约持仓数量或今仓无效"));
        }
        book.restore(
            symbol.clone(),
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

pub(crate) fn quantities(leg: &Leg<Holding>) -> Quantities {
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
            quota: Default::default(),
            controls: Default::default(),
            account: Account::default(),
            session,
            unknown: Default::default(),
            serial: 0,
            trading_day: String::new(),
            channels: Default::default(),
        }
    }

    pub fn plan_target(&self, symbol: &str, target: f64, clear: bool) -> LedgerResult<TargetPlan> {
        self.account
            .futures(symbol, None)
            .and_then(|p| p.plan(target, clear))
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
    pub(crate) fn sync_wallet(
        &mut self,
        balance: f64,
        rows: Vec<WalletRow>,
        snapshot: Option<((f64, f64), std::collections::HashMap<WalletKey, i64>)>,
        update: Option<(i64, bool)>,
    ) -> LedgerResult<()> {
        if !balance.is_finite()
            || snapshot
                .as_ref()
                .is_some_and(|((total, available), _)| !total.is_finite() || !available.is_finite())
            || rows.iter().any(|(_, side, amount, price, _)| {
                !amount.is_finite()
                    || (*amount != 0. && side.is_some_and(|long| long != (*amount > 0.)))
                    || (*amount != 0. && price.is_some_and(|v| !v.is_finite() || v <= 0.))
            })
        {
            return Err(invalid("钱包观测无效"));
        }
        if let Some((cash, times)) = snapshot {
            if !self.account.sync_wallet(cash, &rows, times) {
                return Err(invalid("钱包快照早于已确认的成交"));
            }
        }
        let live = self.account.live.as_mut().unwrap();
        live.update_wallet(balance, rows, update);
        self.account.revision += 1;
        Ok(())
    }

    // 无法计量的原始回报仅供审计，不占用成交编号。后续完整逐笔仍须记账。
    fn check_trade(&mut self, row: &mut TradeRow) -> LedgerResult<Option<bool>> {
        row.0 .3 = row.0 .3.trim().to_owned();
        if row.0 .0.is_empty() || row.1 .0.is_empty() || row.0 .3.is_empty() {
            self.account.invalidate();
            return Ok(Some(false));
        }
        if !crate::activity::valid_fill(&row.1) {
            let changed = !self.account.trades.contains_key(&row.0)
                && self.session.activity.trade(row.clone(), false, None);
            if changed || !self.account.invalid {
                self.account.invalidate();
            }
            return Ok(Some(changed));
        }
        Ok(None)
    }

    fn wallet_trade(&mut self, key: &Key, row: &TradeRow, asset: String) -> bool {
        let direction = row.2.direction.as_str();
        let position = row.2.position_side.as_str();
        if !matches!(direction, crate::activity::BUY | crate::activity::SELL)
            || !matches!(position, "LONG" | "SHORT" | "BOTH")
            || !row.0 .3.bytes().all(|b| b.is_ascii_digit())
            || row.2.timestamp.is_none_or(|t| t == 0)
        {
            self.account.invalidate();
            return false;
        }
        let buy = direction == crate::activity::BUY;
        let side = (position != "BOTH").then_some(position == "LONG");
        self.account
            .wallet_trade(key.clone(), row, buy, side, row.2.timestamp.unwrap(), asset)
    }

    pub fn change_cursor(&self) -> (u64, u64, bool) {
        (
            self.order_snapshot_version(),
            self.account.revision,
            self.interruption().is_some(),
        )
    }

    pub fn changed_since(&self, before: (u64, u64, bool)) -> Option<bool> {
        let after = self.change_cursor();
        (after != before).then_some(after.2 && !before.2)
    }

    pub fn missing_orders(&self) -> Vec<(&str, &str)> {
        self.account
            .missing_orders()
            .into_iter()
            .map(|(s, id)| (s.as_str(), id.as_str()))
            .collect()
    }

    pub fn needs_fills(&self, totals: &crate::channels::Turnover) -> bool {
        !self.session.pending_fills.is_empty() || self.account.needs_fills(totals.volume)
    }

    pub fn trading_day(&mut self, day: String) {
        if !self.trading_day.is_empty() && self.trading_day != day {
            self.disconnect(Some("交易日切换，等待账户同步".into()), None);
            self.account.reset_day();
            let mut next = Session::new(self.session.version + 1, self.session.error.take());
            next.activity.version = self.session.activity.version + 1;
            next.execution = std::mem::take(&mut self.session.execution);
            self.session = next;
        }
        self.trading_day = day;
    }

    pub fn disconnect(&mut self, message: Option<String>, started: Option<String>) {
        self.release_queued();
        self.quota.interrupt();
        for session in self.controls.values_mut() {
            session.interrupt();
        }
        self.account.invalidate();
        if self.execution().is_some() {
            self.session.execution.interruption = Some("账户连接中断".into());
        }
        self.session.invalidate(message.unwrap_or_default());
        self.session.basis = None;
        self.session.sampled = started.unwrap_or_default();
        self.session.activity.version += 1;
        self.channels = Default::default();
    }

    pub fn execution(&self) -> Option<&str> {
        self.session.execution.id.as_deref()
    }

    /// A portfolio can finish just before its caller aborts. Only a new execution,
    /// never an intervening read or another request for the same run, retires it.
    pub fn prepare_execution(&mut self, id: &str) -> LedgerResult<()> {
        let run = &self.session.execution;
        if run.id.as_deref().is_some_and(|owner| owner != id) {
            if run.driver.is_some() || !run.sending.is_empty() || !run.owned.is_empty() {
                return Err(runtime("上一轮账户执行尚未结束"));
            }
            self.end_execution();
        }
        Ok(())
    }

    pub fn end_execution(&mut self) {
        self.set_execution(None);
    }

    fn set_execution(&mut self, id: Option<String>) {
        self.release_queued();
        self.session.execution = session::Execution {
            id,
            ..Default::default()
        };
        self.trim_terminal();
    }

    pub fn interruption(&self) -> Option<&str> {
        self.session.execution.interruption.as_deref()
    }

    pub(crate) fn register_submission(&mut self, key: Key) {
        let run = &mut self.session.execution;
        if run.id.is_some() {
            run.unclaimed.remove(&key);
            let seq = run
                .symbols
                .get(&key.0)
                .and_then(|s| s.reservation)
                .map_or(run.owned.len() as u64, |r| r.token);
            let (leg, handle, parent) = run
                .driver
                .as_ref()
                .and_then(|d| d.submission(&key.0))
                .unwrap_or_default();
            run.owned.entry(key).or_insert(session::Ownership {
                seq,
                leg,
                handle,
                parent: parent.map(|p| p.0),
            });
        }
    }

    pub fn begin_send(
        &mut self,
        symbol: String,
        reservation: Option<u64>,
    ) -> LedgerResult<Option<String>> {
        let Some(id) = self.session.execution.id.clone() else {
            return Ok(None);
        };
        self.require_run(Some(&id))?;
        if let Some(d) = self.session.execution.driver.as_ref() {
            if d.submission(&symbol).is_none()
                || !self.session.execution.symbols[&symbol]
                    .reservation
                    .is_some_and(|r| Some(r.token) == reservation)
            {
                return Err(runtime("账户执行期间只允许当前执行命令下单"));
            }
        }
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

    pub fn idle_version(&self, reconciling: bool) -> Option<(u64, u64)> {
        (!self.blocked() && self.session.idle() && (reconciling || self.settled()))
            .then_some((self.revision(), self.session.version))
    }

    pub fn initial_execution(
        &self,
        expected: Option<&str>,
        portfolio: bool,
    ) -> LedgerResult<Option<&str>> {
        if portfolio && (self.execution().is_none() || expected != self.execution()) {
            return Err(runtime("资金链账户会话已丢失，请重新运行资金链"));
        }
        if self.execution().is_some() {
            self.require_run(expected)?;
        }
        Ok(self.execution())
    }

    pub fn execution_revision(&mut self, execution: Option<&str>) -> LedgerResult<u64> {
        if execution.is_none() || self.execution() != execution || !self.valid() {
            return Err(runtime("本轮持仓账本不可用，请重新执行"));
        }
        self.require_run(execution)?;
        if self.blocked() {
            self.invalidate();
            return Err(runtime(
                "本轮委托或成交身份未核清，已停止执行并要求重新核对",
            ));
        }
        Ok(self.revision())
    }

    pub fn require_order_session(&self, expected: Option<&str>, bound: bool) -> LedgerResult<()> {
        if bound || self.execution().is_some() {
            self.require_run(expected)?;
            if !self.valid() {
                return Err(runtime("本轮持仓账本失效，禁止新单"));
            }
        }
        if self.blocked() {
            return Err(invalid("存在未归属成交或歧义订单关联，禁止新单"));
        }
        Ok(())
    }

    pub fn require_execution(&self, execution: Option<&str>) -> LedgerResult<()> {
        if self.execution() != execution {
            return Err(runtime("账户执行已切换，禁止继续使用旧会话"));
        }
        self.require_run(execution)
    }

    pub fn check_submission(&self, symbol: &str) -> LedgerResult<()> {
        if self.unknown.contains(symbol) {
            return Err(runtime("上次发送结果未确认"));
        }
        self.require_run(None)?;
        let aligned = if self.execution().is_some() || self.session.basis.is_some() {
            self.readable(Some(symbol))
        } else {
            self.account.settled(Some(symbol))
        };
        if !self.session.execution.cancelling.is_empty()
            || !aligned
            || self.blocked()
            || self
                .session
                .basis
                .as_ref()
                .is_some_and(|basis| basis.degraded)
        {
            return Err(runtime("账户持仓与成交尚未核清，已阻断本次下单"));
        }
        Ok(())
    }

    pub fn install_assets(
        &mut self,
        mut basis: BasisRow,
        (execution, revision): (Option<String>, Option<u64>),
        fills: Option<Vec<TradeRow>>,
        ctp: Option<CtpSnapshot<'_>>,
    ) -> LedgerResult<bool> {
        if self.execution().is_some() {
            return Ok(false);
        }
        if revision.is_some_and(|r| r != self.account.revision) {
            return Ok(false);
        }
        let market = ctp.map(|(_, day, limit)| {
            let observed = if basis.0 .6 .2.is_empty() {
                day.to_owned()
            } else {
                basis.0 .6 .2.clone()
            };
            (
                observed,
                crate::valuation::ctp_prices(&mut basis.1, day),
                limit,
            )
        });
        let book = snapshot(&basis)?;
        let totals = ctp.as_ref().and_then(|(totals, ..)| *totals);
        let mut fills = fills;
        if self.session.identity_conflict
            || (fills.is_none() && !self.session.pending_fills.is_empty())
        {
            return Ok(false);
        }
        let Some(ids) = self.align_fills(fills.as_deref_mut().unwrap_or_default()) else {
            return Ok(false);
        };
        let confirmed = match (totals, fills) {
            (Some(t), Some(rows)) => match t.match_trades(rows) {
                Some(fills) => Some(fills),
                None => {
                    self.account.defer(t.volume);
                    return Ok(false);
                }
            },
            (None, Some(rows)) => Some(
                rows.into_iter()
                    .map(|row| crate::channels::confirmed(row, basis.0 .6 .1 == "gm"))
                    .collect::<LedgerResult<Vec<_>>>()?,
            ),
            (_, None) => None,
        };
        if !self.account.sync(
            book,
            basis.0 .1,
            totals.map(|t| t.volume),
            confirmed,
            &mut self.session.activity,
        ) {
            return Ok(false);
        }
        // 已由校准覆盖的实时成交只补交付，不能再改变持仓。
        self.session.order_ids.extend(ids);
        self.session.retry_pending = true;
        self.settle_trades()?;
        let live = self.account.live.as_ref().unwrap();
        self.channels
            .stock_ticks
            .retain(|s, _| !live.indices(s).is_empty());
        self.channels
            .prices
            .retain(|s, _| !live.indices(s).is_empty());
        if let Some((day, prices, limit)) = market {
            self.ctp_basis(day, prices, limit);
        }
        self.install_basis(basis, execution)
    }

    pub(crate) fn install_basis(
        &mut self,
        basis: BasisRow,
        execution: Option<String>,
    ) -> LedgerResult<bool> {
        if !self.readable(None) {
            return Err(runtime("账户账本尚未核清，无法使用本次快照"));
        }
        let basis = Basis::new(self.account.revision, basis);
        if self.session.idle() && !basis.degraded && !self.blocked() {
            self.unknown.clear();
        }
        self.session.basis = Some(basis);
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
        update: crate::assets::CashUpdate,
    ) -> LedgerResult<Option<AssetView<'_>>> {
        if revision != self.account.revision {
            return Ok(None);
        }
        self.require_run(None)?;
        if self.session.basis.is_none() || !self.readable(None) {
            return Err(runtime("账户持仓与成交尚未核清，禁止按旧快照执行"));
        }
        self.set_cash(cash)?;
        let basis = self.session.basis.as_mut().unwrap();
        basis.update_cash(update);
        if basis.revision == revision {
            basis.revision = self.account.revision;
        }
        self.read_assets(None, None).map(Some)
    }

    pub fn terminal_order(&self, key: Key) -> LedgerResult<Option<OrderRow>> {
        let Some(mut row) = self
            .session
            .get(&key)
            .filter(|o| o.terminal())
            .map(|o| o.row(&key))
        else {
            return Ok(None);
        };
        self.session
            .activity
            .enrich(std::slice::from_mut(&mut row), &self.account)?;
        Ok(Some(row))
    }

    pub fn pending(&self, symbol: Option<&str>) -> Vec<OrderRow> {
        self.session.active(symbol, false)
    }

    pub fn order_snapshot_version(&self) -> u64 {
        self.session.version + self.session.activity.version
    }

    fn with_execution(&self, rows: Vec<OrderRow>) -> Vec<ActiveOrder> {
        rows.into_iter()
            .map(|row| {
                let execution = self
                    .order_metadata(&row.0)
                    .and_then(|m| m.execution_id.clone());
                (row, execution)
            })
            .collect()
    }

    pub fn unsettled(&self) -> bool {
        !self.unknown.is_empty()
            || self.blocked()
            || !self.settled()
            || self.session.has_outstanding()
    }

    pub fn closed_session(&self) -> LedgerResult<ClosedSession> {
        let mut active = self.session.active(None, true);
        self.session.activity.enrich(&mut active, &self.account)?;
        let closed = crate::conclusion::CLOSED;
        let (code, issue) = if !self.unknown.is_empty() || self.blocked() {
            (
                "COMMON.ORDER.TERMINAL_UNCONFIRMED",
                Some("非交易时段，仍有未决委托"),
            )
        } else if !active.is_empty() {
            (closed, Some("非交易时段，仍有未决委托"))
        } else if !self.settled() {
            (
                "COMMON.POSITION.UNCONFIRMED",
                Some("非交易时段，仍有成交后的持仓待核对"),
            )
        } else {
            (closed, None)
        };
        Ok((code, issue, self.with_execution(active)))
    }

    pub fn order_snapshot(&self) -> LedgerResult<OrderView> {
        let mut active = self.session.active(None, true);
        let complete =
            self.session.complete && active.iter().all(|r| crate::activity::active(&r.1 .4));
        let count = active.len();
        active.extend(self.session.resolved());
        self.session.activity.enrich(&mut active, &self.account)?;
        let resolved = active.split_off(count);
        let active = self.with_execution(active);
        Ok((
            active,
            resolved,
            complete,
            self.session.error.clone(),
            self.order_snapshot_version(),
            self.session.sampled.clone(),
        ))
    }

    pub fn expire_orders(&mut self) {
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
        sampled: String,
    ) -> LedgerResult<(Vec<usize>, Vec<Key>)> {
        if watermark < self.session.baseline.max(self.session.invalidated) {
            return Ok(Default::default());
        }
        let mut keys = std::collections::HashSet::new();
        let mut incoming = Vec::new();
        for (index, row) in rows.into_iter().enumerate().rev() {
            if symbol.is_none_or(|s| s == row.0 .0) && keys.insert(row.0.clone()) {
                incoming.push((index, row));
            }
        }
        let mut accepted = Vec::with_capacity(incoming.len());
        for (index, row) in incoming.into_iter().rev() {
            if self.merge_report(row, None, true, false, Some(watermark), sampled.clone())? {
                accepted.push(index);
            }
        }
        // 同批委托身份全部核对后才能入账，避免先匹配到有歧义的委托。
        self.settle_trades()?;
        let missing = self.finish_sync(keys, watermark, drop_missing, symbol);
        self.session.sampled = sampled;
        Ok((accepted, missing))
    }

    pub fn remember_metadata(&mut self, key: Key, metadata: OrderMetadata) {
        if self.session.metadata.get(&key).map(|m| &m.execution_id) != Some(&metadata.execution_id)
        {
            self.session.version += 1;
        }
        self.session.metadata.put(key, metadata, 4096);
    }

    fn unique_metadata(&self, id: &str) -> Option<(&Key, &OrderMetadata)> {
        let mut found = self.session.metadata.iter().filter(|(key, _)| key.1 == id);
        let entry = found.next()?;
        found.next().is_none().then_some(entry)
    }

    fn order_metadata(&self, key: &Key) -> Option<&OrderMetadata> {
        let rows = &self.session.metadata;
        rows.get(key).or_else(|| {
            // 未登记合约的旧记录只有在委托编号唯一时才能归属。
            rows.get(&(String::new(), key.1.clone()))?;
            self.unique_metadata(&key.1).map(|(_, data)| data)
        })
    }

    pub fn metadata(&self, id: String, symbol: Option<String>) -> Option<&OrderMetadata> {
        match symbol {
            Some(symbol) => self.order_metadata(&(symbol, id)),
            None => self.unique_metadata(&id).map(|(_, data)| data),
        }
    }

    pub fn activity_symbols(&self) -> Vec<String> {
        self.session.activity.symbols()
    }

    pub fn observe_order(&mut self, row: OrderRow) -> LedgerResult<()> {
        let (key, fields, info, raw) = row;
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
            let next = Order::merge(Some(&old), fields, info, raw);
            old.update(next);
        }
        activity.observe(key, entity);
        Ok(())
    }

    /// 补查只补活动明细。持仓已由柜台校准，历史成交不能再增减持仓。
    pub fn historical_trade(&mut self, mut row: TradeRow) -> LedgerResult<(TradeRow, Option<f64>)> {
        row.0 .3 = row.0 .3.trim().to_owned();
        let key = row.0.clone();
        if key.3.is_empty() || !crate::activity::valid_fill(&row.1) {
            return Err(invalid("补查成交缺少身份或量价无效"));
        }
        let booked = self.account.trades.get(&key).cloned();
        let activity = &mut self.session.activity;
        if let Some(entity) = booked.as_ref().or_else(|| activity.trades.get(&key)) {
            let mut known = entity.write();
            if booked.is_some() && known.booked.is_none() {
                return Err(invalid("补查成交尚待委托关联"));
            }
            if !known.agrees(&row.1, &row.2) {
                return Err(invalid("补查成交与已有回报冲突"));
            }
            if known.info.commission.is_none() && row.2.commission.is_some() {
                known.info.commission = row.2.commission;
                known
                    .info
                    .commission_asset
                    .clone_from(&row.2.commission_asset);
            }
        }
        activity.trade(row, true, booked);
        let accepted = activity
            .trades
            .get(&key)
            .ok_or_else(|| invalid("补查成交未被采纳"))?
            .read();
        Ok((accepted.row(&key), accepted.unit))
    }

    pub fn pending_fill_keys(&self) -> impl Iterator<Item = &session::FillKey> {
        self.session.pending_fills.iter().map(|(key, _)| key)
    }

    pub fn account_trades(
        &self,
        cursor: (String, usize),
    ) -> (
        (String, usize),
        Vec<(TradeRow, Option<String>, Option<f64>)>,
    ) {
        let start = if cursor.0 == self.trading_day {
            cursor.1
        } else {
            0
        };
        let mut end = self.account.booked_count;
        let mut rows = Vec::new();
        if end > start {
            let run = &self.session.execution;
            for (key, entity) in &self.account.trades {
                let trade = entity.read();
                let Some(seq) = trade.booked.filter(|i| *i >= start) else {
                    continue;
                };
                let order_key = (key.0.clone(), trade.fields.0.clone());
                // SDK 可以在返回委托号之前推送成交。发送结束会再次唤醒读取者。
                if run.sending.contains_key(&key.0) {
                    end = end.min(seq);
                    continue;
                }
                let owner = self
                    .order_metadata(&order_key)
                    .and_then(|m| m.execution_id.clone())
                    .or_else(|| run.owned.get(&order_key).and(run.id.as_ref()).cloned());
                let row = self.account.orders.get(&order_key).map_or_else(
                    || trade.row(key),
                    |order| order.read().fill_row(key, &trade),
                );
                rows.push((row, owner, trade.unit));
            }
        }
        ((self.trading_day.clone(), end), rows)
    }

    pub fn booked_trade(&self, key: &session::FillKey) -> Option<TradeRow> {
        let trade = self.account.trades.get(key)?.read();
        trade.booked.map(|_| trade.row(key))
    }

    pub fn order_trades(&self, key: Key) -> Vec<TradeRow> {
        self.account
            .orders
            .get(&key)
            .map_or_else(Vec::new, |order| order.read().trades())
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
        a.enrich(&mut orders, &self.account)?;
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

    pub fn submit(&mut self, key: Key, volume: f64) -> bool {
        if !self.account.submit(key.clone(), volume) {
            self.release_replacement(&key.0, volume);
            if let Some(order) = self
                .session
                .execution
                .symbols
                .get_mut(&key.0)
                .and_then(|s| s.reservation.as_mut())
            {
                order.state = crate::execution::SendState::Reserved;
            }
            return false;
        }
        if let Some(r) = self
            .session
            .execution
            .symbols
            .get_mut(&key.0)
            .and_then(|t| t.reservation.as_mut())
        {
            r.state = crate::execution::SendState::Registered;
        }
        self.register_submission(key);
        true
    }

    pub fn not_sent(&mut self, key: Key) {
        self.session.execution.owned.remove(&key);
        self.account.not_sent(key);
    }

    /// 同一帧的逐笔和累计量在一次账本借用内提交，消费方不会看到中间状态。
    pub(crate) fn book_trade(
        &mut self,
        mut row: TradeRow,
        terms: TradeTerms,
        report: Option<(OrderRow, String)>,
    ) -> LedgerResult<bool> {
        let key = (row.0 .0.clone(), row.1 .0.clone());
        let delivered = if let Some(deliver) = self.check_trade(&mut row)? {
            deliver
        } else {
            let revision = self.account.revision;
            let delivered = match terms {
                TradeTerms::Wallet(asset) => self.wallet_trade(&key, &row, asset),
                TradeTerms::Instrument {
                    unit,
                    cash_stock,
                    require_close_split,
                } => self.instrument_trade(&key, &row, unit, cash_stock, require_close_split),
            };
            if delivered {
                if self.account.revision != revision {
                    self.session.execution.external(key.clone());
                }
                let booked = self.account.trades.get(&row.0).cloned();
                self.session.activity.trade(row, false, booked);
            }
            delivered
        };
        if let Some((order, sampled)) = report {
            self.accept_report(order, None, false, false, None, sampled)?;
        }
        Ok(delivered)
    }

    fn instrument_trade(
        &mut self,
        key: &Key,
        row: &TradeRow,
        unit: Option<f64>,
        cash_stock: bool,
        require_close_split: bool,
    ) -> bool {
        let side = crate::channels::side(row, cash_stock).map(|(long, opening, today)| {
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
        self.account.trade(key.clone(), row, side, unit, cash_stock)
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
                        leg.position.average(leg.data.unit),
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
        let (equity, expired, projected) = live.mark_with(
            true,
            |s, markets| markets.get(s).copied().unwrap_or_default(),
            |index, leg, mark| {
                if leg.position.qty > 0. {
                    rows.push((index, marked(leg, mark)));
                }
            },
        );
        Ok((equity, rows, expired, projected))
    }
}

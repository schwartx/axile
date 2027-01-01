//! 常驻账户。所有状态转换都在同一实例上完成。
use crate::activity::{Change, Failure, OrderRow, Query, TradeRow, LIMIT};
use crate::assets::{Basis, BasisRow, Detail, Header};
use crate::futures::TargetPlan;
use crate::session::{self, OrderMetadata, Session};
use crate::{Account, AccountLedger, Holding, Leg, Mark, Market, Offset, Snapshot};
use std::collections::BTreeMap;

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
fn unconfirmed_assets() -> Error {
    runtime("账户持仓与成交尚未核清，禁止按旧快照执行")
}

pub struct Resident {
    pub account: Account,
    pub session: Session,
    pub unknown: std::collections::HashSet<String>,
    pub(crate) serial: u64,
    trading_day: String,
}

// 一次账本事务的水位和持仓前值，不跨回报缓存。
pub struct EventCursor {
    since: usize,
    before: BTreeMap<String, Option<PositionQuantities>>,
    full_account: bool,
}

pub struct Changes {
    pub orders: Vec<OrderRow>,
    pub fills: Vec<TradeRow>,
    pub positions: BTreeMap<String, Option<PositionQuantities>>,
}

pub type AccountTrade = (TradeRow, Option<String>, Option<f64>);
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
);
pub type SettlementInput<'a> = (Option<&'a crate::Turnover>, f64);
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
    Option<f64>,
);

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

fn snapshot(basis: &mut BasisRow, day: &str) -> LedgerResult<AccountLedger> {
    let mut book = AccountLedger::new(basis.0 .0, Vec::with_capacity(basis.1.len()));
    for detail in &mut basis.1 {
        let (ref symbol, long, qty, available, _, _, price, ..) = *detail;
        let (facts, observed, ..) = &mut detail.8;
        facts.2 = facts.2.filter(|v| *v != 0.);
        let (today, cost, previous_settlement, profit, unit) = *facts;
        let expired = !day.is_empty() && !observed.is_empty() && day != observed;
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
                // 休市货值不作为日盘恢复后的权益基准，基准来自柜台成本和持仓盈亏。
                price: price.filter(|_| {
                    !matches!(
                        detail.8 .6 .2.as_deref(),
                        Some("ctp_day_close" | "ctp_pre_settlement")
                    )
                }),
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
            account: Account::default(),
            session,
            unknown: Default::default(),
            serial: 0,
            trading_day: String::new(),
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

    // 无法计量的原始回报仅供审计，不占用成交编号。后续完整逐笔仍须记账。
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

    /// 部分成交和终态都可能先于逐笔到达。按单查询，避免逐帧扫描账户全部委托。
    pub fn missing_trades(&self, key: &Key) -> bool {
        self.account
            .orders
            .get(key)
            .is_some_and(|order| order.read().gap() == Some(crate::order_state::Gap::Trades))
    }

    /// 回报消失和缺逐笔可能指向同一笔委托。只补查调用方负责的合约。
    pub fn order_gaps(&self, includes: impl Fn(&str) -> bool) -> std::collections::BTreeSet<Key> {
        self.session
            .unconfirmed_orders(None)
            .chain(self.account.missing_orders())
            .filter(|key| includes(&key.0))
            .cloned()
            .collect()
    }

    pub fn needs_fills(&self, totals: &crate::Turnover) -> bool {
        !self.session.pending_fills.is_empty() || self.account.needs_fills(totals.volume)
    }

    pub fn current_trading_day(&self) -> &str {
        &self.trading_day
    }

    pub fn trading_day(&mut self, day: String) -> bool {
        let changed = !self.trading_day.is_empty() && self.trading_day != day;
        if changed {
            self.disconnect(Some("交易日切换，等待账户同步".into()), None);
            self.account.reset_day();
            let mut next = Session::new(self.session.version + 1, self.session.error.take());
            next.activity.version = self.session.activity.version + 1;
            next.execution = std::mem::take(&mut self.session.execution);
            self.session = next;
        }
        self.trading_day = day;
        changed
    }

    pub fn disconnect(&mut self, message: Option<String>, started: Option<String>) {
        self.account.invalidate();
        if self.execution().is_some() {
            self.session.execution.interruption = Some(session::Interruption::Disconnected);
        }
        self.session.invalidate(message.unwrap_or_default());
        self.session.basis = None;
        self.session.sampled = started.unwrap_or_default();
        self.session.activity.version += 1;
    }

    pub fn execution(&self) -> Option<&str> {
        self.session.execution.id.as_deref()
    }

    /// A portfolio can finish just before its caller aborts. Only a new execution,
    /// never an intervening read or another request for the same run, retires it.
    pub fn prepare_execution(&mut self, id: &str) -> LedgerResult<()> {
        let run = &self.session.execution;
        if run.id.as_deref().is_some_and(|owner| owner != id) {
            if run.command_owner.is_some() || !run.reservations.is_empty() || !run.owned.is_empty()
            {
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
        // 账户级常驻委托和条件退出可以与短期 Driver 的收尾并发。
        let mut reservations = std::mem::take(&mut self.session.execution.reservations);
        reservations.retain(|_, r| r.leg == 0);
        self.session.execution = session::Execution {
            reservations,
            id,
            ..Default::default()
        };
        self.trim_terminal();
    }

    pub fn interruption(&self) -> Option<&session::Interruption> {
        self.session.execution.interruption.as_ref()
    }

    pub(crate) fn register_submission(&mut self, key: Key) {
        let run = &mut self.session.execution;
        if let Some(r) = run.reservations.get(&key.0).filter(|r| r.opening) {
            self.session
                .cash_holds
                .entry(key.clone())
                .or_insert_with(|| {
                    let unit_cost = r.managed.as_ref().map_or_else(
                        || {
                            // 普通算法没有费率证明，保守使用全额名义价值。
                            let unit = self
                                .account
                                .orders
                                .get(&key)
                                .and_then(|e| e.read().unit)
                                .unwrap_or(1.);
                            if r.price > 0. {
                                r.price * unit
                            } else {
                                f64::INFINITY
                            }
                        },
                        |o| o.unit_cost,
                    );
                    crate::managed::CashHold {
                        unit_cost,
                        covered: 0.,
                    }
                });
        }
        run.unclaimed.remove(&key);
        // 账户级订单不随当前调仓移交。早到回报与同步回执均按同一笔预留认领。
        if let Some(managed) = run
            .reservations
            .get(&key.0)
            .and_then(|r| r.managed.as_ref())
        {
            self.session.managed.insert(key, managed.clone());
            return;
        }
        let reduction =
            run.reductions.contains_key(&key.0) && run.reservations.contains_key(&key.0);
        if reduction {
            self.session.protected_exits.insert(key.clone());
        }
        if run.id.is_some() || reduction {
            let mut reserved = run.reservations.get_mut(&key.0);
            if let Some(r) = reserved.as_deref_mut() {
                if r.leg != 0 && !self.session.identity_conflict {
                    for (id, reference) in r.early_traces.drain(..) {
                        if id == key.1 {
                            self.session.resolved_traces.push((reference, r.leg));
                        }
                    }
                }
            }
            let reserved = reserved.as_deref();
            let seq = reserved.map_or(run.owned.len() as u64, |r| r.token);
            let (leg, handle, parent) = reserved
                .map(|r| (r.leg, r.handle, r.parent.as_ref().map(|p| p.0.clone())))
                .unwrap_or_default();
            run.owned.entry(key).or_insert(session::Ownership {
                direct: reserved.and_then(|r| r.direct()),
                seq,
                leg,
                handle,
                parent,
            });
        }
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

    pub fn portfolio_idle(&self, reconciling: bool) -> bool {
        !self.blocked() && self.session.portfolio_idle() && (reconciling || self.settled())
    }

    pub fn orders_idle(&self, reconciling: bool) -> bool {
        !self.blocked() && self.session.idle() && (reconciling || self.settled())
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

    pub fn require_order_session(&self, expected: Option<&str>) -> LedgerResult<()> {
        if expected.is_some() || self.execution().is_some() {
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

    fn check_symbol_orders(&self, symbol: &str) -> LedgerResult<()> {
        if self.unknown.contains(symbol) {
            return Err(runtime("上次发送结果未确认"));
        }
        if self
            .session
            .unconfirmed_orders(Some(symbol))
            .next()
            .is_some()
        {
            return Err(runtime("未结委托状态未知，等待核对原委托"));
        }
        Ok(())
    }

    pub fn positions_trusted(&self) -> bool {
        self.complete()
            && self.error().is_none()
            && !self.session.identity_conflict
            && self.account.ready_live().is_some()
    }

    /// A readable position alone does not establish that the symbol can resume.
    /// Known working orders are allowed. Clearing additionally requires no working orders.
    pub fn reconciled_position(&self, symbol: &str) -> Option<PositionQuantities> {
        if !self.positions_trusted() || self.pending_fill_keys().any(|key| key.0 == symbol) {
            return None;
        }
        self.check_symbol_orders(symbol).ok()?;
        self.position_quantities(symbol).ok()
    }

    pub fn account_reconciled(&self) -> bool {
        self.positions_trusted()
            && self.readable(None)
            && self.unknown.is_empty()
            && self.pending_fill_keys().next().is_none()
            && self.session.unconfirmed_orders(None).next().is_none()
    }

    pub fn reconciled_positions(&self) -> Option<BTreeMap<String, PositionQuantities>> {
        if !self.account_reconciled() {
            return None;
        }
        self.symbols()
            .into_iter()
            .map(|k| self.position_quantities(k).ok().map(|p| (k.to_owned(), p)))
            .collect()
    }

    pub fn check_submission(&self, symbol: &str) -> LedgerResult<()> {
        self.check_symbol_orders(symbol)?;
        self.require_run(None)?;
        let aligned = if self.execution().is_some() || self.session.basis.is_some() {
            self.readable(Some(symbol))
        } else {
            self.account.settled(Some(symbol))
        };
        if self
            .session
            .execution
            .cancelling
            .keys()
            .any(|key| key.0 == symbol)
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
        day: &str,
        (execution, revision): (Option<String>, Option<u64>),
        fills: Option<Vec<TradeRow>>,
        cash_stock: bool,
        settlement: Option<SettlementInput<'_>>,
    ) -> LedgerResult<bool> {
        if self.execution().is_some() {
            return Ok(false);
        }
        if revision.is_some_and(|r| r != self.account.revision) {
            return Ok(false);
        }
        if let Some((_, limit)) = settlement {
            for row in &mut basis.1 {
                let quote = &mut row.8 .6;
                if row.6.is_some_and(|p| {
                    !p.is_finite()
                        || p <= 0.
                        || day.is_empty()
                        || quote.4.as_deref() != Some(day)
                        || quote
                            .5
                            .is_none_or(|stamp| stamp <= 0 || stamp as f64 > limit)
                }) {
                    // 市值与参考价来自同一观测，不能只清掉失效的价格。
                    row.6 = None;
                    row.4 = None;
                    basis.0 .2 = None;
                    quote.1 = Some("invalid_quote".into());
                    quote.2 = None;
                    quote.3 = false;
                }
            }
        }
        let same_revision = revision.is_some() && settlement.is_none();
        if same_revision && fills.is_none() {
            self.session.apply_pending_closes(&mut basis.1);
        }
        let book = snapshot(&mut basis, day)?;
        let totals = settlement.as_ref().and_then(|(totals, ..)| *totals);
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
                    .map(|row| crate::correlation::confirmed(row, cash_stock))
                    .collect::<LedgerResult<Vec<_>>>()?,
            ),
            (_, None) => None,
        };
        if !self.account.sync(
            book,
            basis.0 .1,
            totals.map(|t| t.volume),
            confirmed,
            same_revision,
            &mut self.session,
        ) {
            return Ok(false);
        }
        // 已由校准覆盖的实时成交只补交付，不能再改变持仓。
        self.session.order_ids.extend(ids);
        self.session.retry_pending = true;
        self.settle_trades();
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
        self.cover_fills();
        self.session.basis = Some(basis);
        if execution.is_some() || self.session.execution.reductions.is_empty() {
            self.set_execution(execution);
        }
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

    pub fn asset_basis(&self, execution: Option<&str>) -> LedgerResult<(&Basis, Header)> {
        self.require_run(execution)?;
        let basis = self.session.basis.as_ref().ok_or_else(unconfirmed_assets)?;
        let mut header = basis.header();
        (header.0, header.1) = self.cash().ok_or_else(unconfirmed_assets)?;
        Ok((basis, header))
    }

    pub fn read_assets(
        &self,
        symbol: Option<&str>,
        execution: Option<&str>,
    ) -> LedgerResult<AssetView<'_>> {
        let (basis, mut header) = self.asset_basis(execution)?;
        if self.basis_current() {
            if !self.readable(symbol) {
                return Err(unconfirmed_assets());
            }
            let rows = basis.details(symbol);
            if symbol.is_some() {
                header.2 = crate::assets::total_position_value(rows.iter());
            }
            return Ok((header, rows, Vec::new()));
        }
        let rows = self.positions(symbol).ok_or_else(unconfirmed_assets)?;
        header.2 = rows.is_empty().then_some(0.);
        Ok((header, Vec::new(), rows))
    }

    /// 模拟柜台收尾时校准可卖量、成本和市值。保留本轮执行、委托和中断状态。
    pub fn refresh_simulated_positions(
        &mut self,
        revision: u64,
        execution: Option<&str>,
        mut basis: BasisRow,
        day: &str,
    ) -> LedgerResult<bool> {
        if self.execution_revision(execution)? != revision
            || !self.settled()
            || !self.readable(None)
        {
            return Ok(false);
        }
        self.session.apply_pending_closes(&mut basis.1);
        let book = snapshot(&mut basis, day)?;
        // 同一版本、所有成交均已入账且各方向数量一致时，才接受柜台的持仓。
        if !self
            .account
            .sync(book, basis.0 .1, None, None, true, &mut self.session)
        {
            return Ok(false);
        }
        self.cover_fills();
        self.session.basis = Some(Basis::new(self.account.revision, basis));
        Ok(true)
    }

    pub fn refresh_cash(
        &mut self,
        revision: u64,
        execution: Option<&str>,
        cash: (f64, f64),
        update: crate::assets::CashUpdate,
    ) -> LedgerResult<bool> {
        if revision != self.account.revision {
            return Ok(false);
        }
        self.require_execution(execution)?;
        if self.session.basis.is_none() || !self.readable(None) {
            return Err(unconfirmed_assets());
        }
        self.set_cash(cash)?;
        let basis = self.session.basis.as_mut().unwrap();
        basis.update_cash(update);
        if basis.revision == revision {
            basis.revision = self.account.revision;
        }
        Ok(true)
    }

    pub fn terminal_order(&self, key: &Key) -> Option<OrderRow> {
        if !self.session.is_terminal(key) {
            return None;
        }
        self.order(key)
    }

    pub fn order(&self, key: &Key) -> Option<OrderRow> {
        let mut row = self.session.present(key)?.row(key);
        self.session
            .activity
            .enrich(std::slice::from_mut(&mut row), &self.account);
        Some(row)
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
                let execution = self.order_execution(&row.key).map(String::from);
                (row, execution)
            })
            .collect()
    }

    pub fn closed_reason(&self, orders_listed: bool) -> (&'static str, Option<&'static str>) {
        let closed = crate::conclusion::CLOSED;
        let unknown = !self.unknown.is_empty() || self.blocked();
        if unknown || self.session.has_outstanding() {
            let code = if orders_listed && !unknown {
                closed
            } else {
                "COMMON.ORDER.TERMINAL_UNCONFIRMED"
            };
            (code, Some("非交易时段，仍有未决委托"))
        } else if !self.settled() {
            (
                "COMMON.POSITION.UNCONFIRMED",
                Some("非交易时段，仍有成交后的持仓待核对"),
            )
        } else {
            (closed, None)
        }
    }

    pub fn closed_session(&self) -> ClosedSession {
        let mut active = self.session.active(None, true);
        self.session.activity.enrich(&mut active, &self.account);
        let (code, issue) = self.closed_reason(!active.is_empty());
        (code, issue, self.with_execution(active))
    }

    pub fn open_orders(&self) -> (Vec<OrderRow>, bool) {
        let active = self.session.active(None, true);
        let complete =
            self.session.complete && active.iter().all(|r| crate::activity::active(&r.status));
        (active, complete)
    }

    pub fn order_snapshot(&self, include_resolved: bool) -> OrderView {
        let (mut active, complete) = self.open_orders();
        let count = active.len();
        if include_resolved {
            active.extend(self.session.resolved());
        }
        self.session.activity.enrich(&mut active, &self.account);
        let resolved = active.split_off(count);
        let active = self.with_execution(active);
        (
            active,
            resolved,
            complete,
            self.session.error.clone(),
            self.order_snapshot_version(),
            self.session.sampled.clone(),
        )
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
        let mut keys = std::collections::HashMap::new();
        let mut accepted = Vec::new();
        for (index, mut row) in rows.into_iter().enumerate() {
            if symbol.is_some_and(|s| s != row.key.0) {
                continue;
            }
            self.resolve_order_key(&mut row);
            // 同批内多条观察共用查询起点，不能把前一行当成查询期间的新推送。
            let source = *keys
                .entry(row.key.clone())
                .or_insert_with(|| self.session.query(&row.key, watermark));
            if self.merge_report(row, source, sampled.clone())? {
                accepted.push(index);
            }
        }
        // 同批委托身份全部核对后才能入账，避免先匹配到有歧义的委托。
        self.settle_trades();
        let missing = self.finish_sync(keys, watermark, drop_missing, symbol);
        self.session.sampled = sampled;
        Ok((accepted, missing))
    }

    pub fn remember_metadata(&mut self, key: Key, metadata: OrderMetadata) {
        if self.session.metadata.get(&key).map(|m| &m.execution_id) != Some(&metadata.execution_id)
        {
            self.session.version += 1;
        }
        self.session.metadata.put(key.clone(), metadata, 4096);
        self.refresh_order_trades(&key);
    }

    pub(crate) fn refresh_order_trades(&mut self, key: &Key) {
        if let Some(order) = self.account.orders.get(key) {
            self.account
                .changed_trades
                .extend(order.read().fills.iter().cloned());
        }
    }

    fn unique_metadata(&self, id: &str) -> Option<(&Key, &OrderMetadata)> {
        let mut found = self.session.metadata.iter().filter(|(key, _)| key.1 == id);
        let entry = found.next()?;
        found.next().is_none().then_some(entry)
    }

    /// 早到回报在同步回执前由预登记定位，执行收尾后仅信任精确匹配的元数据。
    pub fn order_leg(&self, key: &Key) -> Option<u64> {
        if self.session.identity_conflict {
            return None;
        }
        if let Some(owner) = self.session.execution.owned.get(key) {
            return (owner.leg != 0).then_some(owner.leg);
        }
        self.session.metadata.get(key)?.leg.map(|leg| leg.get())
    }

    pub fn awaiting_receipt(&self, symbol: &str) -> bool {
        self.session.execution.reservations.contains_key(symbol)
    }

    /// Only count deduplicated fills attached to this execution's closing legs.
    pub fn execution_closed(&self, execution: &str, symbol: &str, long: bool) -> f64 {
        self.session
            .metadata
            .iter()
            .filter(|(key, meta)| {
                key.0 == symbol
                    && meta.leg.is_some()
                    && meta.execution_id.as_deref() == Some(execution)
            })
            .filter_map(|(key, _)| self.account.orders.get(key))
            .map(|order| {
                let order = order.read();
                if order.close == Some(sign(long)) {
                    order.traded()
                } else {
                    0.
                }
            })
            .sum()
    }

    pub fn order_execution(&self, key: &Key) -> Option<&str> {
        self.managed_owner(key)
            .or_else(|| self.order_metadata(key)?.execution_id.as_deref())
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

    pub fn observe_order(&mut self, row: OrderRow) {
        // 历史查询只补实时单的创建时间。独立历史单使用相同归约规则，不参与持仓结算。
        if let Some(entity) = self.session.reference(&row.key) {
            entity.write().confirm_creation(&row);
            self.session.activity.observe(row.key, entity);
            return;
        }
        let Ok(state) = row.state() else { return };
        let activity = &mut self.session.activity;
        let entity = activity.orders.get(&row.key).cloned().unwrap_or_default();
        let changed = entity.write().observe(
            row.info,
            state,
            crate::activity::Update::Report,
            |_, _, _| false,
        );
        if matches!(changed, Ok(Change::Facts | Change::Display)) {
            activity.observe(row.key, entity);
        }
    }

    /// 补查只补活动明细。持仓已由柜台校准，历史成交不能再增减持仓。
    pub fn historical_trade(&mut self, mut row: TradeRow, unit: Option<f64>) -> LedgerResult<()> {
        crate::activity::normalize_fill(&mut row);
        if let Some(id) = self.trade_order(&row) {
            row.1 .0 = id;
        }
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
            known.info.is_maker = known.info.is_maker.or(row.2.is_maker);
            row.2.is_maker = known.info.is_maker;
            if known.info.quote_asset.is_empty()
                && known.fields == row.1
                && known.info.realized_pnl == row.2.realized_pnl
            {
                known.info.quote_asset.clone_from(&row.2.quote_asset);
            }
            known.info.realized_pnl = known.info.realized_pnl.or(row.2.realized_pnl);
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
            .ok_or_else(|| invalid("补查成交未被采纳"))?;
        if let Some(unit) = unit {
            accepted.write().unit.get_or_insert(unit);
        }
        self.account.changed_trades.insert(key, accepted.clone());
        Ok(())
    }

    pub fn pending_fill_keys(&self) -> impl Iterator<Item = &session::FillKey> {
        self.session
            .pending_fills
            .iter()
            .map(|pending| &pending.key)
    }

    pub fn take_account_trades(&mut self) -> Vec<AccountTrade> {
        let mut rows = Vec::with_capacity(self.account.changed_trades.len());
        for (key, entity) in std::mem::take(&mut self.account.changed_trades) {
            let trade = entity.read();
            let order_key = (key.0.clone(), trade.fields.0.clone());
            let owner = self.order_execution(&order_key).map(String::from);
            let row = self.account.orders.get(&order_key).map_or_else(
                || trade.row(&key),
                |order| order.read().fill_row(&key, &trade),
            );
            rows.push((row, owner, trade.unit));
        }
        rows
    }

    /// Track effective order changes and the ledger booking watermark for
    /// one atomic report. Corrections to already booked trades are not fills.
    pub fn begin_events<'a>(
        &mut self,
        symbol: Option<&str>,
        scopes: impl Iterator<Item = Option<&'a str>>,
    ) -> EventCursor {
        // 关联积压成交时，一笔委托可能使其他合约同时入账。
        let symbol = symbol.filter(|_| self.pending_fill_keys().next().is_none());
        let mut before = BTreeMap::new();
        let mut full_account = false;
        for scope in scopes {
            if let Some(k) = symbol {
                if scope.is_none_or(|s| s == k) {
                    before.insert(k.to_owned(), self.reconciled_position(k));
                    break;
                }
            } else if let Some(k) = scope {
                before.insert(k.to_owned(), self.reconciled_position(k));
            } else {
                full_account = true;
                for k in self.symbols() {
                    before.insert(k.to_owned(), self.reconciled_position(k));
                }
                break;
            }
        }
        self.session.published = Some(Vec::new());
        EventCursor {
            since: self.account.booked_count,
            before,
            full_account,
        }
    }

    pub fn finish_events(&mut self, cursor: EventCursor) -> Changes {
        let EventCursor {
            since,
            mut before,
            full_account,
        } = cursor;
        let mut seen = std::collections::HashSet::new();
        let orders: Vec<_> = self
            .session
            .published
            .take()
            .unwrap_or_default()
            .into_iter()
            .filter(|k| seen.insert(k.clone()))
            .filter_map(|k| self.order(&k))
            .collect();
        let mut fills: Vec<_> = self
            .account
            .changed_trades
            .iter()
            .filter_map(|(key, entity)| {
                let trade = entity.read();
                trade
                    .booked
                    .filter(|&i| i >= since)
                    .map(|i| (i, trade.row(key)))
            })
            .collect();
        fills.sort_unstable_by_key(|(i, _)| *i);
        let fills: Vec<_> = fills.into_iter().map(|(_, row)| row).collect();
        if full_account {
            for k in self
                .symbols()
                .into_iter()
                .chain(orders.iter().map(|o| o.key.0.as_str()))
                .chain(fills.iter().map(|f| f.0 .0.as_str()))
            {
                before.entry(k.into()).or_insert(Some(Default::default()));
            }
        }
        // 即使合约已消失也要发布零仓。无法核清时先交付失效信号。
        before.retain(|k, old| {
            let current = self.reconciled_position(k);
            let changed = current.is_none() || *old != current;
            *old = current;
            changed
        });
        Changes {
            orders,
            fills,
            positions: before,
        }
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

    pub fn cancel_rejection(&self, event_id: &String) -> Option<&str> {
        let failure = self.session.activity.failures.get(event_id)?;
        (failure.1 == "cancel_order" && matches!(failure.2.as_str(), "rejected" | "blocked"))
            .then_some(failure.5.as_str())
    }

    pub fn record_failure(&mut self, failure: Failure) {
        let a = &mut self.session.activity;
        if a.failures
            .get(&failure.0)
            .is_none_or(|old| old.2 == "unknown" && failure.2 == "rejected")
        {
            a.dropped |= a.failures.put(failure.0.clone(), failure, LIMIT);
            a.version += 1;
        }
    }

    pub fn mark_query(
        &mut self,
        symbol: String,
        scope: String,
        time: String,
        orders: Option<Vec<String>>,
        trades: Option<Vec<String>>,
    ) {
        let query = self.session.activity.queries.entry(symbol).or_default();
        query.scope = scope;
        query.time = time;
        // 本次未核对的类别保留上次告警。核对成功时用空列表清除对应告警。
        if let Some(errors) = orders {
            query.order_errors = errors;
        }
        if let Some(errors) = trades {
            query.trade_errors = errors;
        }
    }

    pub fn activity_snapshot(&self, symbol: Option<&str>) -> ActivityView {
        let a = &self.session.activity;
        let mut orders: Vec<_> = a
            .orders
            .iter()
            .filter(|(k, _)| symbol.is_none_or(|s| s == k.0))
            .map(|(k, o)| o.read().activity_row(k))
            .collect();
        let failures = a
            .failures
            .iter()
            .filter(|(_, f)| symbol.is_none_or(|s| s == f.3))
            .map(|(_, f)| f.clone())
            .collect();
        a.enrich(&mut orders, &self.account);
        (
            orders,
            a.records(symbol),
            failures,
            a.started.clone(),
            LIMIT,
            a.dropped,
            a.queries.get(symbol.unwrap_or_default()).cloned(),
        )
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
        self.cover_fills();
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

    /// 整户基准失效时需要重读资产。局部缺失的逐笔另按合约补查。
    pub fn needs_asset_refresh(&self) -> bool {
        !self.valid() || !self.complete() || self.reconciling()
    }

    pub fn settled(&self) -> bool {
        self.account.settled(None)
    }

    pub fn reconciling(&self) -> bool {
        self.account.reconciling()
    }

    pub(crate) fn book_trade(&mut self, row: TradeRow, terms: TradeTerms) -> bool {
        if row.0 .0.is_empty() || row.1 .0.is_empty() || row.0 .3.is_empty() {
            self.account.invalidate();
            return false;
        }
        if !crate::activity::valid_fill(&row.1) {
            let changed = !self.account.trades.contains_key(&row.0)
                && self.session.activity.trade(row, false, None);
            if changed || !self.account.invalid {
                self.account.invalidate();
            }
            return changed;
        }
        let key = (row.0 .0.clone(), row.1 .0.clone());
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
                self.session.record_fill(&key);
                if !self.session.account_owned(&key) {
                    self.session.execution.external(key);
                }
            }
            let booked = self.account.trades.get(&row.0).cloned();
            self.session.activity.trade(row, false, booked);
        }
        delivered
    }

    fn instrument_trade(
        &mut self,
        key: &Key,
        row: &TradeRow,
        unit: Option<f64>,
        cash_stock: bool,
        require_close_split: bool,
    ) -> bool {
        let side = crate::correlation::side(row, cash_stock).map(|(long, opening, today)| {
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
        Some(self.position_rows(symbol)?.collect())
    }

    pub fn position_rows(
        &self,
        symbol: Option<&str>,
    ) -> Option<impl Iterator<Item = PositionRow<'_>>> {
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
                        leg.data.unit,
                    )
                }),
        )
    }

    pub fn has_symbol(&self, symbol: &str) -> bool {
        self.account
            .valid_live()
            .is_some_and(|live| !live.indices(symbol).is_empty())
    }

    pub fn reset_marks(&mut self) {
        if let Some(live) = &mut self.account.live {
            live.reset_marks();
        }
    }

    pub fn layout(&self) -> Option<u64> {
        self.account.valid_live().map(|live| live.layout)
    }

    pub fn quote_changed(&mut self, symbol: &str, reprice: bool) {
        if let Some(live) = &mut self.account.live {
            live.quote_changed(symbol, reprice);
        }
    }

    pub fn mark_updates(
        &mut self,
        cursor: &mut crate::MarkCursor,
        market: impl Fn(&str) -> Market,
    ) -> LedgerResult<Updates<'_>> {
        let live = self
            .account
            .live
            .as_mut()
            .ok_or_else(|| invalid("账户持仓尚未初始化"))?;
        let mut rows = Vec::new();
        let (equity, expired, projected) = live.mark_with(cursor, market, |index, leg, mark| {
            rows.push((index, marked(leg, mark)));
        });
        Ok((equity, rows, expired, projected))
    }
}

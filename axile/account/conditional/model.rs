//! 纯状态机。所有时间由账户传入，状态转移本身不访问数据库或柜台。
use super::{pb, Error, Result, SendFailure};
use crate::runtime::timing::{day_close, When};
use axile_accounting::{engine::Submission, market::MarketSchedule};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub const EPS: f64 = 1e-9;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Basis {
    #[default]
    Last,
    Bid,
    Ask,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    TakeProfit,
    StopLoss,
    Above,
    Below,
    ExitAt,
    CancelEntry,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub algorithm: Option<serde_json::Value>,
    pub ticks: Option<u32>,
    pub price: Option<f64>,
    pub quantity: Option<f64>,
    pub trading_minutes: Option<u32>,
    pub at_ms: Option<i64>,
    pub before_close_seconds: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub id: String,
    pub signal_ms: Option<i64>,
    pub expires_ms: Option<i64>,
    #[serde(default)]
    pub basis: Basis,
    pub rules: Vec<Rule>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Waiting,
    Monitoring,
    Triggered,
    Executing,
    Partial,
    Blocked,
    Completed,
    Cancelled,
    Expired,
    Invalidated,
}
impl State {
    pub fn active(self) -> bool {
        !matches!(
            self,
            Self::Completed | Self::Cancelled | Self::Expired | Self::Invalidated
        )
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Order {
    pub id: String,
    pub kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub algorithm: Option<serde_json::Value>,
    pub state: State,
    pub level: Option<f64>,
    pub ticks: Option<u32>,
    pub due_ms: Option<i64>,
    pub quantity: Option<f64>,
    pub triggered_ms: Option<i64>,
    pub evidence: Option<f64>,
    pub quote_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Intent {
    pub id: String,
    pub quantity: f64,
    pub price: f64,
    pub order_id: Option<String>,
    pub terminal: bool,
    pub not_sent: bool,
    pub created_ms: i64,
    pub offset: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Group {
    pub id: String,
    pub symbol: String,
    pub long: bool,
    pub tick: f64,
    pub execution: String,
    pub basis: Basis,
    pub expires_ms: Option<i64>,
    pub revision: i64,
    pub relation: String,
    pub orders: Vec<Order>,
    pub parent: String,
    pub entry_done: bool,
    pub entry_limit: f64,
    pub uncertain_cancel: Option<String>,
    pub awaiting_fills: bool,
    pub winner: Option<usize>,
    // 试算、派发和写库草稿共享历史。只有追加或修订对应记录时才分离。
    pub exits: Arc<Vec<Intent>>,
    pub fills: Arc<Vec<pb::ConditionalFill>>,
    pub events: Arc<Vec<pb::ConditionalEvent>>,
    pub average: Option<f64>,
    pub opened: f64,
    pub closed: f64,
    // 清仓成交不属于条件退出，不能占用子单的限量，也不能伪造退出逐笔。
    pub cleared: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleared_today: Option<(String, f64)>,
    pub reason: String,
    pub clear_id: String,
    // 只在重启核对旧清仓时从账户成交表读取。不会随保护组写回，也不跨执行复用。
    #[serde(skip)]
    pub restored_clear: Option<f64>,
    pub clear_pending: bool,
    pub shortfall: Option<String>,
    pub exit_issue: Option<String>,
    pub unknown_send: bool,
    pub bound_key: String,
    pub price_since: i64,
    pub lots: ExitRules,
    pub assigned_today: Option<(String, f64)>,
    // 仅限制同一笔未发出的撤单重试。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_backoff: Option<(String, i64)>,
    pub cancel_rejected: bool,
}

pub fn fill_ms(time: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(time)
        .ok()
        .map(|t| t.timestamp_millis())
}

fn valid(n: f64) -> bool {
    n.is_finite() && n > 0.
}
pub fn aligned(n: f64, tick: f64) -> bool {
    valid(n) && valid(tick) && (n / tick - (n / tick).round()).abs() < 1e-7
}

// 只累计合约实际交易时间，保留信号的秒和毫秒。夜盘的收盘上限取所属交易日日盘。
fn deadline(rule: &Rule, market: MarketSchedule, symbol: &str, start: i64) -> Result<i64> {
    let invalid = || Error::invalid("无效的交易时间条件");
    if rule.at_ms.is_some() && rule.trading_minutes.is_some() {
        return Err(invalid());
    }
    let mut due = rule.at_ms.unwrap_or(i64::MAX);
    let from_us = start.checked_mul(1000).ok_or_else(invalid)?;
    if let Some(seconds) = rule.before_close_seconds {
        let close = day_close(market, symbol, from_us)? / 1000;
        due = due.min(close - i64::from(seconds) * 1000);
    }
    if let Some(minutes) = rule.trading_minutes {
        if !(1..=1440).contains(&minutes) || due <= start {
            return Err(invalid());
        }
        let cutoff = rule.before_close_seconds.map(|_| due * 1000);
        due = When::Minutes(minutes)
            .resolve(market, symbol, from_us, cutoff)?
            .due_us
            / 1000;
    }
    if due <= start || due == i64::MAX {
        return Err(invalid());
    }
    Ok(due)
}

pub struct Origin<'a> {
    pub now: i64,
    pub market: MarketSchedule,
    pub symbol: &'a str,
    pub long: bool,
    pub tick: f64,
    pub execution: &'a str,
    pub bound_key: &'a str,
    pub quantity: f64,
    pub position_price: Option<f64>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExitRules {
    pub step: f64,
    pub minimum: f64,
    pub maximum: Option<f64>,
    pub trade_n: u8,
    pub split: bool,
}

impl Order {
    pub(super) fn config(&self) -> &serde_json::Value {
        static DEFAULT: std::sync::LazyLock<serde_json::Value> = std::sync::LazyLock::new(
            || serde_json::json!({"method":"SINGLE-MAKER","params":{"price_strategy":"ACTIVE","close_order_type":"LIMIT"}}),
        );
        self.algorithm.as_ref().unwrap_or(&DEFAULT)
    }
}
impl ExitRules {
    // 合约规格可持久化，账户限额只在本次校验和拆单时使用。
    pub fn order_lots(&self) -> axile_accounting::engine::OrderLots {
        axile_accounting::engine::OrderLots {
            step: self.step,
            minimum: axile_accounting::sizing::QuantityMinimum {
                reduce: Some(self.minimum),
                ..Default::default()
            },
            max: self.maximum,
        }
    }
    pub fn slice(&self, total: f64, free: f64, cap: Option<u64>) -> Result<f64> {
        self.order_lots()
            .capped(cap)
            .next_close(total, free)
            .map_err(|e| {
                if free < total {
                    Error::unavailable(e.message)
                } else {
                    Error::invalid(e.message)
                }
            })
    }
}
impl Plan {
    pub fn prepare(self, ctx: Origin<'_>, lots: ExitRules, cap: Option<u64>) -> Result<Group> {
        lots.slice(ctx.quantity, ctx.quantity, cap)?;
        let start = self.signal_ms.unwrap_or(ctx.now);
        let attached = ctx.position_price.is_none();
        if self.id.trim().is_empty()
            || self.id.len() > 120
            || self.rules.is_empty()
            || self.rules.len() > 32
            || start <= 0
            || start > ctx.now
            || ctx.now - start > 31 * 86400_000
            || !valid(ctx.tick)
            || !valid(ctx.quantity)
            || self.expires_ms.is_some_and(|t| t <= ctx.now)
            || ctx.position_price.is_some_and(|p| !valid(p))
        {
            return Err(Error::invalid("条件单编号、数量、价格、信号或有效期无效"));
        }
        let mut orders = vec![];
        let mut exits = 0;
        let mut has_cancel = false;
        for (i, r) in self.rules.iter().enumerate() {
            if let Some(qty) = r.quantity {
                lots.slice(qty, qty, cap)?;
            }
            let timed = matches!(r.kind, Kind::ExitAt | Kind::CancelEntry);
            if r.quantity.is_some_and(|n| !valid(n) || n > ctx.quantity)
                || !match r.kind {
                    Kind::TakeProfit | Kind::StopLoss => {
                        r.ticks.is_some_and(|n| n > 0) && r.price.is_none()
                    }
                    Kind::Above | Kind::Below => {
                        r.price.is_some_and(|p| aligned(p, ctx.tick)) && r.ticks.is_none()
                    }
                    _ => r.price.is_none() && r.ticks.is_none(),
                }
                || timed
                    != (r.at_ms.is_some()
                        || r.trading_minutes.is_some()
                        || r.before_close_seconds.is_some())
            {
                return Err(Error::invalid("条件与价格、时间或保护数量不匹配"));
            }
            let due_ms = timed
                .then(|| deadline(r, ctx.market, ctx.symbol, start))
                .transpose()?;
            if attached && due_ms.is_some_and(|d| d <= ctx.now) {
                return Err(Error::invalid("主单已超过撤单或退出时间"));
            }
            if r.kind == Kind::CancelEntry {
                if !attached || has_cancel || r.quantity.is_some() || r.algorithm.is_some() {
                    return Err(Error::invalid("撤余单条件必须唯一且关联主单"));
                }
                has_cancel = true;
            } else {
                exits += 1;
            }
            orders.push(Order {
                id: format!("{}-{}", self.id, i + 1),
                kind: r.kind,
                algorithm: r.algorithm.clone(),
                state: if attached && r.kind != Kind::CancelEntry {
                    State::Waiting
                } else {
                    State::Monitoring
                },
                level: r.price,
                ticks: r.ticks,
                due_ms,
                quantity: r.quantity,
                triggered_ms: None,
                evidence: None,
                quote_ms: None,
            });
        }
        if exits == 0 {
            return Err(Error::invalid("缺少退出条件"));
        }
        let relation = match (attached, exits > 1) {
            (true, true) => "OTOCO",
            (true, false) => "OTO",
            (false, true) => "OCO",
            _ => "Single",
        };
        let mut g = Group {
            id: self.id,
            symbol: ctx.symbol.into(),
            long: ctx.long,
            tick: ctx.tick,
            execution: ctx.execution.into(),
            basis: self.basis,
            expires_ms: self.expires_ms,
            revision: 0,
            relation: relation.into(),
            orders,
            parent: String::new(),
            entry_done: !attached,
            entry_limit: ctx.quantity,
            uncertain_cancel: None,
            awaiting_fills: false,
            winner: None,
            exits: Default::default(),
            fills: Default::default(),
            events: Default::default(),
            average: ctx.position_price,
            opened: if attached { 0. } else { ctx.quantity },
            closed: 0.,
            cleared: 0.,
            cleared_today: None,
            reason: String::new(),
            clear_id: String::new(),
            restored_clear: None,
            clear_pending: false,
            shortfall: None,
            exit_issue: None,
            unknown_send: false,
            bound_key: ctx.bound_key.into(),
            price_since: ctx.now,
            lots,
            assigned_today: None,
            cancel_backoff: None,
            cancel_rejected: false,
        };
        g.log(ctx.now, "创建保护组");
        g.reprice(ctx.now);
        Ok(g)
    }
}
impl Group {
    pub fn log(&mut self, at: i64, msg: impl Into<String>) {
        Arc::make_mut(&mut self.events).push(pb::ConditionalEvent {
            at,
            message: msg.into(),
        })
    }
    pub fn active(&self) -> bool {
        self.orders.iter().any(|o| o.state.active())
    }
    // 撤余单只占用到主单终态和逐笔核清。已成交部分继续监控，等待真正的退出条件。
    pub fn taken(&self) -> bool {
        self.winner.is_some()
            || !self.clear_id.is_empty()
            || (!self.entry_done && self.uncertain_cancel.as_ref() == Some(&self.parent))
    }
    pub fn blocks_orders(&self, now: i64) -> bool {
        self.active() && (self.taken() || self.blocked() || self.cancel_due(now))
    }
    pub fn pending_reason(&self) -> Option<&str> {
        if self.awaiting_fills {
            Some("委托累计量与逐笔成交尚未核清")
        } else if self.cancel_rejected {
            Some("柜台拒绝撤单，请核对原委托，等待终态前不重复撤单")
        } else if self.uncertain_cancel.is_some() {
            Some("撤单结果未知，保留保护并禁止重复退出")
        } else if self.unknown_send {
            Some("报单结果未知，等待核对，禁止重发")
        } else if let Some(reason) = self.exit_issue.as_deref().or(self.shortfall.as_deref()) {
            Some(reason)
        } else if self.clear_pending {
            Some("整户清仓后仍有余量或在途，需核对清仓结果")
        } else {
            None
        }
    }
    pub fn blocked(&self) -> bool {
        !self.reason.is_empty() || self.pending_reason().is_some()
    }
    pub fn block(&mut self, now: i64, reason: impl Into<String>) {
        let msg = reason.into();
        if self.reason != msg {
            self.log(now, &msg)
        }
        self.reason = msg;
        if let Some(i) = self.winner {
            self.orders[i].state = State::Blocked
        }
    }
    // 同一执行腿可有多笔在途。逐笔核销，每个柜台编号只使用自己的授权量。
    pub(super) fn live_exits(&self) -> impl Iterator<Item = &Intent> {
        self.exits.iter().filter(|e| !e.terminal)
    }
    fn outstanding(&self, e: &Intent) -> f64 {
        let filled: f64 = self
            .fills
            .iter()
            .filter(|f| !f.opening && Some(&f.order_id) == e.order_id.as_ref())
            .map(|f| f.quantity)
            .sum();
        (e.quantity - filled).max(0.)
    }
    pub(super) fn pending(&self) -> f64 {
        self.live_exits().map(|e| self.outstanding(e)).sum()
    }
    pub(super) fn awaiting_report(&self) -> bool {
        self.unknown_send || self.awaiting_fills || self.uncertain_cancel.is_some()
    }
    // 对手方的终态、逐笔成交和撤单结果必须全部核清，持仓为零本身不足以结束保护。
    pub(super) fn settled(&self) -> bool {
        self.entry_done
            && self.reason.is_empty()
            && !self.awaiting_report()
            && self.live_exits().next().is_none()
    }
    fn reconciled(&self) -> bool {
        self.settled() && !self.blocked()
    }
    // 未触发的保护才能由来源撤销或到期。
    pub(super) fn releasable(&self) -> bool {
        self.winner.is_none() && self.clear_id.is_empty() && self.reconciled()
    }
    pub(super) fn begin_clear(&mut self, now: i64, run: &str) {
        self.clear_id = run.to_owned();
        self.restored_clear = None;
        self.clear_pending = false;
        self.log(now, format!("整户清仓接管 {run}"));
    }
    pub fn confirm_clear(&mut self, now: i64, held: Option<f64>) {
        if self.clear_id.is_empty() {
            return;
        }
        self.clear_pending = held.is_none();
        if self.clear_pending {
            return;
        }
        self.restored_clear = None;
        if held.is_some_and(|qty| qty > EPS) && self.allocated() > EPS {
            self.clear_id.clear();
            self.reprice(now);
            if !self.blocked() {
                self.log(now, "清仓结束后仍有同向持仓，恢复保护并重新核对可平数量");
            }
            // 清仓期间暂停了本组的时钟调度，交还余仓时立即补判已到期的规则。
            self.evaluate(now, None);
            return;
        }
        // 只消除已经由清仓解决的余量风险，不能覆盖回报冲突或未知发送。
        self.shortfall = None;
        self.exit_issue = None;
        self.finish(now, State::Invalidated, "已核实整户清仓结果");
    }
    // 只有账本核清终态，或引擎确认没有发出有效委托，才能释放在途量。
    pub(super) fn fail_exit(&mut self, now: i64, kind: SendFailure, why: &str) {
        if kind == SendFailure::Unknown {
            self.unknown_send = true;
            self.log(now, format!("退出发送待核对 · {why}"));
            return;
        }
        let Some(exit) = Arc::make_mut(&mut self.exits)
            .last_mut()
            .filter(|e| !e.terminal)
        else {
            return;
        };
        exit.terminal = true;
        exit.not_sent = true;
        if matches!(kind, SendFailure::Blocked { retryable: true }) {
            if let Some(i) = self.winner {
                self.orders[i].state = if self.closed > EPS {
                    State::Partial
                } else {
                    State::Triggered
                };
            }
            self.log(now, format!("退出未发出，等待重新校验 · {why}"));
            return;
        }
        let cause = if kind == SendFailure::Rejected {
            "柜台拒绝退出"
        } else {
            "退出未发出"
        };
        let msg = format!("{cause}，保留剩余风险 · {why}");
        self.log(now, &msg);
        self.exit_issue = Some(msg);
    }
    pub fn finish(&mut self, now: i64, state: State, why: &str) {
        let remaining = self.remaining();
        if !self.reconciled()
            || (self.winner.is_some() && remaining > EPS && self.clear_id.is_empty())
        {
            return;
        }
        if let Some(i) = self.winner.filter(|_| remaining <= EPS) {
            self.orders[i].state = State::Completed;
        }
        self.retire(state, None);
        self.log(now, why)
    }
    fn retire(&mut self, state: State, keep: Option<usize>) {
        for (i, o) in self.orders.iter_mut().enumerate() {
            if Some(i) != keep && o.state.active() {
                o.state = state;
            }
        }
    }
    pub(super) fn allocated(&self) -> f64 {
        (self.opened - self.closed - self.cleared).max(0.)
    }
    pub(super) fn remaining(&self) -> f64 {
        let target = self
            .winner
            .and_then(|i| self.orders[i].quantity)
            .unwrap_or(self.opened)
            .min(self.opened - self.cleared);
        (target - self.closed).max(0.)
    }
    fn reprice(&mut self, now: i64) {
        let Some(avg) = self.average else { return };
        let mut activated = false;
        let mut invalid = Vec::new();
        for o in &mut self.orders {
            if o.state == State::Waiting {
                o.state = State::Monitoring;
                activated = true
            }
            if o.state != State::Monitoring
                && !(o.state == State::Blocked && o.level.is_none() && self.winner.is_none())
            {
                continue;
            }
            if let Some(n) = o.ticks {
                let above = (o.kind == Kind::TakeProfit) == self.long;
                let units = avg / self.tick;
                let threshold = if above {
                    (units - 1e-8).ceil() + f64::from(n)
                } else {
                    (units + 1e-8).floor() - f64::from(n)
                };
                let level = threshold * self.tick;
                if aligned(level, self.tick) {
                    o.level = Some(level);
                    o.state = State::Monitoring;
                } else {
                    if o.state != State::Blocked {
                        invalid.push(o.id.clone());
                    }
                    o.level = None;
                    o.state = State::Blocked;
                }
            }
        }
        if activated {
            self.log(now, "首笔成交，保护已激活")
        }
        for id in invalid {
            self.log(now, format!("{id} 相对保护价无效，仅暂停该子单"));
        }
    }
    // 账本已验证成交数量和价格，这里只约束本组获准认领的份额。
    pub(super) fn fill(&mut self, now: i64, f: pb::ConditionalFill) -> bool {
        let limit = if f.opening {
            self.entry_limit - self.opened
        } else {
            self.live_exits()
                .find(|e| e.order_id.as_ref() == Some(&f.order_id))
                .map_or(0., |e| self.outstanding(e))
                .min(self.allocated())
        };
        if f.quantity > limit + EPS {
            self.block(now, "成交数量超过保护组授权");
            return false;
        }
        if f.opening {
            self.price_since = self.price_since.max(fill_ms(&f.time).unwrap_or(now));
            self.average = Some(
                (self.average.unwrap_or_default() * self.opened + f.price * f.quantity)
                    / (self.opened + f.quantity),
            );
            self.opened += f.quantity;
        } else {
            self.closed += f.quantity;
        }
        let opening = f.opening;
        let kind = if opening { "主单" } else { "退出" };
        self.log(
            now,
            format!("{kind}成交 {} × {} · {}", f.quantity, f.price, f.trade_id),
        );
        Arc::make_mut(&mut self.fills).push(f);
        if opening {
            self.reprice(now);
        }
        true
    }
    pub(super) fn entry_terminal(&mut self, now: i64) {
        self.entry_done = true;
        for o in &mut self.orders {
            if o.kind == Kind::CancelEntry && o.state.active() {
                o.state = if o.triggered_ms.is_some() {
                    State::Completed
                } else {
                    State::Invalidated
                }
            }
        }
        self.log(now, "主单终态与逐笔已核清");
        if self.opened <= EPS {
            self.finish(now, State::Expired, "主单零成交，不激活保护")
        }
    }
    // 数量缺口可以阻止新的平仓，但不应阻止锁定触发、撤销自己的剩余开仓。
    pub(super) fn can_monitor(&self) -> bool {
        self.active() && self.clear_id.is_empty() && self.reason.is_empty()
    }
    // 撤余、退出与过期共用账户时钟。未成交的定时退出到点也要撤销主单。
    pub(super) fn deadline(&self) -> Option<i64> {
        if self.winner.is_some() || !self.can_monitor() {
            return None;
        }
        self.orders
            .iter()
            .filter(|o| matches!(o.state, State::Monitoring | State::Waiting))
            .filter_map(|o| o.due_ms)
            .chain(self.expires_ms)
            .min()
    }

    pub fn evaluate(&mut self, now: i64, quote: Option<(i64, f64)>) {
        if let Some(next) = self.decision(now, quote) {
            *self = next;
        }
    }

    // 推送与回放共用一次判定。未命中时不复制历史成交、退出委托和日志。
    pub fn decision(&self, now: i64, quote: Option<(i64, f64)>) -> Option<Self> {
        if !self.can_monitor()
            || self.winner.is_some()
            || quote.is_some_and(|(stamp, _)| stamp < self.price_since)
        {
            return None;
        }
        if self.expires_ms.is_some_and(|t| now >= t) {
            if !self.releasable() {
                return None;
            }
            let mut next = self.clone();
            next.finish(now, State::Expired, "保护有效期结束");
            return Some(next);
        }
        let price = quote.map(|(_, price)| price);
        let mut decision = None;
        let mut winner = None;
        for (i, o) in self.orders.iter().enumerate() {
            if o.state != State::Monitoring {
                continue;
            }
            let hit = if let Some(t) = o.due_ms {
                now >= t
            } else if let (Some(p), Some(level)) = (price, o.level) {
                let above = match o.kind {
                    Kind::TakeProfit => self.long,
                    Kind::StopLoss => !self.long,
                    Kind::Above => true,
                    _ => false,
                };
                if above {
                    p >= level - self.tick * 1e-8
                } else {
                    p <= level + self.tick * 1e-8
                }
            } else {
                false
            };
            if !hit {
                continue;
            }
            let next = decision.get_or_insert_with(|| self.clone());
            let order = &mut next.orders[i];
            order.state = State::Triggered;
            order.triggered_ms = Some(now);
            order.evidence = price;
            order.quote_ms = quote.map(|(stamp, _)| stamp);
            next.log(now, format!("{} 已触发", o.id));
            // 同帧保留全部命中证据，止损优先，其次定时退出，再按声明顺序。
            let priority = match o.kind {
                Kind::CancelEntry => continue,
                Kind::StopLoss => 0,
                Kind::ExitAt => 1,
                _ => 2,
            };
            if winner.is_none_or(|(best, _)| priority < best) {
                winner = Some((priority, i));
            }
        }
        let mut next = decision?;
        if let Some((_, i)) = winner {
            next.winner = Some(i);
            next.retire(State::Invalidated, next.winner);
        }
        Some(next)
    }
    pub(super) fn ready_to_act(&self) -> bool {
        self.can_monitor() && !self.awaiting_report()
    }
    // 只有尚能报撤单的组需要重试。结果未知等账本，明确拒绝的退出不自动重报。
    pub(super) fn dispatch_at(&self, now: i64) -> Option<i64> {
        if self.cancel_due(now) {
            return self.ready_to_act().then(|| {
                self.cancel_backoff
                    .as_ref()
                    .filter(|(id, _)| id == &self.parent)
                    .map_or(now, |(_, until)| *until)
            });
        }
        self.winner
            .filter(|_| self.can_monitor() && self.reconciled() && self.remaining() > EPS)
            .map(|_| {
                self.exits
                    .last()
                    .filter(|e| e.not_sent)
                    .map_or(now, |e| e.created_ms + 5000)
            })
    }
    pub fn cancel_due(&self, now: i64) -> bool {
        !self.entry_done
            && (self.winner.is_some()
                || self.expires_ms.is_some_and(|t| t <= now)
                || self.orders.iter().any(|o| match o.kind {
                    Kind::CancelEntry => o.triggered_ms.is_some(),
                    Kind::ExitAt => o.due_ms.is_some_and(|d| d <= now),
                    _ => false,
                }))
    }
    pub(super) fn record_exit_id(&mut self, id: &str, now: i64) -> Result<()> {
        let e = Arc::make_mut(&mut self.exits)
            .last_mut()
            .ok_or_else(|| Error::unavailable("退出意图丢失"))?;
        match e.order_id.as_deref() {
            Some(old) if old != id => return Err(Error::unavailable("退出委托编号冲突")),
            Some(_) => return Ok(()),
            None => e.order_id = Some(id.into()),
        }
        self.log(now, format!("退出委托 {id}"));
        Ok(())
    }

    pub fn reserve(&mut self, now: i64, sub: &Submission) -> Result<String> {
        let (qty, price) = (sub.quantity, sub.price);
        let idx = self
            .winner
            .filter(|_| self.entry_done && self.can_monitor() && !self.blocked())
            .ok_or_else(|| Error::unavailable("当前保护组不可平仓"))?;
        if !valid(qty)
            || qty + self.pending() > self.remaining() + EPS
            || (!sub.market && !aligned(price, self.tick))
        {
            return Err(Error::unavailable("平仓意图已占用或超出保护量"));
        }
        let id = format!("{}:{}", self.orders[idx].id, self.exits.len() + 1);
        Arc::make_mut(&mut self.exits).push(Intent {
            id: id.clone(),
            quantity: qty,
            price,
            order_id: None,
            terminal: false,
            not_sent: false,
            created_ms: now,
            offset: sub.offset.into(),
        });
        self.orders[idx].state = State::Executing;

        self.log(now, format!("退出意图 {id} · {qty} × {price}"));
        Ok(id)
    }
}

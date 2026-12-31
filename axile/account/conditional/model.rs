//! 纯状态机。所有时间由账户传入，状态转移本身不访问数据库或柜台。
use super::{pb, Error, Result, SendFailure};
use axile_accounting::{
    china_futures,
    market::{MarketSchedule, ProductSession},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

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
    pub state: State,
    pub level: Option<f64>,
    pub ticks: Option<u32>,
    pub due_ms: Option<i64>,
    pub quantity: Option<f64>,
    pub triggered_ms: Option<i64>,
    pub evidence: Option<f64>,
    #[serde(default)]
    pub quote_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Intent {
    pub id: String,
    pub quantity: f64,
    pub price: f64,
    pub order_id: Option<String>,
    pub terminal: bool,
    #[serde(default)]
    pub not_sent: bool,
    pub created_ms: i64,
    #[serde(default)]
    pub offset: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Group {
    pub id: String,
    pub symbol: String,
    pub long: bool,
    pub tick: f64,
    pub execution: String,
    #[serde(default)]
    pub resident: bool,
    pub source: String,
    pub basis: Basis,
    pub expires_ms: Option<i64>,
    pub revision: i64,
    pub relation: String,
    pub orders: Vec<Order>,
    pub parent: String,
    pub entry_done: bool,
    pub entry_limit: f64,
    pub cancel_sent: BTreeSet<String>,
    pub uncertain_cancel: Option<String>,
    pub awaiting_fills: bool,
    pub winner: Option<usize>,
    pub exits: Vec<Intent>,
    pub fills: Vec<pb::ConditionalFill>,
    pub events: Vec<pb::ConditionalEvent>,
    pub average: Option<f64>,
    pub opened: f64,
    pub closed: f64,
    // 清仓成交不属于条件退出，不能占用子单的限量，也不能伪造退出逐笔。
    #[serde(default)]
    pub cleared: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleared_today: Option<(String, f64)>,
    pub remaining: f64,
    pub pending: f64,
    pub reason: String,
    pub clear_id: String,
    // 只在重启核对旧清仓时从账户成交表读取。不会随保护组写回，也不跨执行复用。
    #[serde(skip)]
    pub restored_clear: Option<f64>,
    #[serde(default)]
    pub clear_pending: bool,
    #[serde(default)]
    pub shortfall: Option<String>,
    #[serde(default)]
    pub exit_issue: Option<String>,
    #[serde(default)]
    pub unknown_send: bool,
    pub state: String,
    pub bound_key: String,
    #[serde(default, alias = "takeover", deserialize_with = "read_takeovers")]
    pub takeovers: BTreeSet<String>,
    #[serde(default)]
    pub price_since: i64,
    #[serde(default)]
    pub imported: bool,
    #[serde(default)]
    pub lots: Option<ExitRules>,
    #[serde(default)]
    pub assigned_today: Option<(String, f64)>,
    // 仅限制同一笔未发出的撤单重试。旧快照的 retry_cancel 只有提示文本，恢复后按账本重新路由。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_backoff: Option<(String, i64)>,
    #[serde(default)]
    pub cancel_rejected: bool,
}

// 旧版只记录首次接管的单轮任务。恢复后原编号和后续接管一起归档。
fn read_takeovers<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<BTreeSet<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum History {
        One(String),
        Many(BTreeSet<String>),
    }
    Ok(match History::deserialize(d)? {
        History::One(id) => [id].into_iter().filter(|id| !id.is_empty()).collect(),
        History::Many(ids) => ids,
    })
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
    let windows = market.windows(|_| false);
    let point = |ms: i64| crate::runtime::clock::local(ms * 1000);
    if let Some(seconds) = rule.before_close_seconds {
        let end = match market {
            MarketSchedule::CnFutures => china_futures::scope(symbol)
                .and_then(|(_, _, w)| w.iter().filter(|(s, _)| *s < 1260).map(|(_, e)| *e).max()),
            MarketSchedule::CnStock => Some(900),
            _ => None,
        }
        .ok_or_else(invalid)?;
        let session = market.market_session(point(start), &windows);
        let close = session
            .day
            .and_hms_opt((end / 60).into(), (end % 60).into(), 0)
            .unwrap()
            .and_local_timezone(*point(start).offset())
            .unwrap()
            .timestamp_millis();
        due = due.min(close - i64::from(seconds) * 1000);
    }
    if let Some(minutes) = rule.trading_minutes {
        if !(1..=1440).contains(&minutes) {
            return Err(invalid());
        }
        let mut ms = start;
        let mut left = i64::from(minutes) * 60_000;
        while left > 0 && ms < due {
            if ms - start > 31 * 86400_000 {
                return Err(invalid());
            }
            let now = point(ms);
            match market
                .market_session(now, &windows)
                .product_session(symbol, now)
                .map_err(Error::invalid)?
            {
                ProductSession::Open(end) => {
                    let span = end.map_or(left, |end| left.min(end * 1000 - ms));
                    if span <= 0 {
                        return Err(invalid());
                    }
                    left -= span;
                    ms += span;
                }
                ProductSession::Closed => ms += 60_000 - ms.rem_euclid(60_000),
            }
        }
        due = due.min(ms);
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
    pub resident: bool,
    pub source: &'a str,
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

impl ExitRules {
    // 合约规格可持久化，账户限额只在本次校验和拆单时使用。
    pub fn slice(&self, total: f64, free: f64, cap: Option<u64>) -> Result<f64> {
        if !aligned(total, self.step) || total + EPS < self.minimum {
            return Err(Error::invalid("退出数量不符合最小数量或交易步长"));
        }
        let maximum = self
            .maximum
            .unwrap_or(total)
            .min(cap.map_or(total, |n| n as f64));
        let max_steps = (maximum / self.step + EPS).floor();
        let min_steps = (self.minimum / self.step - EPS).ceil().max(1.);
        let units = (total / self.step).round();
        let available = (free / self.step + EPS).floor().min(max_steps).min(units);
        if available < min_steps {
            return Err(Error::unavailable("本组可平量不足最小数量"));
        }
        let more = ((units - available) / max_steps).ceil();
        let send = available.min(units - more * min_steps);
        if send < min_steps {
            return Err(Error::invalid("退出拆分尾量不足"));
        }
        Ok((send * self.step).min(total))
    }
    fn check(&self, plan: &Plan, quantity: f64, cap: Option<u64>) -> Result<()> {
        for q in std::iter::once(quantity).chain(plan.rules.iter().filter_map(|r| r.quantity)) {
            self.slice(q, q, cap)?;
        }
        Ok(())
    }
}
impl Plan {
    pub fn prepare(self, ctx: Origin<'_>, lots: ExitRules, cap: Option<u64>) -> Result<Group> {
        lots.check(&self, ctx.quantity, cap)?;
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
                if !attached || has_cancel || r.quantity.is_some() {
                    return Err(Error::invalid("撤余单条件必须唯一且关联主单"));
                }
                has_cancel = true;
            } else {
                exits += 1;
            }
            orders.push(Order {
                id: format!("{}-{}", self.id, i + 1),
                kind: r.kind,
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
            resident: ctx.resident,
            source: ctx.source.into(),
            basis: self.basis,
            expires_ms: self.expires_ms,
            revision: 0,
            relation: relation.into(),
            orders,
            parent: String::new(),
            entry_done: !attached,
            entry_limit: ctx.quantity,
            cancel_sent: BTreeSet::new(),
            uncertain_cancel: None,
            awaiting_fills: false,
            winner: None,
            exits: vec![],
            fills: vec![],
            events: vec![],
            average: ctx.position_price,
            opened: if attached { 0. } else { ctx.quantity },
            closed: 0.,
            cleared: 0.,
            cleared_today: None,
            remaining: 0.,
            pending: 0.,
            reason: String::new(),
            clear_id: String::new(),
            restored_clear: None,
            clear_pending: false,
            shortfall: None,
            exit_issue: None,
            unknown_send: false,
            state: if attached { "pending" } else { "active" }.into(),
            bound_key: ctx.bound_key.into(),
            takeovers: BTreeSet::new(),
            imported: false,
            price_since: ctx.now,
            lots: Some(lots),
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
        self.events.push(pb::ConditionalEvent {
            at,
            message: msg.into(),
        })
    }
    pub fn active(&self) -> bool {
        self.state != "closed"
    }
    // 撤余单只占用到主单终态和逐笔核清。已成交部分继续监控，等待真正的退出条件。
    pub fn taken(&self) -> bool {
        self.winner.is_some()
            || !self.clear_id.is_empty()
            || (!self.entry_done && self.cancel_sent.contains(&self.parent))
    }
    // 原调仓任务不能恢复，撤单记录也要保留用于防重。
    pub fn took_over(&self) -> bool {
        self.taken() || !self.cancel_sent.is_empty() || !self.takeovers.is_empty()
    }
    pub fn record_takeover(&mut self, now: i64, run: Option<&str>) {
        // 同一组可能先撤主单余量，再在另一次调仓中止损。清仓有独立的交接流程。
        if self.active() && self.clear_id.is_empty() && (self.taken() || self.cancel_due(now)) {
            if let Some(run) = run {
                self.takeovers.insert(run.to_owned());
            }
        }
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
        self.state = "blocked".into();
        if let Some(i) = self.winner {
            self.orders[i].state = State::Blocked
        }
    }
    // 对手方的终态、逐笔成交和撤单结果必须全部核清，持仓为零本身不足以结束保护。
    pub(super) fn settled(&self) -> bool {
        self.entry_done
            && self.reason.is_empty()
            && !self.unknown_send
            && !self.awaiting_fills
            && self.uncertain_cancel.is_none()
            && self.pending <= EPS
            && self.exits.iter().all(|e| {
                e.terminal && (e.not_sent || e.order_id.as_ref().is_some_and(|id| !id.is_empty()))
            })
    }
    pub fn reconciled(&self) -> bool {
        self.settled() && !self.blocked()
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
        self.clear_pending = held.is_none() || !self.settled();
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
            return;
        }
        // 只消除已经由清仓解决的余量风险，不能覆盖回报冲突或未知发送。
        self.shortfall = None;
        self.exit_issue = None;
        self.finish(now, State::Invalidated, "已核实整户清仓结果");
    }
    pub(super) fn failed_exit(&mut self, now: i64, kind: SendFailure, why: &str) {
        if kind == SendFailure::Unknown {
            self.unknown_send = true;
            self.log(now, format!("退出发送待核对 · {why}"));
        } else if let Some(e) = self.exits.last_mut().filter(|e| !e.terminal) {
            e.terminal = true;
            e.not_sent = true;
            self.pending = 0.;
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
    }
    pub fn finish(&mut self, now: i64, state: State, why: &str) {
        if !self.reconciled()
            || (self.winner.is_some() && self.remaining > EPS && self.clear_id.is_empty())
        {
            return;
        }
        for (i, o) in self.orders.iter_mut().enumerate() {
            if o.state.active() {
                o.state = if self.winner == Some(i) && self.remaining <= EPS {
                    State::Completed
                } else {
                    state
                };
            }
        }
        self.state = "closed".into();
        self.remaining = 0.;
        self.reason.clear();
        self.pending = 0.;
        self.log(now, why)
    }
    pub(super) fn allocated(&self) -> f64 {
        (self.opened - self.closed - self.cleared).max(0.)
    }
    fn quantity(&self) -> f64 {
        self.winner
            .and_then(|i| self.orders[i].quantity)
            .unwrap_or(self.opened)
            .min(self.opened - self.cleared)
    }
    fn reprice(&mut self, now: i64) {
        self.remaining = (self.quantity() - self.closed).max(0.);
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
            if self.reason.is_empty() {
                self.state = "active".into();
            }
            self.log(now, "首笔成交，保护已激活")
        }
        for id in invalid {
            self.log(now, format!("{id} 相对保护价无效，仅暂停该子单"));
        }
    }
    pub fn fill(&mut self, now: i64, f: pb::ConditionalFill) {
        if let Some(previous) = self
            .fills
            .iter()
            .find(|p| p.trade_id == f.trade_id && p.order_id == f.order_id)
        {
            if previous.quantity != f.quantity
                || previous.price != f.price
                || previous.opening != f.opening
            {
                self.block(now, "同一成交回报内容冲突")
            }
            return;
        }
        if !valid(f.quantity)
            || !valid(f.price)
            || f.trade_id.is_empty()
            || (if f.opening {
                self.opened + f.quantity > self.entry_limit + EPS
            } else {
                f.quantity > self.allocated() + EPS
            })
        {
            self.block(now, "成交身份或数量异常");
            return;
        }
        if f.opening {
            self.price_since = self.price_since.max(fill_ms(&f.time).unwrap_or(now));
            self.average = Some(
                (self.average.unwrap_or_default() * self.opened + f.price * f.quantity)
                    / (self.opened + f.quantity),
            );
            self.opened += f.quantity;
        } else {
            self.closed += f.quantity
        }
        self.log(
            now,
            format!(
                "{}成交 {} × {} · {}",
                if f.opening { "主单" } else { "退出" },
                f.quantity,
                f.price,
                f.trade_id
            ),
        );
        self.fills.push(f);
        self.reprice(now);
    }
    pub fn entry_terminal(&mut self, now: i64) {
        if self.entry_done {
            return;
        }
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
    fn can_monitor(&self) -> bool {
        self.active() && self.clear_id.is_empty() && self.reason.is_empty() && !self.imported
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
            if !self.entry_done {
                return None;
            }
            let mut next = self.clone();
            next.finish(now, State::Expired, "保护有效期结束");
            return Some(next);
        }
        let price = quote.map(|(_, price)| price);
        let mut decision = None;
        let mut hits = Vec::new();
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
            if o.kind != Kind::CancelEntry {
                hits.push(i);
            }
        }
        let mut next = decision?;
        // 同一个采样点保留全部命中证据。止损优先，其次定时退出，再按声明顺序。
        if let Some(i) = hits.into_iter().min_by_key(|&i| match self.orders[i].kind {
            Kind::StopLoss => 0,
            Kind::ExitAt => 1,
            _ => 2,
        }) {
            next.winner = Some(i);
            next.state = "exiting".into();
            for (n, other) in next.orders.iter_mut().enumerate() {
                if n != i && other.state.active() {
                    other.state = State::Invalidated
                }
            }
            next.reprice(now);
        }
        Some(next)
    }
    pub(super) fn ready_to_act(&self) -> bool {
        self.can_monitor()
            && !self.unknown_send
            && !self.awaiting_fills
            && self.uncertain_cancel.is_none()
    }
    pub fn can_dispatch(&self, now: i64) -> bool {
        if !self.ready_to_act() {
            return false;
        }
        self.cancel_due(now)
            || (!self.blocked()
                && self.winner.is_some()
                && self.exits.iter().all(|e| e.terminal)
                && !self
                    .exits
                    .last()
                    .is_some_and(|e| e.not_sent && now - e.created_ms < 5000))
    }
    pub fn cancel_due(&self, now: i64) -> bool {
        !self.entry_done
            && (self.winner.is_some()
                || self.expires_ms.is_some_and(|t| t <= now)
                || self
                    .orders
                    .iter()
                    .any(|o| o.kind == Kind::CancelEntry && o.triggered_ms.is_some())
                || self
                    .orders
                    .iter()
                    .any(|o| o.kind == Kind::ExitAt && o.due_ms.is_some_and(|d| d <= now)))
    }
    pub fn reserve(&mut self, now: i64, qty: f64, price: f64) -> Result<String> {
        let idx = self.winner.ok_or_else(|| Error::invalid("尚未触发"))?;
        if !self.active()
            || self.blocked()
            || !self.entry_done
            || !self.clear_id.is_empty()
            || self.exits.iter().any(|x| !x.terminal)
            || !valid(qty)
            || qty > self.remaining + EPS
            || !aligned(price, self.tick)
        {
            return Err(Error::unavailable("平仓意图已占用或超出保护量"));
        }
        let id = format!("{}:{}", self.orders[idx].id, self.exits.len() + 1);
        self.exits.push(Intent {
            id: id.clone(),
            quantity: qty,
            price,
            order_id: None,
            terminal: false,
            not_sent: false,
            created_ms: now,
            offset: String::new(),
        });
        self.orders[idx].state = State::Executing;
        self.pending = qty;
        self.log(now, format!("退出意图 {id} · {qty} × {price}"));
        Ok(id)
    }
}

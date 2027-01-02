//! 账户核实的开仓、减仓和清仓份额与待认领决定。
use super::*;
use crate::runtime::conditional::{Rules, Subject};
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct Share {
    #[serde(skip)]
    pub cursor: Option<axile_accounting::resident::FillCursor>,
    pub quantity: f64,
    pub created_ms: i64,
    pub offset: String,
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct Group {
    #[serde(skip)]
    pub cursor: Option<axile_accounting::resident::FillCursor>,
    pub id: String,
    pub symbol: String,
    pub long: bool,
    pub tick: f64,
    pub execution: String,
    pub revision: i64,
    #[serde(flatten, deserialize_with = "read_rules")]
    pub rules: Rules,
    pub parent: String,
    #[serde(default)]
    pub entry_key: String,
    pub entry_done: bool,
    pub entry_limit: f64,
    pub uncertain_cancel: Option<String>,
    pub awaiting_fills: bool,
    #[serde(default, rename = "winner", skip_serializing)]
    legacy_winner: Option<usize>,
    // 仅保留待核销的保护份额。委托历史从账户按归属读取。
    pub reserved: std::collections::BTreeMap<String, Share>,
    pub exit_seq: u64,
    pub fills: Arc<Vec<pb::ConditionalFill>>,
    pub events: Arc<Vec<pb::ConditionalEvent>>,
    pub average: Option<f64>,
    pub opened: f64,
    pub closed: f64,
    // 清仓成交不属于条件退出，不能占用子单的限量，也不能伪造退出逐笔。
    pub cleared: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reduced_today: Option<(String, f64)>,
    pub reason: String,
    pub clear_id: String,
    // 只在重启核对旧清仓时从账户成交表读取。不会随保护组写回，也不跨执行复用。
    #[serde(skip)]
    pub restored_clear: Option<f64>,
    pub clear_pending: bool,
    pub shortfall: Option<String>,
    pub exit_issue: Option<String>,
    pub bound_key: String,
    pub price_since: i64,
    pub trade_n: u8,
    pub split: bool,
    pub assigned_today: Option<(String, f64)>,
}

// 旧库将条件与账户份额放在同一层。flatten 缓冲的高精度 JSON 数字
// 要先还原为 JSON Number，才能无损读回小数价格和数量。
fn read_rules<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Rules, D::Error> {
    serde_json::from_value(serde_json::Value::deserialize(d)?).map_err(serde::de::Error::custom)
}

pub fn fill_ms(time: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(time)
        .ok()
        .map(|t| t.timestamp_millis())
}

impl Plan {
    pub(super) fn prepare(
        self,
        account: &Account,
        owner: &str,
        symbol: &str,
        tick: f64,
        rules: CloseRules,
        source: Protection<'_>,
    ) -> Result<Group> {
        let (long, quantity, average, key) = match source {
            Protection::Entry(key, sub) => (sub.buy, sub.quantity, None, key),
            Protection::Position(long, quantity, price) => (long, quantity, Some(price), ""),
        };
        let now = account.clock.ms();
        let lots = rules.lots.capped(account.order_cap(symbol)?);
        let check = |qty| {
            lots.next_close(qty, qty)
                .map_err(|e| Error::invalid(e.message))
        };
        check(quantity)?;
        let conditions = self.compile(
            account.market_schedule,
            symbol,
            tick,
            quantity,
            average,
            now,
        )?;
        for qty in self.rules.iter().filter_map(|r| r.quantity) {
            check(qty)?;
        }
        let mut g = Group {
            cursor: None,
            id: self.id,
            symbol: symbol.into(),
            long,
            tick,
            execution: owner.into(),
            revision: 0,
            rules: conditions,
            parent: String::new(),
            entry_key: key.into(),
            entry_done: average.is_some(),
            entry_limit: quantity,
            uncertain_cancel: None,
            awaiting_fills: false,
            legacy_winner: None,
            reserved: Default::default(),
            exit_seq: 0,
            fills: Default::default(),
            events: Default::default(),
            average,
            opened: if average.is_none() { 0. } else { quantity },
            closed: 0.,
            cleared: 0.,
            reduced_today: None,
            reason: String::new(),
            clear_id: String::new(),
            restored_clear: None,
            clear_pending: false,
            shortfall: None,
            exit_issue: None,
            bound_key: account.key.clone(),
            price_since: now,
            trade_n: rules.trade_n,
            split: rules.split,
            assigned_today: None,
        };
        g.log(now, "创建保护组");
        g.reprice(now);
        Ok(g)
    }
}
impl Group {
    fn subject(&self) -> Subject<'_> {
        Subject {
            group: &self.id,
            source: &self.execution,
            symbol: &self.symbol,
            long: self.long,
            tick: self.tick,
            parent: &self.parent,
        }
    }

    pub(super) fn restore_intent(&mut self) -> Result<()> {
        let conflict = || Error::unavailable(format!("保护组 {} 缺少一致的退出依据", self.id));
        let winner = self.legacy_winner.take().or_else(|| self.rules.winner());
        if self.rules.orders.is_empty()
            || self.rules.orders.iter().enumerate().any(|(i, o)| {
                o.id != format!("{}-{}", self.id, i + 1)
                    || o.kind != Kind::CancelEntry
                        && o.state == State::Triggered
                        && Some(i) != winner
            })
        {
            return Err(conflict());
        }
        if let Some(i) = winner {
            let order = self
                .rules
                .orders
                .get(i)
                .filter(|o| {
                    o.kind != Kind::CancelEntry
                        && matches!(
                            o.state,
                            State::Triggered
                                | State::Blocked
                                | State::Completed
                                | State::Invalidated
                        )
                })
                .ok_or_else(conflict)?;
            let mut expected = self.subject().proposal(order).ok_or_else(conflict)?;
            if let Some(intent) = &mut self.rules.intent {
                if intent.id == format!("{}:1", order.id) {
                    expected.id.clone_from(&intent.id);
                    if intent.source.is_empty() && intent.rule_id.is_empty() {
                        intent.source.clone_from(&self.execution);
                        intent.rule_id.clone_from(&order.id);
                    }
                }
                if *intent != expected {
                    return Err(conflict());
                }
            } else {
                self.rules.intent = Some(expected);
            }
        } else if self.rules.intent.is_some() {
            return Err(conflict());
        }
        let cancel = self
            .rules
            .orders
            .iter()
            .find(|o| o.kind == Kind::CancelEntry)
            .and_then(|o| self.subject().proposal(o));
        if let Some(saved) = &self.rules.cancel {
            if self.parent.is_empty()
                || !(cancel.as_ref() == Some(saved)
                    || self.rules.expires_ms.is_some_and(|at| {
                        at <= saved.triggered_ms
                            && *saved == self.subject().expiry(saved.triggered_ms)
                    }))
            {
                return Err(conflict());
            }
        } else if self.rules.intent.is_none() && !self.entry_done {
            self.rules.cancel = cancel;
        }
        Ok(())
    }

    pub(super) fn check_successor(&self, next: &Self) -> Result<()> {
        if self.long != next.long
            || self.tick != next.tick
            || self.bound_key != next.bound_key
            || self.entry_key != next.entry_key
            || self.entry_limit != next.entry_limit
            || (!self.parent.is_empty() && self.parent != next.parent)
            || self.rules.intent.is_some() && self.rules.intent != next.rules.intent
            || self.rules.cancel.is_some() && self.rules.cancel != next.rules.cancel
            || !next.fills.starts_with(&self.fills)
            || self.opened > next.opened
            || self.closed > next.closed
            || self.cleared > next.cleared
            || self.exit_seq > next.exit_seq
        {
            return Err(Error::unavailable(format!(
                "保护组 {} 的待提交决定与原记录冲突",
                self.id
            )));
        }
        Ok(())
    }

    pub fn log(&mut self, at: i64, msg: impl Into<String>) {
        Arc::make_mut(&mut self.events).push(pb::ConditionalEvent {
            at,
            message: msg.into(),
        })
    }
    pub fn active(&self) -> bool {
        self.rules.orders.iter().any(|o| o.state.active())
    }
    pub fn pending_reason(&self) -> Option<&str> {
        if self.awaiting_fills {
            Some("委托累计量与逐笔成交尚未核清")
        } else if self.uncertain_cancel.is_some() {
            Some("等待原委托终态和撤中成交，禁止重复撤单")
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
        if let Some(i) = self.rules.winner() {
            self.rules.orders[i].state = State::Blocked
        }
    }
    pub(super) fn pending(&self) -> f64 {
        self.reserved.values().map(|s| s.quantity).sum()
    }
    pub(super) fn awaiting_report(&self) -> bool {
        self.awaiting_fills || self.uncertain_cancel.is_some()
    }
    // 对手方的终态、逐笔成交和撤单结果必须全部核清，持仓为零本身不足以结束保护。
    pub(super) fn settled(&self) -> bool {
        self.entry_done
            && self.reason.is_empty()
            && !self.awaiting_report()
            && self.reserved.is_empty()
    }
    fn reconciled(&self) -> bool {
        self.settled() && !self.blocked()
    }
    // 未触发的保护才能由来源撤销或到期。
    pub(super) fn releasable(&self) -> bool {
        self.rules.intent.is_none() && self.clear_id.is_empty() && self.reconciled()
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
    pub fn finish(&mut self, now: i64, state: State, why: &str) {
        let remaining = self.remaining();
        if !self.reconciled()
            || (self.rules.intent.is_some() && remaining > EPS && self.clear_id.is_empty())
        {
            return;
        }
        if let Some(i) = self
            .rules
            .winner()
            .filter(|_| remaining <= EPS && self.clear_id.is_empty())
        {
            self.rules.orders[i].state = State::Completed;
        }
        self.rules.retire(state);
        self.log(now, why)
    }
    pub(super) fn allocated(&self) -> f64 {
        (self.opened - self.closed - self.cleared).max(0.)
    }
    pub(super) fn remaining(&self) -> f64 {
        let target = self
            .rules
            .intent
            .as_ref()
            .and_then(|intent| intent.quantity)
            .unwrap_or(self.opened)
            .min(self.opened - self.cleared);
        (target - self.closed).max(0.)
    }
    fn reprice(&mut self, now: i64) {
        if let Some(avg) = self.average {
            for event in self.rules.activate(self.long, self.tick, avg) {
                self.log(now, event);
            }
        }
    }
    // 账本已验证成交数量和价格，这里只约束本组获准认领的份额。
    pub(super) fn fill(&mut self, now: i64, f: pb::ConditionalFill) -> bool {
        let limit = if f.opening {
            self.entry_limit - self.opened
        } else {
            self.allocated()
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
            self.reprice(now);
        } else {
            self.closed += f.quantity;
        }
        Arc::make_mut(&mut self.fills).push(f);
        true
    }
    pub(super) fn entry_terminal(&mut self, now: i64) {
        self.uncertain_cancel = None;
        self.entry_done = true;
        self.rules.close_parent();
        self.log(now, "主单终态与逐笔已核清");
        if self.opened <= EPS {
            self.finish(now, State::Expired, "主单零成交，不激活保护")
        }
    }
    // 数量缺口可以阻止新的平仓，但不应阻止锁定触发、撤销自己的剩余开仓。
    pub(super) fn can_monitor(&self) -> bool {
        self.active() && self.clear_id.is_empty() && self.reason.is_empty()
    }
    pub(super) fn deadline(&self) -> Option<i64> {
        if !self.can_monitor() {
            return None;
        }
        self.rules.deadline()
    }

    pub fn evaluate(&mut self, now: i64, quote: Option<(i64, f64)>) {
        if let Some(next) = self.decision(now, quote) {
            *self = next;
        }
    }

    pub fn decision(&self, now: i64, quote: Option<(i64, f64)>) -> Option<Self> {
        if !self.can_monitor() || quote.is_some_and(|(stamp, _)| stamp < self.price_since) {
            return None;
        }
        let rules = self
            .rules
            .observe(self.subject(), now, quote, self.entry_done)?;
        let mut next = self.clone();
        for (old, new) in self.rules.orders.iter().zip(&rules.orders) {
            if old.triggered_ms != new.triggered_ms {
                next.log(now, format!("{} 已触发", new.id));
            }
        }
        next.rules = rules;
        if !next.active() {
            if !self.releasable() {
                return None;
            }
            next.log(now, "保护有效期结束");
        } else if next.rules.cancel.is_some() && self.rules.cancel.is_none() {
            next.log(now, "请求撤销主单余量");
        }
        Some(next)
    }

    // 已提交意图是账户唯一的动作依据。撤余完成后不再消费单独的撤余意图。
    pub(super) fn actionable(&self) -> Option<&ExitIntent> {
        if !self.can_monitor() || self.awaiting_report() {
            return None;
        }
        if !self.entry_done {
            return self.rules.intent.as_ref().or(self.rules.cancel.as_ref());
        }
        self.rules
            .intent
            .as_ref()
            .filter(|_| self.reconciled() && self.remaining() > EPS)
    }

    pub(super) fn exit_key(&self) -> Option<String> {
        self.rules
            .intent
            .as_ref()
            .map(|intent| format!("{}:{}", intent.rule_id, self.exit_seq + 1))
    }
}

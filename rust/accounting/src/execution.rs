//! 执行目标、同品种发送占用。委托和成交事实来自常驻账本。
use crate::resident::{runtime, LedgerResult, Resident};

pub type Dispatch = (Option<f64>, bool, bool);
pub type Evidence = (String, String, String, f64, f64, String);
pub type Positions = HashMap<String, f64>;

#[derive(Default)]
pub struct SymbolExecution {
    pub futures: Option<FuturesRun>,
    // 双向账户清仓约束两侧的实际持仓，不能按净仓抵消。
    pub(crate) clear_sides: bool,
    pub baseline: f64,
    phase_target: Option<f64>,
    // 冻结导致本次只能部分减仓时，发送上限与开仓前必须达到的目标不同。
    reduction_goal: Option<f64>,
    pub reservation: Option<Reservation>,
}

impl SymbolExecution {
    pub(crate) fn goal(&self) -> Option<f64> {
        self.futures
            .as_ref()
            .map(|p| p.target.0 - p.target.1)
            .or(self.reduction_goal)
            .or(self.phase_target)
    }

    pub(crate) fn sides_reached(
        &self,
        (_, long, short, ..): crate::resident::PositionQuantities,
    ) -> bool {
        if self.clear_sides {
            long == 0. && short == 0.
        } else {
            self.futures
                .as_ref()
                .is_none_or(|p| (long, short) == p.target)
        }
    }

    pub(crate) fn target(&self) -> Option<f64> {
        if let Some(plan) = &self.futures {
            let (long, short) = plan.legs.front().map_or(plan.target, |leg| leg.2);
            Some(long - short)
        } else {
            self.phase_target
        }
    }
}

pub fn same(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-9
}

// 委托数量按相对容差比较，防止极小币种的一笔真实成交被当作零。
// 持仓目标与下单步长另有绝对误差约束。
pub(crate) fn same_fill(a: f64, b: f64) -> bool {
    (a - b).abs() <= f64::EPSILON * 16. * a.abs().max(b.abs())
}

pub(crate) fn filled_quantity(volume: f64, reported: f64, traded: f64) -> f64 {
    if same_fill(reported.max(traded), volume) {
        volume
    } else {
        reported.max(traded)
    }
}

// 入参已按订单身份唯一，实时证据由 Order::evidence 统一选取有效成交量。
pub(crate) fn confirmed_position<'a>(
    start: f64,
    orders: impl IntoIterator<Item = &'a Evidence>,
) -> Option<f64> {
    let mut iter = orders.into_iter().peekable();
    let symbol = iter.peek()?.0.as_str();
    let mut expected = start;
    for (name, id, direction, volume, filled, status) in iter {
        if name != symbol
            || id.is_empty()
            || !volume.is_finite()
            || !filled.is_finite()
            || *filled < 0.
            || (filled > volume && !same_fill(*filled, *volume))
            || !crate::activity::terminal(status)
            || (status == crate::activity::REJECTED && *filled != 0.)
            || (status == crate::activity::FILLED && !same_fill(*filled, *volume))
        {
            return None;
        }
        let qty = if same_fill(*filled, *volume) {
            *volume
        } else {
            *filled
        };
        expected += match direction.as_str() {
            crate::activity::BUY => qty,
            crate::activity::SELL => -qty,
            _ => return None,
        };
    }
    expected.is_finite().then_some(expected)
}

fn classify(current: f64, long: f64, short: f64, target: f64) -> Dispatch {
    if same(current, target) {
        return (None, false, true);
    }
    // 只平现有另一侧即可到达的净仓区间。超出部分须在减仓核清后再开仓。
    let reduced = target.clamp(-short, long);
    (
        (!same(current, reduced)).then_some(reduced),
        !same(reduced, target),
        false,
    )
}

impl Resident {
    pub fn net(&self, symbol: &str) -> LedgerResult<f64> {
        self.position_quantities(symbol).map(|r| r.0)
    }

    pub(crate) fn dispatch(
        &mut self,
        symbol: String,
        target: f64,
        position: crate::sizing::PlanPosition,
        clear: bool,
    ) -> LedgerResult<Dispatch> {
        let current = position.net();
        let plan_futures = position.futures.is_some();
        let decision = if let Some(futures) = position.futures {
            let (_, _, legs) = futures
                .and_then(|p| p.plan(target, clear))
                .map_err(|e| crate::resident::invalid(format!("{symbol}: {e}")))?;
            let reduction = legs
                .iter()
                .take_while(|leg| leg.1 != "open")
                .last()
                .map(|leg| leg.2 .0 - leg.2 .1);
            (
                reduction,
                legs.last().is_some_and(|leg| leg.1 == "open"),
                legs.is_empty(),
            )
        } else if clear {
            if target != 0. {
                return Err(runtime("双向清仓目标必须为零"));
            }
            let flat = position.long == 0. && position.short == 0.;
            ((!flat).then_some(0.), false, flat)
        } else {
            classify(current, position.long, position.short, target)
        };
        let task = self.session.execution.symbols.entry(symbol).or_default();
        task.baseline = current;
        task.clear_sides = clear && !plan_futures;
        // 调度可能在旧单撤回后重做，不能沿用撤单前的目标。
        task.phase_target = decision.0.or_else(|| decision.2.then_some(target));
        Ok(decision)
    }

    pub(crate) fn reduction(&mut self, symbol: &str, target: f64) -> LedgerResult<&'static str> {
        let (current, long, short, free_long, free_short) = self.position_quantities(symbol)?;
        if same(current, target) {
            return Ok("done");
        }
        let delta = target - current;
        if (target > long && !same(target, long)) || (target < -short && !same(target, -short)) {
            return Ok("changed");
        }
        let available = if delta < 0. { free_long } else { free_short };
        if available <= 0. {
            return Ok("frozen");
        }
        let qty = delta.abs().min(available);
        let task = self.session.execution.symbols.get_mut(symbol).unwrap();
        if !same(qty, delta.abs()) {
            task.reduction_goal = Some(target);
            task.phase_target = Some(current + delta.signum() * qty);
        }
        Ok("send")
    }

    fn check_budget(&self, symbol: &str, order: Reservation, target: f64) -> LedgerResult<()> {
        let Reservation {
            buy, qty, opening, ..
        } = order;
        let (current, long, short, free_long, free_short) = self.position_quantities(symbol)?;
        if !opening && qty > (if buy { free_short } else { free_long }) + 1e-9 {
            return Err(runtime("平仓量超过该方向可平持仓"));
        }
        let pending: f64 = self
            .session
            .execution
            .owned
            .keys()
            .filter(|k| k.0 == symbol)
            .map(|k| self.account.outstanding(k, buy))
            .sum();
        let remaining = if self.session.execution.symbols[symbol].clear_sides {
            if buy {
                short
            } else {
                long
            }
        } else if buy {
            target - current
        } else {
            current - target
        };
        if !qty.is_finite()
            || qty <= 0.
            || !remaining.is_finite()
            || qty + pending > remaining + 1e-9
        {
            return Err(runtime("持仓或挂单已变化，需重新规划下单量"));
        }
        Ok(())
    }
    pub(crate) fn begin_phase(&mut self, symbol: &str, target: f64) {
        let task = self.session.execution.symbols.get_mut(symbol).unwrap();
        task.reduction_goal = None;
        task.futures = None;
        task.phase_target = Some(target);
    }

    // 执行编号可在恢复时复用，命令、等待和订单句柄在同一常驻账本内不可复用。
    pub(crate) fn ticket(&mut self) -> u64 {
        self.serial += 1;
        self.serial
    }

    pub(crate) fn reserve(
        &mut self,
        symbol: &str,
        order: &crate::engine::Submission,
        token: u64,
    ) -> LedgerResult<()> {
        self.check_submission(symbol)?;
        let task = &self.session.execution.symbols[symbol];
        if task.reservation.is_some() {
            return Err(runtime("同品种正在发送委托"));
        }
        if task.clear_sides && order.side != Some(if order.buy { "SHORT" } else { "LONG" }) {
            return Err(runtime("双向清仓委托方向与持仓不一致"));
        }
        let reservation = Reservation {
            token,
            buy: order.buy,
            qty: order.quantity,
            opening: order.offset == "open",
            split: match order.offset {
                "close_today" => Some(true),
                "close_yesterday" => Some(false),
                _ => None,
            },
            state: SendState::Reserved,
        };
        self.validate_reservation(symbol, reservation)?;
        self.session
            .execution
            .symbols
            .get_mut(symbol)
            .unwrap()
            .reservation = Some(reservation);
        Ok(())
    }

    pub(crate) fn validate_reservation(
        &self,
        symbol: &str,
        order: Reservation,
    ) -> LedgerResult<()> {
        let task = &self.session.execution.symbols[symbol];
        let target = task.target().ok_or_else(|| runtime("委托目标已失效"))?;
        self.check_budget(symbol, order, target)?;
        if let Some(today) = order.split {
            self.account
                .futures(symbol, Some(!order.buy))
                .and_then(|p| p.validate_split(!order.buy, order.qty, today))
                .map_err(runtime)?;
        }
        if let Some(plan) = task.futures.as_ref() {
            let Some((buy, offset, _)) = plan.legs.front() else {
                return Err(runtime("期货计划已完成"));
            };
            if *buy != order.buy || (*offset == "open") != order.opening {
                return Err(runtime("订单开平意图与期货执行计划不一致"));
            }
            self.validate_futures_order(
                symbol,
                !order.buy,
                order.qty,
                !order.opening,
                plan.protect,
            )?;
        }
        Ok(())
    }
    pub(crate) fn check_reservation(&self, symbol: &str, token: u64) -> LedgerResult<Reservation> {
        self.check_submission(symbol)?;
        let order = self
            .session
            .execution
            .symbols
            .get(symbol)
            .and_then(|t| t.reservation)
            .filter(|o| o.token == token)
            .ok_or_else(|| runtime("委托占用已失效"))?;
        self.validate_reservation(symbol, order)?;
        if order.state != SendState::Reserved {
            return Err(runtime("委托已经开始发送"));
        }
        Ok(order)
    }

    pub fn sending(&mut self, symbol: &str, token: u64) -> LedgerResult<()> {
        let order = self.check_reservation(symbol, token)?;
        if let Some((id, expected)) = self.replacement_basis(symbol) {
            let key = (symbol.to_owned(), id);
            let (filled, remaining) = self
                .account
                .replacement(&key)
                .ok_or_else(|| runtime("原委托未核清"))?;
            if !same_fill(filled, expected)
                || (order.qty > remaining && !same_fill(order.qty, remaining))
            {
                return Err(runtime("原委托成交已变化或可补数量不足"));
            }
            self.account.orders[&key].write().replaced += order.qty;
        }
        self.session
            .execution
            .symbols
            .get_mut(symbol)
            .unwrap()
            .reservation = Some(Reservation {
            state: SendState::Sending,
            ..order
        });
        Ok(())
    }
    pub(crate) fn release_replacement(&mut self, symbol: &str, qty: f64) {
        if let Some((id, _)) = self.replacement_basis(symbol) {
            self.account.orders[&(symbol.to_owned(), id)]
                .write()
                .replaced -= qty;
        }
    }
    pub fn fail_send(&mut self, symbol: &str, token: u64, rejected: bool) -> LedgerResult<bool> {
        let task = self
            .session
            .execution
            .symbols
            .get_mut(symbol)
            .ok_or_else(|| runtime("执行已切换"))?;
        let order = task
            .reservation
            .filter(|r| r.token == token)
            .ok_or_else(|| runtime("委托占用已失效"))?;
        task.reservation = None;
        if !rejected && order.state != SendState::Reserved {
            self.unknown.insert(symbol.into());
            self.invalidate_orders("发送结果未知，等待柜台核对".into());
            return Ok(true);
        } else if order.state != SendState::Reserved {
            self.release_replacement(symbol, order.qty);
        }
        Ok(false)
    }
}

pub type LegCommand = (bool, &'static str, f64);

#[derive(Default)]
pub struct FuturesRun {
    protect: bool,
    pub(crate) target: (f64, f64),
    legs: std::collections::VecDeque<crate::futures::TargetLeg>,
}

impl Resident {
    pub fn start_futures(
        &mut self,
        symbol: String,
        target: f64,
        clear: bool,
        protect: bool,
    ) -> LedgerResult<f64> {
        let (start, goal, legs) = self.plan_target(&symbol, target, clear)?;
        let task = self.session.execution.symbols.get_mut(&symbol).unwrap();
        task.phase_target = None;
        task.futures = Some(FuturesRun {
            protect,
            target: goal,
            legs: legs.into(),
        });
        Ok(start)
    }

    pub fn futures_step(
        &mut self,
        symbol: &str,
        advance: bool,
    ) -> LedgerResult<Option<LegCommand>> {
        self.require_run(None)?;
        let (_, long, short, ..) = self.position_quantities(symbol)?;
        let position = (long, short);
        if advance
            && (!self.session.complete
                || self.session.has_active(symbol)
                || self.blocked()
                || self.unknown.contains(symbol))
        {
            return Err(runtime("委托或成交尚未核清，停止后续下单"));
        }
        let task = self
            .session
            .execution
            .symbols
            .get_mut(symbol)
            .ok_or_else(|| runtime("执行已切换"))?;
        let plan = task
            .futures
            .as_mut()
            .ok_or_else(|| runtime("期货执行上下文已结束"))?;
        if advance {
            if task.reservation.is_some() || !plan.legs.front().is_some_and(|leg| leg.2 == position)
            {
                return Err(runtime("开平持仓尚未确认，停止后续下单"));
            }
            plan.legs.pop_front();
        }
        let next = plan
            .legs
            .front()
            .map(|(buy, offset, (long, short))| (*buy, *offset, long - short));
        let protect = plan.protect;
        if let Some((buy, offset, target)) = next {
            self.validate_futures_order(
                symbol,
                !buy,
                (target - (long - short)).abs(),
                offset != "open",
                protect,
            )?;
        }
        Ok(next)
    }

    pub fn ready_for_opening(&self) -> bool {
        self.interruption().is_none()
            && self.session.idle()
            && self.account.readable(None)
            && self.session.basis.as_ref().is_some_and(|b| !b.degraded)
            && self.session.execution.symbols.iter().all(|(symbol, task)| {
                task.goal().is_none_or(|goal| {
                    self.position_quantities(symbol)
                        .is_ok_and(|p| same(p.0, goal) && task.sides_reached(p))
                })
            })
            && self
                .execution_orders()
                .iter()
                .all(|(symbol, rows)| self.settlement(symbol, rows, false).1 .1 == Some(true))
            && self.unknown.is_empty()
            && !self.blocked()
            && self
                .session
                .execution
                .symbols
                .values()
                .all(|task| task.reservation.is_none())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SendState {
    Reserved,
    Sending,
    Registered,
}

#[derive(Clone, Copy)]
pub struct Reservation {
    pub(crate) token: u64,
    buy: bool,
    pub(crate) qty: f64,
    opening: bool,
    split: Option<bool>,
    pub(crate) state: SendState,
}

impl Resident {
    pub fn sell_requires_query(&self) -> bool {
        self.execution().is_none()
    }

    pub fn check_sell(&self, symbol: &str, qty: f64, broker: Option<f64>) -> LedgerResult<()> {
        let available = if self.sell_requires_query() {
            broker.ok_or_else(|| runtime("卖平前账户执行已结束，请重新查询可平数量"))?
        } else {
            self.position_quantities(symbol)?.3
        };
        if available + 1e-9 >= qty {
            return Ok(());
        }
        Err(crate::resident::invalid(format!("GM A股账户不支持空仓卖平或超出可平数量: symbol={symbol}, requested={qty}, available={available}")))
    }
}

impl Resident {
    pub fn opening_leg(&self, symbol: &str, buy: bool) -> bool {
        self.session
            .execution
            .symbols
            .get(symbol)
            .and_then(|task| task.futures.as_ref())
            .and_then(|plan| plan.legs.front())
            .is_some_and(|leg| leg.0 == buy && leg.1 == "open")
    }
}
pub type Outcome = (Option<f64>, Option<bool>, bool, bool, bool, bool);
pub fn outcome(start: f64, final_qty: f64, target: Option<f64>, orders: &[Evidence]) -> Outcome {
    let terminal = orders.iter().all(|o| crate::activity::terminal(&o.5));
    let progress = orders.iter().any(|o| o.4 > 0.)
        || (final_qty.is_finite() && final_qty != start)
        || !terminal;
    let rejected = orders.iter().any(|o| o.5 == crate::activity::REJECTED);
    let expected = confirmed_position(start, orders);
    let confirmed = expected.map(|q| same(final_qty, q));
    (
        expected,
        confirmed,
        terminal,
        progress,
        rejected,
        target.is_some_and(|goal| same(expected.unwrap_or(final_qty), goal)),
    )
}

impl Resident {
    pub fn submitted(
        &mut self,
        symbol: &str,
        token: Option<u64>,
        mut row: crate::activity::OrderRow,
        sampled: String,
    ) -> LedgerResult<()> {
        let reservation = self
            .session
            .execution
            .symbols
            .get(symbol)
            .and_then(|t| t.reservation);
        let (key, fields, ..) = &row;
        if key.0 != symbol || key.1.trim().is_empty() {
            return Err(runtime("下单回执缺少正确的品种或委托号"));
        }
        if let Some(token) = token {
            let r = reservation
                .filter(|r| r.token == token)
                .ok_or_else(|| runtime("委托占用已失效"))?;
            let native = r.state == SendState::Registered;
            // 原生登记可以先于回执，其他渠道也可先收到推送，但旧单号不能再次认领。
            let owner = self.session.execution.owned.get(key);
            if r.state == SendState::Reserved
                || fields.0
                    != if r.buy {
                        crate::activity::BUY
                    } else {
                        crate::activity::SELL
                    }
                || !same_fill(fields.2, r.qty)
                || !fields.5.is_finite()
                || fields.5 < 0.
                || fields.5 > r.qty && !same_fill(fields.5, r.qty)
                || owner.map(|o| o.seq) != native.then_some(token)
                || self.account.orders.get(key).is_some_and(|o| {
                    let old = o.read();
                    old.submitted != native
                        || old.reported
                            && (old.fields.0 != fields.0 || !same_fill(old.fields.2, r.qty))
                })
            {
                return Err(runtime("下单回执与当前发送占用不符"));
            }
        }
        let key = key.clone();
        let closing = reservation.filter(|r| !r.opening).map(|r| !r.buy);
        let conversion = row.2.conversion.take();
        self.accept_report(row, closing, false, true, None, sampled)?;
        {
            let o = self
                .account
                .orders
                .get(&key)
                .ok_or_else(|| runtime("委托回执未成功登记"))?;
            let mut order = o.write();
            // 终态先于同步回执时也要保留该笔发送时的汇率。
            if conversion.is_some() {
                order.info.conversion = conversion;
            }
            order.submitted = true;
            order.close_today = reservation.and_then(|r| r.split);
        }
        self.refresh_order_trades(&key);
        self.register_submission(key);
        if token.is_some() {
            self.session
                .execution
                .symbols
                .get_mut(symbol)
                .unwrap()
                .reservation = None;
        }
        Ok(())
    }
}

use crate::resident::Key;
use std::collections::HashMap;
impl Resident {
    pub fn begin_cancel(&mut self) -> Vec<Key> {
        let orders = self.session.cancellation_basis();
        let mut keys: Vec<_> = orders.keys().cloned().collect();
        keys.sort();
        self.session.execution.cancelling = orders;
        keys
    }
    pub fn cancel_deltas(&mut self) -> HashMap<Key, f64> {
        std::mem::take(&mut self.session.execution.cancelling)
            .into_iter()
            .filter_map(|(key, old)| {
                let order = self.session.get(&key)?;
                let delta = order.effective() - old;
                (order.terminal() && delta > 0.).then(|| (key, order.signed(delta)))
            })
            .collect()
    }

    pub fn settle_cancel(&mut self) -> LedgerResult<bool> {
        let mut deltas = HashMap::<String, f64>::new();
        for ((symbol, _), delta) in self.cancel_deltas() {
            *deltas.entry(symbol).or_default() += delta;
        }
        for (symbol, delta) in &deltas {
            let before = match self.session.execution.symbols.get(symbol) {
                Some(task) => task.baseline,
                None => self
                    .session
                    .basis
                    .as_ref()
                    .ok_or_else(|| runtime("缺少撤单前持仓"))?
                    .net(symbol),
            };
            if !same(self.position_quantities(symbol)?.0, before + delta) {
                return Err(runtime("撤单期间成交尚未反映到持仓"));
            }
        }
        Ok(!deltas.is_empty())
    }
    fn execution_orders(&self) -> HashMap<String, Vec<Evidence>> {
        let mut orders = HashMap::<String, Vec<Evidence>>::new();
        for key in self.session.execution.owned.keys() {
            if let Some(entity) = self.account.orders.get(key) {
                orders
                    .entry(key.0.clone())
                    .or_default()
                    .push(entity.read().evidence(key));
            }
        }
        for group in orders.values_mut() {
            group.sort_unstable_by(|a, b| a.1.cmp(&b.1));
        }
        orders
    }
    // 读仓失败只影响本品种的确认。成交证据和明确的策略错误仍应交付。
    pub(crate) fn settlement(
        &self,
        symbol: &str,
        rows: &[Evidence],
        degraded: bool,
    ) -> (f64, crate::execution::Outcome) {
        let task = self.session.execution.symbols.get(symbol);
        let position = if degraded
            || self.interruption().is_some()
            || self.blocked()
            || self.session.basis.as_ref().is_some_and(|b| b.degraded)
        {
            None
        } else {
            self.position_quantities(symbol).ok()
        };
        let net = position.map_or(f64::NAN, |p| p.0);
        let start = task.map_or(f64::NAN, |t| t.baseline);
        let target = task.and_then(|t| t.goal());
        let mut outcome = crate::execution::outcome(start, net, target, rows);
        if let Some(t) = task.filter(|t| t.clear_sides || t.futures.is_some()) {
            outcome.5 &= position.is_some_and(|p| t.sides_reached(p));
        }
        (net, outcome)
    }
}

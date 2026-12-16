//! 执行目标、跨轮恢复与同品种发送占用。委托和成交事实来自常驻账本。
use crate::resident::{runtime, Key, LedgerResult, Resident};
use std::collections::{HashMap, HashSet};

pub type Dispatch = (Option<f64>, bool, bool);
pub type Evidence = (String, String, String, f64, f64, String);
pub type Positions = HashMap<String, f64>;
pub type Slice = (f64, f64, f64, Option<&'static str>);

#[derive(Default)]
pub struct Recovery {
    pub pending: Positions,
    pub resolved: Positions,
    pub unknown: HashSet<String>,
    pub serial: u64,
}

impl Recovery {
    pub fn begin(&mut self, positions: Positions) {
        self.resolved.clear();
        // 同进程的迟到成交可能已经修正了上次落盘的预期。
        for (symbol, qty) in positions {
            self.pending.entry(symbol).or_insert(qty);
        }
    }
}

#[derive(Default)]
pub struct SymbolExecution {
    pub futures: Option<FuturesRun>,
    // 双向账户清仓约束两侧的实际持仓，不能按净仓抵消。
    pub(crate) clear_sides: bool,
    pub baseline: f64,
    pub(crate) phase: u64,
    phase_target: Option<f64>,
    // 冻结导致本次只能部分减仓时，发送上限与开仓前必须达到的目标不同。
    reduction_goal: Option<f64>,
    pub reservation: Option<Reservation>,
}

impl SymbolExecution {
    pub(crate) fn goal(&self) -> Option<f64> {
        self.futures.as_ref().map(|p| p.target.0 - p.target.1)
            .or(self.reduction_goal).or(self.phase_target)
    }

    pub(crate) fn phase_start(&self) -> f64 {
        self.futures.as_ref().map_or(self.baseline, |plan| plan.start)
    }

    pub(crate) fn sides_reached(&self, (_, long, short, ..): crate::resident::PositionQuantities) -> bool {
        if self.clear_sides {
            long == 0. && short == 0.
        } else {
            self.futures.as_ref().is_none_or(|p| (long, short) == p.target)
        }
    }

    fn target(&self) -> Option<f64> {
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

pub fn confirmed_position(
    start: f64,
    orders: Vec<Evidence>,
    trades: Vec<(String, f64)>,
) -> Option<f64> {
    if !start.is_finite() || orders.is_empty() {
        return None;
    }
    let mut totals = HashMap::<String, f64>::new();
    for (id, qty) in trades {
        *totals.entry(id).or_default() += qty
    }
    let mut unique = HashMap::<String, (String, f64, f64)>::new();
    let symbol = &orders[0].0;
    for (name, id, direction, volume, reported, status) in &orders {
        let traded = totals.get(id).copied().unwrap_or_default();
        let qty = filled_quantity(*volume, *reported, traded);
        if name != symbol
            || id.is_empty()
            || !volume.is_finite()
            || !reported.is_finite()
            || qty < 0.
            || qty > *volume
            || !matches!(direction.as_str(), "BUY" | "SELL")
            || !matches!(status.as_str(), "已成交" | "已拒绝" | "已撤销" | "已过期")
            || (status == "已拒绝" && qty != 0.)
            || (status == "已成交" && qty != *volume)
        {
            return None;
        }
        let entry = unique
            .entry(id.clone())
            .or_insert((direction.clone(), *volume, qty));
        if entry.0 != *direction || entry.1 != *volume {
            return None;
        }
        entry.2 = entry.2.max(qty);
    }
    let expected = start
        + unique
            .values()
            .map(|(d, _, q)| if d == "BUY" { *q } else { -q })
            .sum::<f64>();
    expected.is_finite().then_some(expected)
}

fn classify(current: f64, target: f64) -> Dispatch {
    if same(current, target) {
        (None, false, true)
    } else if same(current, 0.) {
        (None, !same(target, 0.), false)
    } else if same(target, 0.) {
        (Some(0.), false, false)
    } else if current.signum() != target.signum() {
        (Some(0.), true, false)
    } else if target.abs() < current.abs() {
        (Some(target), false, false)
    } else {
        (None, true, false)
    }
}

impl Resident {
    pub fn net(&self, symbol: &str) -> LedgerResult<f64> {
        self.position_quantities(symbol).map(|r| r.0)
    }

    pub fn dispatch(
        &mut self,
        symbol: String,
        target: f64,
        plan_futures: bool,
        clear: bool,
    ) -> LedgerResult<Dispatch> {
        let (current, long, short, ..) = self.position_quantities(&symbol)?;
        let decision = if plan_futures {
            let (_, _, legs) = self.plan_target(&symbol, target, clear)?;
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
            let flat = long == 0. && short == 0.;
            ((!flat).then_some(0.), false, flat)
        } else {
            classify(current, target)
        };
        let task = self.session.execution.symbols.entry(symbol).or_default();
        task.baseline = current;
        task.clear_sides = clear && !plan_futures;
        // 调度可能在旧单撤回后重做，不能沿用撤单前的目标。
        task.phase_target = decision.0.or_else(|| decision.2.then_some(target));
        Ok(decision)
    }

    pub fn reduction(
        &mut self,
        symbol: &str,
        target: f64,
    ) -> LedgerResult<(f64, Option<f64>, &'static str)> {
        let (current, _, _, long, short) = self.position_quantities(symbol)?;
        if same(current, target) {
            return Ok((current, None, "done"));
        }
        let delta = target - current;
        if current * delta >= 0. {
            return Ok((current, None, "changed"));
        }
        let available = if current > 0. { long } else { short };
        if available <= 0. {
            return Ok((current, None, "frozen"));
        }
        let qty = delta.abs().min(current.abs()).min(available);
        if let Some(task) = self.session.execution.symbols.get_mut(symbol) {
            task.reduction_goal = (qty < delta.abs()).then_some(target);
        }
        Ok((
            current,
            Some(if qty == delta.abs() {
                target
            } else {
                current + delta.signum() * qty
            }),
            "send",
        ))
    }

    pub fn resolve(&mut self, skip: HashSet<String>, degraded: bool) -> Positions {
        if !degraded {
            let matched: Vec<_> = self
                .recovery
                .pending
                .iter()
                .filter(|(s, q)| !skip.contains(*s) && self.net(s).is_ok_and(|n| same(n, **q)))
                .map(|(s, _)| s.clone())
                .collect();
            for symbol in matched {
                let qty = self.recovery.pending.remove(&symbol).unwrap();
                if let Some(task) = self.session.execution.symbols.get_mut(&symbol) {
                    task.baseline = qty;
                }
                self.recovery.resolved.insert(symbol, qty);
            }
        }
        self.recovery
            .pending
            .iter()
            .filter(|(s, _)| !skip.contains(*s))
            .map(|(s, q)| (s.clone(), *q))
            .collect()
    }

    pub fn cancel_changes(
        &mut self,
        changes: HashMap<Key, f64>,
    ) -> LedgerResult<()> {
        for ((symbol, _), delta) in changes {
            let before = match self.recovery.pending.get(&symbol) {
                Some(q) => *q,
                None => match self.session.execution.symbols.get(&symbol) {
                    Some(task) => task.baseline,
                    None => self
                        .session
                        .basis
                        .as_ref()
                        .ok_or_else(|| runtime("缺少撤单前持仓"))?
                        .net(&symbol),
                },
            };
            self.recovery.pending.insert(symbol, before + delta);
        }
        Ok(())
    }

    pub(crate) fn check_budget(
        &self,
        symbol: &str,
        buy: bool,
        qty: f64,
        target: f64,
    ) -> LedgerResult<()> {
        let (current, long, short, free_long, free_short) = self.position_quantities(symbol)?;
        let pending: f64 = self
            .session
            .execution
            .owned
            .keys()
            .filter(|k| k.0 == symbol)
            .map(|k| self.account.outstanding(k, buy))
            .sum();
        let remaining = if self.session.execution.symbols[symbol].clear_sides {
            let (held, free) = if buy { (short, free_short) } else { (long, free_long) };
            if qty > free + 1e-9 {
                return Err(runtime("清仓量超过该方向可平持仓"));
            }
            held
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
    pub fn begin_phase(&mut self, symbol: String, target: f64) {
        let task = self.session.execution.symbols.entry(symbol).or_default();
        if task.phase > 0 {
            task.reduction_goal = None;
        }
        task.phase += 1;
        task.futures = None;
        task.phase_target = Some(target);
    }

    pub fn reserve(
        &mut self,
        symbol: &str,
        buy: bool,
        qty: f64,
        offset: &str,
        side: Option<&str>,
        reduce_only: bool,
    ) -> LedgerResult<Option<u64>> {
        self.check_submission(symbol)?;
        let Some(task) = self.session.execution.symbols.get(symbol) else {
            return Ok(None);
        };
        if task.target().is_none() {
            return Ok(None);
        }
        if task.reservation.is_some() {
            return Err(runtime("同品种正在发送委托"));
        }
        if task.clear_sides && side != Some(if buy { "SHORT" } else { "LONG" }) {
            return Err(runtime("双向清仓委托方向与持仓不一致"));
        }
        let opening = !task.clear_sides && !reduce_only && matches!(offset, "0" | "open");
        if opening && self.recovery.pending.contains_key(symbol) {
            return Err(runtime("减仓尚未核对，禁止开仓"));
        }
        let token = self.recovery.serial + 1;
        let split = match offset {
            "close_today" | "3" => Some(true),
            "close_yesterday" | "4" => Some(false),
            _ => None,
        };
        let reservation = Reservation {
            token,
            buy,
            qty,
            opening,
            split,
            sending: false,
        };
        self.validate_reservation(symbol, reservation)?;
        self.recovery.serial = token;
        self.session
            .execution
            .symbols
            .get_mut(symbol)
            .unwrap()
            .reservation = Some(reservation);
        Ok(Some(token))
    }

    pub(crate) fn validate_reservation(
        &self,
        symbol: &str,
        order: Reservation,
    ) -> LedgerResult<()> {
        let task = &self.session.execution.symbols[symbol];
        let target = task.target().ok_or_else(|| runtime("委托目标已失效"))?;
        self.check_budget(symbol, order.buy, order.qty, target)?;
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
    pub fn sending(&mut self, symbol: &str, token: u64) -> LedgerResult<()> {
        let order = self
            .session
            .execution
            .symbols
            .get_mut(symbol)
            .and_then(|t| t.reservation.as_mut())
            .filter(|o| o.token == token)
            .ok_or_else(|| runtime("委托占用已失效"))?;
        order.sending = true;
        Ok(())
    }
    pub fn finish_send(
        &mut self,
        symbol: &str,
        token: u64,
        id: Option<String>,
        unknown: bool,
    ) -> LedgerResult<bool> {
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
        if let Some(id) = id {
            self.register_submission((symbol.into(), id));
        } else if unknown && order.sending {
            self.recovery.unknown.insert(symbol.into());
            self.invalidate_orders("发送结果未知，等待柜台核对".into());
            return Ok(true);
        }
        Ok(false)
    }
}

pub fn remaining(buy: bool, target: f64, limit: f64, current: f64) -> f64 {
    let distance = |goal: f64| if buy { goal - current } else { current - goal };
    distance(target).min(distance(limit)).max(0.)
}

pub fn reduce_only(buy: bool, current: f64, volume: f64) -> bool {
    (if buy { -current } else { current }) >= volume && volume > 0.
}

pub type Intent = (bool, f64, f64, bool);
impl crate::tracking::Scope {
    pub fn live_outcome(
        &self,
        book: &Resident,
        symbol: &str,
        execution: &str,
        start: f64,
        target: f64,
    ) -> LedgerResult<(f64, Outcome)> {
        let net = book.execution_position(symbol, Some(execution))?.map_or(f64::NAN, |p| p.0);
        Ok((net, self.outcome(start, net, target)))
    }

    pub fn prepare_live_order(
        &self,
        book: &Resident,
        symbol: &str,
        execution: &str,
        start: Option<f64>,
        request: Request,
    ) -> LedgerResult<Option<(f64, f64, bool, bool)>> {
        let position = book.execution_position(symbol, Some(execution))?
            .ok_or_else(|| crate::resident::invalid("持仓尚未确认"))?;
        Ok(self.prepare_order(start, position.0, request, HashSet::new()))
    }

    pub fn plan_live_slice(
        &self,
        book: &Resident,
        symbol: &str,
        execution: &str,
        start: Option<f64>,
        intent: Intent,
    ) -> LedgerResult<Option<Slice>> {
        let position = book.execution_position(symbol, Some(execution))?
            .ok_or_else(|| crate::resident::invalid("持仓尚未确认"))?;
        Ok(self.plan_slice(position, start, intent, book.opening_leg(symbol, intent.0)))
    }

    pub fn plan_slice(
        &self,
        positions: crate::resident::PositionQuantities,
        start: Option<f64>,
        intent: Intent,
        open: bool,
    ) -> Option<Slice> {
        let (buy, target, limit, directional) = intent;
        let (net, long, short, _, _) = positions;
        let current = self.position(start, net, buy, !directional, HashSet::new())?;
        let remaining = remaining(buy, target, limit, current);
        let opposite = if open {
            0.
        } else if directional {
            (if buy { -current } else { current }).max(0.)
        } else if buy {
            short
        } else {
            long
        };
        let side = if open {
            Some("open")
        } else if opposite > 0. {
            Some(if buy { "SHORT" } else { "LONG" })
        } else {
            None
        };
        Some((
            current,
            remaining,
            if opposite > 0. {
                opposite.min(remaining)
            } else {
                remaining
            },
            side,
        ))
    }
}

pub type LegCommand = (bool, &'static str, f64);

#[derive(Default)]
pub struct FuturesRun {
    start: f64,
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
        let task = self.session.execution.symbols.entry(symbol).or_insert_with(|| SymbolExecution {
            baseline: start,
            ..Default::default()
        });
        task.phase += 1;
        task.phase_target = None;
        task.futures = Some(FuturesRun {
            start,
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
        if advance && (!self.session.complete || self.session.has_active(symbol)
            || self.channels.blocked() || self.recovery.unknown.contains(symbol))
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
            self.validate_futures_order(symbol, !buy, (target - (long - short)).abs(), offset != "open", protect)?;
        }
        Ok(next)
    }

    pub fn ready_for_opening(&self, strategy_stopped: bool) -> bool {
        !strategy_stopped && self.interruption().is_none()
            && self.session.idle()
            && self.account.readable(None)
            && self.session.execution.symbols.iter().all(|(symbol, task)| {
                task.goal().is_none_or(|goal| {
                    self.position_quantities(symbol).is_ok_and(|p| same(p.0, goal) && task.sides_reached(p))
                })
            })
            && self.recovery.pending.is_empty()
            && self.recovery.unknown.is_empty()
            && !self.channels.blocked()
            && self
                .session
                .execution
                .symbols
                .values()
                .all(|task| task.reservation.is_none())
    }

    pub fn unchanged(&self, symbol: &str, target: f64) -> bool {
        self.position_quantities(symbol)
            .is_ok_and(|(net, long, short, _, _)| net == target && (long == 0. || short == 0.))
    }
}

#[derive(Clone, Copy)]
pub struct Reservation {
    token: u64,
    buy: bool,
    qty: f64,
    opening: bool,
    split: Option<bool>,
    pub(crate) sending: bool,
}

impl Resident {
    pub fn check_sell(&self, symbol: &str, qty: f64, broker: Option<f64>) -> LedgerResult<()> {
        let available = match broker {
            Some(q) => q,
            None => self.position_quantities(symbol)?.3,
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
pub type Request = (bool, f64, f64, Option<f64>, f64, f64);
impl crate::tracking::Scope {
    pub fn prepare_order(
        &self,
        start: Option<f64>,
        current: f64,
        request: Request,
        skip: HashSet<String>,
    ) -> Option<(f64, f64, bool, bool)> {
        let (buy, quantity, target, limit, price, minimum) = request;
        let position = self.position(start, current, buy, limit.is_none(), skip)?;
        let qty = limit.map_or(quantity, |goal| {
            quantity.min(remaining(buy, target, goal, position))
        });
        if qty <= 0. {
            return None;
        }
        let below = minimum > 0. && price > 0. && qty * price < minimum;
        let reduce = below && reduce_only(buy, position, qty);
        Some((position, qty, reduce, below && !reduce))
    }
}

pub type Outcome = (Option<f64>, Option<bool>, bool, bool, bool, bool);
pub fn outcome(
    start: f64,
    final_qty: f64,
    target: Option<f64>,
    orders: Vec<Evidence>,
    trades: Vec<(String, f64)>,
    has_trades: bool,
) -> Outcome {
    let terminal = orders.iter().all(|o| crate::activity::terminal(&o.5));
    let progress = has_trades
        || orders.iter().any(|o| o.4 > 0.)
        || (final_qty.is_finite() && final_qty != start)
        || !terminal;
    let rejected = orders.iter().any(|o| o.5 == "已拒绝");
    let expected = confirmed_position(start, orders, trades);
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
        row: crate::activity::OrderRow,
        sampled: String,
    ) -> LedgerResult<()> {
        if let Some(token) = token {
            self.finish_send(symbol, token, Some(row.0 .1.clone()), false)?;
        }
        self.report(row, None, false, true, sampled)?;
        Ok(())
    }
}

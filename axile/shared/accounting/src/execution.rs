//! 执行目标、同品种发送占用。委托和成交事实来自常驻账本。
use crate::{
    engine::{OrderSide, TradingLimits},
    managed::Allocation,
    resident::{runtime, LedgerResult, Resident},
};

pub type Dispatch = (Option<f64>, bool, bool);
pub type Evidence = (String, String, String, f64, f64, String);
pub type Positions = HashMap<String, f64>;

#[derive(Default)]
pub struct SymbolExecution {
    pub futures: Option<FuturesRun>,
    // 双向账户清仓约束两侧的实际持仓，不能按净仓抵消。
    pub(crate) clear_sides: bool,
    pub baseline: Option<f64>,
    phase_target: Option<f64>,
    // 冻结导致本次只能部分减仓时，发送上限与开仓前必须达到的目标不同。
    reduction_goal: Option<f64>,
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
                .is_none_or(|p| same(long, p.target.0) && same(short, p.target.1))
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
        let state = crate::order_state::OrderState::observed(status, *filled, *volume).ok()?;
        if name != symbol || id.is_empty() || !state.terminal() {
            return None;
        }
        state.validate(*volume, 0., 0.).ok()?;
        let qty = filled_quantity(*volume, *filled, 0.);
        expected += match direction.as_str() {
            crate::activity::BUY => qty,
            crate::activity::SELL => -qty,
            _ => return None,
        };
    }
    expected.is_finite().then_some(expected)
}

pub(crate) fn classify(current: f64, long: f64, short: f64, target: f64) -> Dispatch {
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
}
impl SymbolExecution {
    pub(crate) fn dispatch(
        &mut self,
        symbol: &str,
        target: f64,
        position: crate::sizing::PlanPosition,
        clear: bool,
    ) -> LedgerResult<Dispatch> {
        let current = position.net();
        let plan_futures = position.futures.is_some();
        let decision = if let Some(futures) = position.futures {
            let (_, legs) = futures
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
        self.baseline = Some(current);
        self.clear_sides = clear && !plan_futures;
        // 调度可能在旧单撤回后重做，不能沿用撤单前的目标。
        self.phase_target = decision.0.or_else(|| decision.2.then_some(target));
        Ok(decision)
    }

    pub(crate) fn reduction(
        &mut self,
        book: &Resident,
        symbol: &str,
        target: f64,
    ) -> LedgerResult<&'static str> {
        let (current, long, short, free_long, free_short) = book.position_quantities(symbol)?;
        let (_, needs_open, done) = classify(current, long, short, target);
        if done {
            return Ok("done");
        }
        if needs_open {
            return Ok("changed");
        }
        let delta = target - current;
        let available = if delta < 0. { free_long } else { free_short };
        if available <= 0. {
            // @trace {symbol} 当前持仓 {current}，目标 {target}，可平 {available}，跳过减仓
            trace!(symbol, current, target, available, long, short);
            return Ok("frozen");
        }
        let qty = delta.abs().min(available);
        if !same(qty, delta.abs()) {
            // @trace {symbol} 可平数量不足，本次仅减仓 {qty}
            trace!(symbol, current, target, available, qty);
            self.reduction_goal = Some(target);
            self.phase_target = Some(current + delta.signum() * qty);
        }
        Ok("send")
    }

    pub(crate) fn begin_phase(&mut self, target: f64) {
        self.reduction_goal = None;
        self.futures = None;
        self.phase_target = Some(target);
    }
}
impl Resident {
    pub(crate) fn budget_position(
        &self,
        symbol: &str,
        resident: bool,
    ) -> LedgerResult<crate::resident::PositionQuantities> {
        if resident {
            self.reconciled_position(symbol)
                .ok_or_else(|| runtime("常驻合约尚未核清"))
        } else {
            self.position_quantities(symbol)
        }
    }

    // 整笔、拆单预留和临发都由这里裁定。常驻授权额外要求持仓和委托已经核清。
    pub(crate) fn check_direct_budget(
        &self,
        symbol: &str,
        side: OrderSide,
        qty: f64,
        limits: TradingLimits,
        hedged: bool,
        allocation: Option<&Allocation>,
        position: crate::resident::PositionQuantities,
    ) -> LedgerResult<()> {
        let (buy, opening) = (side.buy(), !side.closing());
        let (_, long, short, free_long, free_short) = position;
        let (held, inverse) = if buy == opening {
            (long, short)
        } else {
            (short, long)
        };
        let gross = allocation.is_some_and(|a| a.band.is_none());
        let mut capacity = if opening {
            if !hedged && inverse > 0. {
                return Err(runtime("净仓账户必须先平反向持仓"));
            }
            // 独立策略限制多空合计，普通自主委托和组合增强按方向限制。
            limits.max_position - if gross { long + short } else { held }
        } else if buy {
            free_short
        } else {
            free_long
        };
        let mut pending = 0.;
        let mut closing = 0.;
        let mut count = |original: OrderSide, remaining: f64| -> LedgerResult<()> {
            if opening && !original.closing() && !hedged && original != side && remaining > 0. {
                return Err(runtime("净仓账户存在相反方向的开仓挂单"));
            }
            if original == side || gross && opening && !original.closing() {
                pending += remaining;
            }
            Ok(())
        };
        for (key, row) in self.session.active_orders().filter(|(k, _)| k.0 == symbol) {
            let managed = self.session.managed.get(key);
            if let Some(a) = allocation {
                if !managed.is_some_and(|o| {
                    o.owner == a.owner || gross && o.side.closing() && o.owner.starts_with("exit:")
                }) {
                    return Err(runtime("同合约存在其他来源的委托"));
                }
            }
            let Some(order) = managed else { continue };
            // 常驻平仓已经计入可平冻结，只在核对底仓下限时另计。
            if order.side.closing() && order.side == side {
                closing += row.remaining();
            } else {
                count(order.side, row.remaining())?;
            }
        }
        for (key, owner) in &self.session.execution.owned {
            if key.0 != symbol || self.session.account_owned(key) {
                continue;
            }
            let original = owner.direct.ok_or_else(|| runtime("自主委托归属不明"))?;
            count(original, self.account.outstanding(key, original.buy()))?;
        }
        if let Some(base) = allocation.and_then(|a| a.band) {
            if (buy == opening) != (base.net > 0.) || !same(inverse, base.opposite) {
                return Err(runtime("增强委托超出底仓方向或可减仓上限"));
            }
            if !opening {
                let floor = (base.net.abs() - base.max_reduce).max(0.);
                capacity = capacity.min(held - inverse - closing - floor);
            }
        }
        if !qty.is_finite()
            || qty <= 0.
            || qty > limits.max_order
            || !capacity.is_finite()
            || qty + pending > capacity + 1e-9
        {
            return Err(runtime("自主委托超过持仓授权或可平余量"));
        }
        Ok(())
    }

    fn check_budget(&self, symbol: &str, order: &Reservation) -> LedgerResult<()> {
        let (buy, qty, opening) = (order.buy, order.qty, order.opening);
        let position = self.budget_position(symbol, order.managed.is_some() && order.leg == 0)?;
        let (current, long, short, free_long, free_short) = position;
        if !opening && qty > (if buy { free_short } else { free_long }) + 1e-9 {
            return Err(runtime("平仓量超过该方向可平持仓"));
        }
        let remaining = match order.limit {
            VolumeLimit::Reduction(quantity) => {
                let (filled, pending, _) = self.leg_progress(order.leg)?;
                let total = qty + pending + filled;
                if !qty.is_finite() || qty <= 0. || total > quantity && !same_fill(total, quantity)
                {
                    return Err(runtime("委托超过本次减仓剩余数量"));
                }
                return Ok(());
            }
            VolumeLimit::ReduceTo(floor) => (if buy { short } else { long }) - floor,
            VolumeLimit::Target(target) => {
                if buy {
                    target - current
                } else {
                    current - target
                }
            }
            VolumeLimit::Direct { limits, hedged } => {
                return self.check_direct_budget(
                    symbol,
                    order.side(),
                    qty,
                    limits,
                    hedged,
                    order.managed.as_ref(),
                    position,
                )
            }
        };
        let pending: f64 = self
            .session
            .execution
            .owned
            .keys()
            .filter(|k| k.0 == symbol)
            .map(|k| self.account.outstanding(k, buy))
            .sum();
        if !qty.is_finite()
            || qty <= 0.
            || !remaining.is_finite()
            || qty + pending > remaining + 1e-9
        {
            return Err(runtime("持仓或挂单已变化，需重新规划下单量"));
        }
        Ok(())
    }
    // 执行编号可在恢复时复用，命令、等待和订单句柄在同一常驻账本内不可复用。
    pub(crate) fn ticket(&mut self) -> u64 {
        self.serial += 1;
        self.serial
    }
}
#[derive(Clone, Copy)]
pub(crate) enum VolumeLimit {
    Target(f64),
    ReduceTo(f64),
    Reduction(f64),
    Direct {
        limits: crate::engine::TradingLimits,
        hedged: bool,
    },
}

#[derive(Clone)]
pub(crate) struct SubmissionBudget {
    pub managed: Option<Allocation>,
    pub limit: VolumeLimit,
    pub protect: Option<bool>,
}

impl SymbolExecution {
    pub(crate) fn budget(
        &self,
        order: &crate::engine::Submission,
    ) -> LedgerResult<SubmissionBudget> {
        if self.clear_sides && order.side != Some(if order.buy { "SHORT" } else { "LONG" }) {
            return Err(runtime("双向清仓委托方向与持仓不一致"));
        }
        let target = self.target().ok_or_else(|| runtime("委托目标已失效"))?;
        if let Some(plan) = &self.futures {
            let Some((buy, offset, _)) = plan.legs.front() else {
                return Err(runtime("期货计划已完成"));
            };
            if *buy != order.buy || (*offset == "open") != (order.offset == "open") {
                return Err(runtime("订单开平意图与期货执行计划不一致"));
            }
        }
        Ok(SubmissionBudget {
            managed: None,
            limit: if self.clear_sides {
                VolumeLimit::ReduceTo(0.)
            } else {
                VolumeLimit::Target(target)
            },
            protect: self.futures.as_ref().and_then(|p| p.protect),
        })
    }
}

impl Resident {
    pub(crate) fn reserve(
        &mut self,
        symbol: &str,
        order: &crate::engine::Submission,
        budget: SubmissionBudget,
        token: u64,
        leg: u64,
    ) -> LedgerResult<()> {
        self.check_submission(symbol)?;
        if self.session.execution.reservations.contains_key(symbol) {
            return Err(runtime("同品种正在发送委托"));
        }
        let reservation = Reservation {
            managed: budget.managed,
            leg,
            handle: order.handle,
            parent: order.parent.clone(),
            limit: budget.limit,
            protect: budget.protect,
            token,
            buy: order.buy,
            qty: order.quantity,
            market: order.market,
            price: order.price,
            opening: order.offset == "open",
            split: match order.offset {
                "close_today" => Some(true),
                "close_yesterday" => Some(false),
                _ => None,
            },
            state: SendState::Reserved,
            early_traces: Vec::new(),
        };
        self.validate_reservation(symbol, &reservation)?;
        self.session
            .execution
            .reservations
            .insert(symbol.into(), reservation);
        Ok(())
    }
}
impl Resident {
    fn validate_reservation(&self, symbol: &str, order: &Reservation) -> LedgerResult<()> {
        use crate::activity::{BUY, LIMIT_ORDER, SELL};
        self.check_budget(symbol, order)?;
        // 预留和实际发送共用检查。只拒绝新单，不改变已有委托。
        let (side, opposite) = if order.buy { (BUY, SELL) } else { (SELL, BUY) };
        for (key, existing) in self.session.active_orders().filter(|(k, _)| k.0 == symbol) {
            let info = &existing.info;
            if info.direction == side {
                continue;
            }
            let separate = !order.market
                && info.order_type == LIMIT_ORDER
                && info.price.is_finite()
                && info.price > 0.
                && info.direction == opposite
                && !same_fill(order.price, info.price)
                && if order.buy {
                    order.price < info.price
                } else {
                    order.price > info.price
                };
            if !separate {
                return Err(runtime(format!(
                    "存在自成交风险，保留原委托 {}，本次未报单",
                    key.1
                )));
            }
        }
        if let Some(a) = order.managed.as_ref().filter(|_| order.opening) {
            self.check_opening_cost(a.unit_cost * order.qty, Some(order.token))?;
        }
        if let Some(today) = order.split {
            self.account
                .futures(symbol, Some(!order.buy))
                .and_then(|p| p.validate_split(!order.buy, order.qty, today))
                .map_err(runtime)?;
        }
        if let Some(protect) = order.protect {
            self.validate_futures_order(symbol, !order.buy, order.qty, !order.opening, protect)?;
        }
        Ok(())
    }
    pub(crate) fn check_reservation(
        &self,
        symbol: &str,
        token: u64,
    ) -> LedgerResult<(f64, Option<Key>)> {
        self.check_submission(symbol)?;
        let order = self
            .session
            .execution
            .reservations
            .get(symbol)
            .filter(|o| o.token == token)
            .ok_or_else(|| runtime("委托占用已失效"))?;
        self.validate_reservation(symbol, order)?;
        if order.state != SendState::Reserved {
            return Err(runtime("委托已经开始发送"));
        }
        let replacement = if let Some((id, expected)) = &order.parent {
            let key = (symbol.to_owned(), id.clone());
            let (filled, remaining) = self
                .account
                .replacement(&key)
                .ok_or_else(|| runtime("原委托未核清"))?;
            if !same_fill(filled, *expected)
                || (order.qty > remaining && !same_fill(order.qty, remaining))
            {
                return Err(runtime("原委托成交已变化或可补数量不足"));
            }
            Some(key)
        } else {
            None
        };
        Ok((order.qty, replacement))
    }

    /// 发送前按预留数量占用原单的剩余量，拆单共享同一额度。
    pub fn sending(
        &mut self,
        symbol: &str,
        token: u64,
        id: &str,
        unit: Option<f64>,
    ) -> LedgerResult<()> {
        let (qty, replacement) = self.check_reservation(symbol, token)?;
        let state = if id.is_empty() {
            SendState::Sending
        } else {
            let key = (symbol.to_owned(), id.to_owned());
            if !self.account.submit(key.clone(), qty, unit) {
                return Err(crate::resident::invalid("报单编号重复或补单额度不足"));
            }
            self.register_submission(key);
            SendState::Registered(id.to_owned())
        };
        if let Some(key) = replacement {
            self.account.orders[&key].write().replaced += qty;
        }
        self.session
            .execution
            .reservations
            .get_mut(symbol)
            .unwrap()
            .state = state;
        Ok(())
    }

    pub fn fail_send(&mut self, symbol: &str, token: u64, rejected: bool) -> LedgerResult<bool> {
        let order = self
            .session
            .execution
            .reservations
            .get(symbol)
            .filter(|r| r.token == token)
            .ok_or_else(|| runtime("委托占用已失效"))?;
        let mut unknown = !rejected && order.state != SendState::Reserved;
        if rejected && order.state != SendState::Reserved {
            if let SendState::Registered(id) = &order.state {
                let key = (symbol.to_owned(), id.clone());
                if self.account.not_sent(&key) {
                    self.session.execution.owned.remove(&key);
                    self.session.managed.remove(&key);
                    self.session.cash_holds.remove(&key);
                } else {
                    // 回报已到，不能按同步拒单释放补单额度。
                    unknown = true;
                }
            }
            if !unknown {
                order.release_replacement(symbol, &self.account);
            }
        }
        // 没有预登记委托号时，同品种回报可能来自本次发送。早到和迟到回报都须停单核对。
        if unknown && order.state == SendState::Sending {
            self.session
                .execution
                .unknown_without_id
                .insert(symbol.into());
        }
        self.session.execution.finish_send(symbol);
        if unknown {
            self.unknown.insert(symbol.into());
            self.invalidate_orders("发送结果未知，等待柜台核对".into());
            return Ok(true);
        }
        Ok(false)
    }
}

#[derive(Default)]
pub struct FuturesRun {
    protect: Option<bool>,
    pub(crate) target: (f64, f64),
    legs: std::collections::VecDeque<crate::futures::TargetLeg>,
}

impl SymbolExecution {
    pub(crate) fn dispatch_sides(
        &mut self,
        position: &crate::sizing::PlanPosition,
        goal: (f64, f64),
    ) -> Dispatch {
        self.baseline = Some(position.net());
        let reduced = (position.long.min(goal.0), position.short.min(goal.1));
        let close = !same(position.long, reduced.0) || !same(position.short, reduced.1);
        let open = !same(goal.0, reduced.0) || !same(goal.1, reduced.1);
        // 即使净仓不变，也须在开仓前和最终结算核对两侧持仓。
        self.futures = Some(FuturesRun {
            target: reduced,
            ..Default::default()
        });
        (
            close.then_some(reduced.0 - reduced.1),
            open,
            !close && !open,
        )
    }

    pub(crate) fn start_sides(
        &mut self,
        book: &Resident,
        symbol: &str,
        goal: (f64, f64),
        opening: bool,
    ) -> LedgerResult<()> {
        let (_, long, short, ..) = book.position_quantities(symbol)?;
        let target = if opening {
            goal
        } else {
            self.futures
                .as_ref()
                .ok_or_else(|| runtime("缺少减仓目标"))?
                .target
        };
        let mut run = FuturesRun {
            target,
            ..Default::default()
        };
        let offset = if opening { "open" } else { "close" };
        if !same(long, target.0) {
            if (target.0 > long) != opening {
                return Err(runtime("多头持仓变化，需重新规划"));
            }
            run.legs.push_back((opening, offset, (target.0, short)));
        }
        if !same(short, target.1) {
            if (target.1 > short) != opening {
                return Err(runtime("空头持仓变化，需重新规划"));
            }
            run.legs.push_back((!opening, offset, target));
        }
        self.futures = Some(run);
        Ok(())
    }

    pub(crate) fn start_futures(
        &mut self,
        book: &Resident,
        symbol: &str,
        target: f64,
        clear: bool,
    ) -> LedgerResult<()> {
        let (goal, legs) = book.plan_target(symbol, target, clear)?;
        self.phase_target = None;
        self.futures = Some(FuturesRun {
            // 只有清仓和保护今仓的调仓进入分腿计划。
            protect: Some(!clear),
            target: goal,
            legs: legs.into(),
        });
        Ok(())
    }

    pub(crate) fn futures_step(
        &mut self,
        book: &Resident,
        symbol: &str,
        advance: bool,
    ) -> LedgerResult<bool> {
        book.require_run(None)?;
        let (_, long, short, ..) = book.position_quantities(symbol)?;
        let position = (long, short);
        if advance
            && (!book.session.complete
                || book.session.has_active(symbol)
                || book.blocked()
                || book.unknown.contains(symbol))
        {
            return Err(runtime("委托或成交尚未核清，停止后续下单"));
        }
        let plan = self
            .futures
            .as_mut()
            .ok_or_else(|| runtime("期货执行上下文已结束"))?;
        if advance {
            if book.session.execution.reservations.contains_key(symbol)
                || !plan
                    .legs
                    .front()
                    .is_some_and(|leg| same(leg.2 .0, position.0) && same(leg.2 .1, position.1))
            {
                return Err(runtime("开平持仓尚未确认，停止后续下单"));
            }
            plan.legs.pop_front();
        }
        let Some(&(buy, offset, (next_long, next_short))) = plan.legs.front() else {
            return Ok(false);
        };
        if let Some(protect) = plan.protect {
            book.validate_futures_order(
                symbol,
                !buy,
                ((next_long - next_short) - (long - short)).abs(),
                offset != "open",
                protect,
            )?;
        }
        Ok(true)
    }
}

#[derive(PartialEq, Eq)]
pub(crate) enum SendState {
    Reserved,
    Sending,
    Registered(String),
}

#[derive(Clone, Copy)]
pub struct BasePosition {
    pub net: f64,
    pub opposite: f64,
    pub max_reduce: f64,
}

pub(crate) struct Reservation {
    pub(crate) managed: Option<Allocation>,
    pub(crate) leg: u64,
    pub(crate) handle: u64,
    pub(crate) parent: Option<(String, f64)>,
    limit: VolumeLimit,
    protect: Option<bool>,
    pub(crate) token: u64,
    pub(crate) buy: bool,
    pub(crate) qty: f64,
    market: bool,
    pub(crate) price: f64,
    pub(crate) opening: bool,
    split: Option<bool>,
    pub(crate) state: SendState,
    // Only until this send completes. Release all unmatched callback references
    // with the reservation, including on synchronous failure.
    pub(crate) early_traces: Vec<(String, std::num::NonZeroU128)>,
}

impl Reservation {
    pub(crate) fn side(&self) -> OrderSide {
        OrderSide::from_order(self.buy, !self.opening)
    }

    pub(crate) fn direct(&self) -> Option<OrderSide> {
        matches!(self.limit, VolumeLimit::Direct { .. }).then(|| self.side())
    }

    pub(crate) fn release_replacement(&self, symbol: &str, account: &crate::Account) {
        if let Some((id, _)) = &self.parent {
            account.orders[&(symbol.to_owned(), id.clone())]
                .write()
                .replaced -= self.qty;
        }
    }
}

impl SymbolExecution {
    pub(crate) fn opening_leg(&self, buy: bool) -> bool {
        self.futures
            .as_ref()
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

pub struct SubmissionReceipt {
    pub key: Key,
    pub info: crate::activity::OrderInfo,
    pub snapshot: Option<(String, f64)>,
}

impl From<crate::activity::OrderRow> for SubmissionReceipt {
    fn from(row: crate::activity::OrderRow) -> Self {
        Self {
            key: row.key,
            info: row.info,
            snapshot: Some((row.status, row.filled)),
        }
    }
}

impl Resident {
    pub fn submitted(
        &mut self,
        symbol: &str,
        token: Option<u64>,
        receipt: SubmissionReceipt,
        sampled: String,
    ) -> LedgerResult<()> {
        use crate::activity::{BUY, LIMIT_ORDER, MARKET_ORDER, SELL};
        use crate::order_state::OrderState;
        let SubmissionReceipt {
            key,
            mut info,
            snapshot,
        } = receipt;
        if key.0 != symbol || key.1.trim().is_empty() {
            return Err(runtime("下单回执缺少正确的品种或委托号"));
        }
        let reservation = self.session.execution.reservations.get(symbol);
        let state = if let Some((status, filled)) = snapshot {
            OrderState::observed(&status, filled, info.volume)
                .map_err(|_| runtime("下单回执的状态或数量无效"))?
        } else {
            let r = reservation.ok_or_else(|| runtime("委托占用已失效"))?;
            info.offset = match (r.opening, r.split) {
                (true, _) => "OPEN",
                (_, Some(true)) => "CLOSETODAY",
                (_, Some(false)) => "CLOSEYESTERDAY",
                _ => "CLOSE",
            }
            .into();
            info.direction = if r.buy { BUY } else { SELL }.into();
            info.order_type = if r.market { MARKET_ORDER } else { LIMIT_ORDER }.into();
            info.volume = r.qty;
            info.price = r.price;
            info.created.clone_from(&sampled);
            info.updated.clone_from(&sampled);
            OrderState::Unobserved
        };
        if let Some(token) = token {
            let r = reservation
                .filter(|r| r.token == token)
                .ok_or_else(|| runtime("委托占用已失效"))?;
            let registered = match &r.state {
                SendState::Reserved => return Err(runtime("委托尚未开始发送")),
                SendState::Sending => false,
                SendState::Registered(id) if id == &key.1 => true,
                SendState::Registered(_) => return Err(runtime("报单回执编号不一致")),
            };
            // 柜台推送可以先于回执。仅本次发送已登记的委托号可被再次认领。
            let owner = self.session.execution.owned.get(&key);
            if info.direction != if r.buy { BUY } else { SELL }
                || !same_fill(info.volume, r.qty)
                // 常驻和条件退出不属于执行腿，仍须与本次登记编号和账本提交标志同时匹配。
                || owner.map(|o| o.seq) != (registered && r.leg != 0).then_some(token)
                || self
                    .account
                    .orders
                    .get(&key)
                    .is_some_and(|o| o.read().submitted != registered)
            {
                return Err(runtime("下单回执与当前发送占用不符"));
            }
        }
        let source = crate::activity::Update::Submission {
            close: reservation
                .filter(|r| !r.opening)
                .map(|r| crate::resident::sign(!r.buy)),
            today: reservation.and_then(|r| r.split),
        };
        self.observe(key.clone(), info, state, source, sampled)?;
        self.settle_trades();
        self.refresh_order_trades(&key);
        self.register_submission(key);
        if token.is_some() {
            self.session.execution.finish_send(symbol);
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

    pub(crate) fn execution_orders(&self) -> HashMap<String, Vec<Evidence>> {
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
    pub(crate) fn settlement_position(
        &self,
        symbol: &str,
        degraded: bool,
    ) -> Option<crate::resident::PositionQuantities> {
        if degraded
            || self.interruption().is_some()
            || self.blocked()
            || self.session.basis.as_ref().is_some_and(|b| b.degraded)
        {
            None
        } else {
            self.position_quantities(symbol).ok()
        }
    }
    pub(crate) fn settlement(
        &self,
        symbol: &str,
        task: Option<&SymbolExecution>,
        rows: &[Evidence],
        degraded: bool,
    ) -> (f64, crate::execution::Outcome) {
        let position = self.settlement_position(symbol, degraded);
        let net = position.map_or(f64::NAN, |p| p.0);
        let start = task.and_then(|t| t.baseline).unwrap_or(f64::NAN);
        let target = task.and_then(|t| t.goal());
        let mut outcome = crate::execution::outcome(start, net, target, rows);
        if let Some(t) = task.filter(|t| t.clear_sides || t.futures.is_some()) {
            outcome.5 &= position.is_some_and(|p| t.sides_reached(p));
        }
        (net, outcome)
    }
}

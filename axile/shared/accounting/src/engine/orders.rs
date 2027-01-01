//! 协程发出意图，账本负责拆单、操作占用、撤单确认与替换。
//! 逻辑委托只是本轮归属索引上的一组 id。改价沿用原句柄，成交量始终读真实委托。
use super::*;
use crate::activity::{Order, TradeRow};
use crate::resident::PositionQuantities;
use crate::session::Ownership;

pub type PositionView = (
    Option<PositionQuantities>,
    (f64, f64, f64, bool, bool, bool),
    (f64, f64, f64, f64, bool),
);
pub type OrderView = (Vec<String>, &'static str, f64, f64, f64, f64, f64);
pub type QuoteRequest = (Option<f64>, f64, bool, bool);

fn repair_fill(key: &Key, order: &Order) -> Option<Action> {
    match order.gap()? {
        Gap::Trades => Some(Action::Trades(key.clone())),
        Gap::Report => Some(Action::Reconcile(key.clone())),
    }
}

pub enum Intent {
    Direct(OrderRequest),
    Submit(QuoteRequest),
    Cancel(u64),
    Replace(u64, QuoteRequest),
    Exercise(String, u64, bool, f64),
    // 先按改价额度撤单，核清后由策略重新读盘口决定是否补报。
    PrepareReplace(u64),
}

impl Intent {
    fn handle(&self) -> Option<u64> {
        match self {
            Self::Cancel(h) | Self::PrepareReplace(h) | Self::Replace(h, _) => Some(*h),
            _ => None,
        }
    }
}

pub struct Submission {
    pub buy: bool,
    pub market: bool,
    pub quantity: f64,
    pub price: f64,
    pub offset: &'static str,
    pub side: Option<&'static str>,
    pub reduce_only: bool,
    pub parent: Option<(String, f64)>,
    pub handle: u64,
    pub intent: u64,
}

impl Submission {
    pub fn new(
        buy: bool,
        market: bool,
        quantity: f64,
        price: f64,
        offset: &'static str,
        dual: bool,
    ) -> Self {
        let closing = offset != "open";
        Self {
            buy,
            market,
            quantity,
            offset,
            price: if market { 0. } else { price },
            side: dual.then_some(position_side(buy, closing)),
            reduce_only: dual && closing,
            parent: None,
            handle: 0,
            intent: 0,
        }
    }
}

pub(super) struct Operation {
    ticket: u64,
    intent: Intent,
    side: Option<OrderSide>,
    pub deadline: f64,
    cancels: HashSet<String>,
    next_check: f64,
    pieces: Option<VecDeque<Submission>>,
    exercise: Option<String>,
    pub(super) result: Option<Result<&'static str, Failure>>,
}

impl Operation {
    fn new(ticket: u64, intent: Intent, deadline: f64) -> Self {
        Self {
            ticket,
            intent,
            side: None,
            deadline,
            cancels: HashSet::new(),
            next_check: 0.,
            pieces: None,
            exercise: None,
            result: None,
        }
    }
    fn handle(&self) -> u64 {
        self.intent.handle().unwrap_or(self.ticket)
    }
    fn cancel(&self) -> bool {
        matches!(self.intent, Intent::Cancel(_) | Intent::PrepareReplace(_))
    }
}

pub(super) struct Wait {
    ticket: u64,
    deadline: f64,
    condition: Condition,
}

pub enum Condition {
    Until,
    Quote(bool),
    Market(bool),
    Trade,
    Order(u64, Option<bool>),
}

pub enum Watch {
    Ready(&'static str, Option<Box<TradeRow>>),
    Pending(u64),
}

impl Condition {
    fn poll(
        &self,
        book: &Resident,
        leg: u64,
        fills_read: &mut HashSet<usize>,
        now: f64,
        deadline: f64,
    ) -> LedgerResult<Option<(&'static str, Option<TradeRow>)>> {
        let expired = now >= deadline;
        let status = match self {
            Self::Until if expired => Some("ready"),
            Self::Quote(true) | Self::Market(true) => Some("ready"),
            Self::Order(handle, quote) => match book.order_view(leg, *handle, false)?.1 {
                terminal @ ("filled" | "cancelled" | "rejected") => Some(terminal),
                _ if *quote == Some(true) => Some("quote"),
                _ => None,
            },
            Self::Trade => {
                if let Some(trade) = book.next_fill(leg, fills_read) {
                    return Ok(Some(("ready", Some(trade))));
                }
                None
            }
            _ => None,
        };
        Ok(status.or(expired.then_some("timeout")).map(|s| (s, None)))
    }
}

impl Resident {
    fn owned_orders(
        &self,
        leg: u64,
        handle: Option<u64>,
    ) -> impl Iterator<Item = (&Key, &Ownership)> {
        self.session
            .execution
            .owned
            .iter()
            .filter(move |(_, o)| o.leg == leg && handle.is_none_or(|h| h == o.handle))
    }

    // 只统计本腿的实单。累计和逐笔存在缺口时不能把执行判为完成。
    pub(crate) fn leg_progress(&self, leg: u64) -> LedgerResult<(f64, f64, bool)> {
        let (mut filled, mut pending, mut settled) = (0., 0., true);
        for (key, _) in self.owned_orders(leg, None) {
            let order = self
                .account
                .orders
                .get(key)
                .ok_or_else(|| runtime("执行腿委托尚未核清"))?
                .read();
            let fill = order.view();
            filled += fill.effective;
            settled &= order.terminal() && fill.gap.is_none();
            if !order.terminal() {
                pending += fill.remaining;
            }
        }
        Ok((filled, pending, settled))
    }

    fn require_handle(&self, leg: u64, handle: u64) -> LedgerResult<()> {
        if self.owned_orders(leg, Some(handle)).next().is_none() {
            return Err(runtime("委托不属于当前执行"));
        }
        Ok(())
    }

    fn leg_orders(&self, leg: u64, handle: Option<u64>) -> Vec<(&Key, &Ownership)> {
        let mut keys: Vec<_> = self.owned_orders(leg, handle).collect();
        keys.sort_unstable_by_key(|(_, o)| o.seq);
        keys
    }

    fn next_fill(&self, leg: u64, read: &mut HashSet<usize>) -> Option<TradeRow> {
        let mut next = None;
        for (key, _) in self.owned_orders(leg, None) {
            let order = self.account.orders[key].read();
            for (index, (_, t)) in order.fills.iter().enumerate() {
                let Some(seq) = t.read().booked else { continue };
                if !read.contains(&seq) && next.is_none_or(|(old, _, _)| old > seq) {
                    next = Some((seq, key, index));
                }
            }
        }
        let (seq, key, index) = next?;
        read.insert(seq);
        let order = self.account.orders[key].read();
        let (id, trade) = &order.fills[index];
        let row = order.fill_row(id, &trade.read());
        Some(row)
    }

    pub(super) fn order_view(
        &self,
        leg: u64,
        handle: u64,
        details: bool,
    ) -> LedgerResult<OrderView> {
        let mut keys = Vec::new();
        let mut initial_price = 0.;
        let (mut quantity, mut filled, mut pending, mut price) = (0., 0., 0., 0.);
        let (mut rejected, mut sent, mut terminal, mut aligned) = (false, false, true, true);
        let mut found = false;
        for (key, owner) in self.owned_orders(leg, Some(handle)) {
            found = true;
            let order = self.account.orders[key].read();
            if details {
                keys.push((owner.seq, key, order.info.price));
            }
            if owner.parent.is_none() {
                quantity += order.info.volume
            }
            let fill = order.view();
            filled += fill.effective;
            if !order.terminal() {
                pending += fill.remaining;
                terminal = false;
            }
            rejected |= fill.status == crate::activity::REJECTED;
            sent |= order.state == crate::order_state::OrderState::Unobserved;
            aligned &= fill.gap.is_none();
        }
        if !found {
            return Err(runtime("委托不属于当前执行"));
        }
        if details {
            keys.sort_unstable_by_key(|(seq, _, _)| *seq);
            initial_price = keys[0].2;
            price = keys.last().unwrap().2;
        }
        let ids = keys.into_iter().map(|(_, k, _)| k.1.clone()).collect();
        let state = if terminal && !aligned {
            "reconciling"
        } else if terminal && crate::execution::same_fill(filled, quantity) {
            "filled"
        } else if terminal && rejected {
            "rejected"
        } else if terminal {
            "cancelled"
        } else if filled > 0. {
            "partial"
        } else if sent {
            "sent"
        } else {
            "accepted"
        };
        Ok((ids, state, quantity, filled, pending, price, initial_price))
    }
}

impl Driver {
    pub fn strategy_orders(&self, book: &Resident, run: &str, leg: u64) -> LedgerResult<Vec<u64>> {
        self.require_owner(book, run)?;
        self.instance(leg)?;
        let mut seen = HashSet::new();
        Ok(book
            .leg_orders(leg, None)
            .into_iter()
            .filter_map(|(_, o)| seen.insert(o.handle).then_some(o.handle))
            .collect())
    }

    pub fn strategy_trades(
        &self,
        book: &Resident,
        run: &str,
        leg: u64,
        handle: Option<u64>,
    ) -> LedgerResult<Vec<TradeRow>> {
        self.require_owner(book, run)?;
        self.instance(leg)?;
        let mut rows = Vec::new();
        for (key, _) in book.leg_orders(leg, handle) {
            let order = book.account.orders[key].read();
            for (id, entity) in &order.fills {
                let trade = entity.read();
                rows.push((trade.booked, order.fill_row(id, &trade)));
            }
        }
        rows.sort_by_key(|row| row.0);
        Ok(rows.into_iter().map(|(_, t)| t).collect())
    }

    pub fn strategy_position(
        &self,
        book: &Resident,
        run: &str,
        leg: u64,
    ) -> LedgerResult<PositionView> {
        self.require_owner(book, run)?;
        let job = self.target_job(leg)?;
        job.instance.view(book, &job.target)
    }

    pub fn strategy_order(
        &self,
        book: &Resident,
        run: &str,
        leg: u64,
        handle: u64,
    ) -> LedgerResult<OrderView> {
        self.require_owner(book, run)?;
        self.instance(leg)?;
        book.order_view(leg, handle, true)
    }

    pub fn watch(
        &mut self,
        book: &mut Resident,
        run: &str,
        leg: u64,
        condition: Condition,
        deadline: Option<f64>,
        now: Option<f64>,
    ) -> LedgerResult<Watch> {
        self.require_owner(book, run)?;
        let active = self.stop.is_none() && !book.account.invalid;
        let job = self.instance_mut(leg)?;
        job.orders.watch(book, condition, deadline, now, active)
    }

    pub fn withdraw(&mut self, run: &str, leg: u64, ticket: u64) {
        if self.run != run || ticket == 0 {
            return;
        }
        let Ok(job) = self.instance_mut(leg) else {
            return;
        };
        job.orders.withdraw(ticket, job.pending.is_some());
    }

    pub fn market_event(&mut self, run: &str, leg: u64, trade: bool) -> bool {
        if self.run != run {
            return false;
        }
        let Ok(job) = self.instance_mut(leg) else {
            return false;
        };
        job.orders.market_event(trade)
    }

    pub fn request(
        &mut self,
        book: &mut Resident,
        run: &str,
        leg: u64,
        intent: Intent,
        deadline: Option<f64>,
    ) -> LedgerResult<u64> {
        self.require_owner(book, run)?;
        let ticket = book.ticket();
        if self.stop.is_some() {
            return Err(runtime("执行正在终止"));
        }
        if deadline.is_some_and(|t| !t.is_finite()) {
            return Err(invalid("操作截止时间无效"));
        }
        let deadline = deadline
            .unwrap_or(f64::INFINITY)
            .min(self.deadline.unwrap_or(f64::INFINITY));
        let job = self.instance_mut(leg)?;
        let (intent, side) = job.authorize_intent(book, intent)?;
        let mut op = Operation::new(ticket, intent, deadline);
        op.side = side;
        job.orders.enqueue(
            book,
            op,
            job.error.as_ref(),
            job.option,
            job.rules.clear || job.permission != TradingPermission::Target,
        )
    }
}

impl OrderSession {
    fn watch(
        &mut self,
        book: &mut Resident,
        condition: Condition,
        deadline: Option<f64>,
        now: Option<f64>,
        active: bool,
    ) -> LedgerResult<Watch> {
        let leg = self.id;
        if self.returned || deadline.is_some_and(|v| !v.is_finite()) {
            return Err(invalid("等待请求无效"));
        }
        let deadline = deadline.unwrap_or(f64::INFINITY);
        // 同一条成交只能交给一个等待者，后登记的协程不能抢走前一个的成交。
        let queued_trade = matches!(condition, Condition::Trade)
            && self
                .waits
                .iter()
                .any(|w| matches!(w.condition, Condition::Trade));
        if let Some(now) = now.filter(|_| active && !queued_trade) {
            if let Some((status, trade)) =
                condition.poll(book, leg, &mut self.fills_read, now, deadline)?
            {
                return Ok(Watch::Ready(status, trade.map(Box::new)));
            }
        } else if let Condition::Order(handle, _) = condition {
            book.require_handle(leg, handle)?;
        }
        let ticket = book.ticket();
        self.waits.push(Wait {
            ticket,
            condition,
            deadline,
        });
        Ok(Watch::Pending(ticket))
    }

    fn withdraw(&mut self, ticket: u64, pending: bool) {
        self.waits.retain(|w| w.ticket != ticket);
        let ops = &mut self.operations;
        let Some(index) = ops.iter().position(|o| o.ticket == ticket) else {
            return;
        };
        if index > 0 || (!pending && ops[0].pieces.is_none() && ops[0].cancels.is_empty()) {
            ops.remove(index);
        } else {
            // 已进入交易接口的调用须保留归属，等回执后再收回可能已发出的订单。
            ops[0].result = Some(Ok("withdrawn"));
        }
    }

    fn market_event(&mut self, trade: bool) -> bool {
        let mut wake = false;
        for w in &mut self.waits {
            let ready = match (&mut w.condition, trade) {
                (Condition::Market(ready), true)
                | (Condition::Quote(ready) | Condition::Order(_, Some(ready)), false) => ready,
                _ => continue,
            };
            wake |= !*ready;
            *ready = true;
        }
        wake
    }

    fn enqueue(
        &mut self,
        book: &Resident,
        op: Operation,
        error: Option<&Failure>,
        option: bool,
        no_retain: bool,
    ) -> LedgerResult<u64> {
        let intent = &op.intent;
        if self.returned {
            return Err(runtime("策略已退出"));
        }
        if let Some(h) = intent.handle() {
            book.require_handle(self.id, h)?;
            if self.leave.get(&h) == Some(&LeaveOrder::CancelUnconfirmed) {
                return Err(runtime("撤单尚未核清，禁止重复撤单和替换"));
            }
        }
        if !matches!(intent, Intent::Cancel(_)) {
            if let Some(e) = error {
                return Err(runtime(e.message.clone()));
            }
        }
        if let Intent::Submit((qty, price, market, keep))
        | Intent::Replace(_, (qty, price, market, keep)) = intent
        {
            if option
                || !price.is_finite()
                || (!*market && *price <= 0.)
                || qty.is_some_and(|q| q <= 0. || !q.is_finite())
            {
                return Err(invalid("委托意图价格或数量无效"));
            }
            if *keep && no_retain {
                return Err(runtime("清仓不能保留挂单"));
            }
        }
        let ticket = op.ticket;
        self.operations.push_back(op);
        Ok(ticket)
    }
}

pub fn position_side(buy: bool, closing: bool) -> &'static str {
    if buy == closing {
        "SHORT"
    } else {
        "LONG"
    }
}

impl TradingInstance {
    fn closing(&self, p: PositionQuantities, target: &TargetExecution) -> bool {
        if target.plan.opening_leg(target.leg.buy) {
            return false;
        }
        if self.rules.dual || self.rules.offset {
            if target.leg.buy {
                p.2 > 0.
            } else {
                p.1 > 0.
            }
        } else if target.leg.buy {
            p.0 < 0.
        } else {
            p.0 > 0.
        }
    }
    fn orderable(
        &self,
        quantity: f64,
        position: PositionQuantities,
        buy: bool,
        closing: bool,
    ) -> LedgerResult<f64> {
        let step = if closing {
            self.rules.min_quantity.reduce_step.or(self.rules.step)
        } else {
            self.rules.step
        };
        let mut qty = match step {
            Some(step) => crate::sizing::quantize(quantity, step)?,
            None => quantity,
        };
        if self.rules.stock {
            qty = stock_order_quantity(
                &self.symbol,
                qty,
                !buy && qty == position.1 && qty == position.3,
                self.rules.stock_lot,
                self.rules.limit.1.filter(|_| self.reduction.is_none()),
            );
        }
        Ok(qty)
    }

    fn view(&self, book: &Resident, execution: &TargetExecution) -> LedgerResult<PositionView> {
        let leg = &execution.leg;
        let target = execution.target();
        let (filled, mut pending, mut terminal) = book.leg_progress(self.orders.id)?;
        if let Some(order) = book
            .session
            .execution
            .reservations
            .get(&self.symbol)
            .filter(|o| o.leg == self.orders.id)
        {
            if !matches!(order.state, crate::execution::SendState::Registered(_)) {
                pending += order.qty;
            }
            terminal = false;
        }
        let quantity = self
            .reduction
            .as_ref()
            .map_or_else(|| (target - leg.start).abs(), |r| r.quantity);
        let remaining = (quantity - filled).max(0.);
        let Ok(p) = book.position_quantities(&self.symbol) else {
            return Ok((
                None,
                (
                    leg.start,
                    target,
                    leg.started,
                    leg.buy,
                    self.reduction.is_some() || (target - leg.start) * leg.start < 0.,
                    self.rules.clear,
                ),
                (filled, pending, remaining, 0., false),
            ));
        };
        let closing = self.reduction.is_some() || self.closing(p, execution);
        let (available, complete) = if self.reduction.is_some() {
            (remaining, crate::execution::same_fill(filled, quantity))
        } else {
            let residual = if leg.buy { target - p.0 } else { p.0 - target };
            (
                residual.min(remaining),
                same(target, p.0) && same(remaining, 0.),
            )
        };
        let mut available = (available - pending).max(0.);
        if closing {
            available = available.min(if leg.buy { p.4 } else { p.3 });
        }
        available = self.orderable(available, p, leg.buy, closing)?;
        let finished = terminal && complete;
        Ok((
            Some(p),
            (
                leg.start,
                target,
                leg.started,
                leg.buy,
                closing,
                self.rules.clear,
            ),
            (filled, pending, remaining, available, finished),
        ))
    }

    pub(super) fn resolve_waits(&mut self, book: &Resident, now: f64, batch: &mut Batch) {
        let leg = &mut self.orders;
        leg.waits.retain(|w| {
            if let Some(f) = self.error.as_ref().filter(|_| book.account.invalid) {
                batch.complete(leg.instance, w.ticket, Err(f.clone()), 0, None);
                return false;
            }
            match w
                .condition
                .poll(book, leg.id, &mut leg.fills_read, now, w.deadline)
            {
                Ok(Some((status, trade))) => {
                    batch.complete(leg.instance, w.ticket, Ok(status), 0, trade)
                }
                Ok(None) => {
                    batch.by(w.deadline);
                    return true;
                }
                Err(error) => batch.complete(leg.instance, w.ticket, Err(error.into()), 0, None),
            }
            false
        });
    }
}

// 交易所的整手上限可能无法覆盖最后一手。给尾单留足最小量，永不凑大委托。
/// 试算与发送共用股票单笔上限和零股卖清规则。
pub fn stock_order_quantity(
    symbol: &str,
    requested: f64,
    sell_all: bool,
    lot: Option<(u32, u32)>,
    cap: Option<u64>,
) -> f64 {
    let qty = cap.map_or(requested, |n| requested.min(n as f64));
    if sell_all && qty == requested {
        return qty;
    }
    let (minimum, step) = lot.unwrap_or_else(|| {
        if symbol.ends_with(".SH") && (symbol.starts_with("688") || symbol.starts_with("689")) {
            (200, 1)
        } else {
            (100, 100)
        }
    });
    if qty >= f64::from(minimum) {
        qty - qty % f64::from(step)
    } else {
        0.
    }
}

// 暂时可用量只限制本笔。为余量预留足够的最小手数，不能把临时冻结当成后续每笔的上限。
fn next_units(total: u64, available: u64, min: u64, max: u64) -> Result<u64, Failure> {
    let first = total.min(available).min(max);
    let below = |message| Failure::blocked("COMMON.SIZING.BELOW_MIN_QUANTITY", message);
    if min == 0 || first < min {
        return Err(below("下单数量低于最小手数"));
    }
    let more = (total - first).div_ceil(max);
    if more >= total / min {
        return Err(below("委托无法按上下限完整拆分"));
    }
    Ok(first.min(total - more * min))
}

fn chunks(qty: f64, (minimum, maximum): (Option<u64>, Option<u64>)) -> Result<Vec<f64>, Failure> {
    if minimum.is_none() && maximum.is_none() {
        return Ok(vec![qty]);
    }
    if qty.fract() != 0. {
        return Err(Failure::failed("合约委托数量必须是整手"));
    }
    let mut left = qty as u64;
    let mut out = Vec::new();
    loop {
        let q = next_units(left, left, minimum.unwrap_or(1), maximum.unwrap_or(left))?;
        out.push(q as f64);
        left -= q;
        if left == 0 {
            return Ok(out);
        }
    }
}

impl OrderLots {
    pub fn capped(mut self, cap: Option<u64>) -> Self {
        self.max = self
            .max
            .into_iter()
            .chain(cap.map(|n| n as f64))
            .reduce(f64::min);
        self
    }

    // 逐笔退出与完整拆单共享数量格点和尾量约束，每次只取当前能提交的一笔。
    pub fn next_close(self, total: f64, available: f64) -> Result<f64, Failure> {
        let step = self.step;
        let units = |n| Ok::<_, Failure>((crate::sizing::quantize(n, step)? / step).round() as u64);
        let total_units = units(total)?;
        if total_units == 0 || !same(total_units as f64 * step, total) {
            return Err(Failure::failed("退出数量不符合交易步长"));
        }
        let min = self.minimum.for_order(true).unwrap_or(step);
        let send = next_units(
            total_units,
            units(available)?,
            ((min / step - 1e-9).ceil() as u64).max(1),
            units(self.max.unwrap_or(total))?,
        )?;
        Ok(crate::sizing::quantize(send as f64 * step, step)?.min(total))
    }

    // 把数量和名义金额下限向上换算成步数，单笔上限向下取整，尾单也必须合法。
    fn chunks(
        self,
        quantity: f64,
        price: f64,
        closing: bool,
        notional: f64,
    ) -> Result<Vec<f64>, Failure> {
        let step = self.step;
        let aligned = crate::sizing::quantize(quantity, step)?;
        if aligned <= 0. {
            return Err(Failure::blocked(
                "COMMON.SIZING.BELOW_MIN_QUANTITY",
                "委托数量不足一个步长",
            ));
        }
        let Some(max) = self.max.filter(|v| aligned > *v) else {
            return Ok(vec![aligned]);
        };
        let max = (crate::sizing::quantize(max, step)? / step).round() as u64;
        let mut min = self.minimum.for_order(closing).unwrap_or(step);
        if !closing && notional > 0. && price > 0. {
            min = min.max(notional / price);
        }
        let min = ((min / step - 1e-9).ceil() as u64).max(1);
        let units = (aligned / step).round();
        if max == 0 || units / max as f64 > 10000. {
            return Err(Failure::failed("单笔上限无效或拆单数量过多"));
        }
        chunks(units, (Some(min), Some(max)))?
            .into_iter()
            .map(|n| Ok(crate::sizing::quantize(n * step, step)?))
            .collect()
    }
}

impl TradingInstance {
    fn split(
        &self,
        book: &Resident,
        q: QuoteRequest,
        op: &Operation,
        target: Option<&TargetExecution>,
    ) -> Result<VecDeque<Submission>, Failure> {
        book.check_submission(&self.symbol)?;
        let (requested, mut price, market, _) = q;
        if let Some(tick) = self.rules.tick.filter(|_| !market) {
            let aligned = crate::sizing::quantize(price, tick)?;
            let invalid = aligned <= 0. || (price - aligned).abs() > tick * 1e-8;
            trace!(op.ticket, price, tick, aligned, invalid);
            if invalid {
                return Err(Failure::blocked(
                    "COMMON.ORDER.PRICE_TICK",
                    "报价不符合最小价位",
                ));
            }
            price = aligned;
        }
        let (buy, closing, available, left) = match op.side {
            Some(side) => {
                let qty = requested.ok_or_else(|| Failure::failed("自主委托缺少数量"))?;
                let p = book.position_quantities(&self.symbol)?;
                let aligned = self.orderable(qty, p, side.buy(), side.closing())?;
                if !same(aligned, qty) || aligned <= 0. {
                    return Err(Failure::blocked(
                        "COMMON.SIZING.INVALID_QUANTITY",
                        "自主委托数量不符合交易单位",
                    ));
                }
                (side.buy(), side.closing(), qty, qty)
            }
            None => {
                let execution = target.ok_or_else(|| Failure::failed("委托缺少开平方向"))?;
                let (position, (_, _, _, buy, closing, _), (_, _, _, available, _)) =
                    self.view(book, execution)?;
                let left = match requested {
                    Some(qty) if qty < available => self.orderable(
                        qty,
                        position.ok_or_else(|| Failure::failed("无法确认委托持仓"))?,
                        buy,
                        closing,
                    )?,
                    _ => available,
                };
                (buy, closing, available, left)
            }
        };
        trace!(op.ticket, requested, available, self.rules.step, left,);
        if left <= 0. && available > 0. {
            return Err(Failure::blocked(
                "COMMON.SIZING.BELOW_MIN_QUANTITY",
                "数量低于最小委托单位",
            ));
        }
        let mut pieces = VecDeque::new();
        let handle = op.handle();
        let mut limits = Vec::new();
        if let Intent::Replace(h, _) = op.intent {
            let keys = book.leg_orders(self.orders.id, Some(h));
            for (key, _) in &keys {
                let Some((filled, quantity)) = book.account.replacement(key) else {
                    continue;
                };
                if quantity > 0. {
                    limits.push((Some((key.1.clone(), filled)), quantity));
                }
            }
        } else {
            limits.push((None, left));
        }
        let mut bounds = if market {
            self.rules.market
        } else {
            self.rules.limit
        };
        if self.rules.offset && !closing {
            let opening = if market {
                self.rules.open_market
            } else {
                self.rules.open_limit
            };
            bounds.0 = bounds.0.into_iter().chain(opening.0).max();
            bounds.1 = bounds.1.into_iter().chain(opening.1).min();
        }
        let (min, maximum) = bounds;
        let total = left.min(limits.iter().map(|(_, q)| q).sum());
        if total <= 0. {
            return Ok(pieces);
        }
        if let (TradingPermission::Direct(auth), Some(direction)) = (self.permission, op.side) {
            // 先整笔校验，避免超限请求在拆单后部分发出。每一笔发送时仍按最新事实复核。
            book.check_direct_budget(
                &self.symbol,
                direction,
                total,
                auth,
                self.rules.dual || self.rules.offset,
                book.position_quantities(&self.symbol)?,
            )?;
        }
        // 所有原单共享同一批今昨仓，先按总可补量规划一次，再按原单额度切分。
        let mut legs = if let Some(r) = &self.reduction {
            vec![(total, r.offset)]
        } else if closing && self.rules.offset {
            let p = self
                .rules
                .close
                .as_ref()
                .ok_or_else(|| Failure::failed("缺少交易所平仓规则"))?;
            crate::futures::plan_close(book, &self.symbol, !buy, total, p)
                .map_err(Failure::failed)?
        } else {
            vec![(total, if closing { "close" } else { "open" })]
        };
        let lots = self.rules.lots.map(|pair| pair[usize::from(market)]);
        let minimum = lots
            .map_or(self.rules.min_quantity, |r| r.minimum)
            .for_order(closing);
        for (parent, mut amount) in limits {
            for (capacity, offset) in &mut legs {
                let mut volume = amount.min(*capacity);
                // left 已按步长对齐，只有原单或分腿缩量后才需重算。
                if let Some(step) = self
                    .rules
                    .step
                    .filter(|_| volume < left && self.rules.lots.is_none())
                {
                    volume = crate::sizing::quantize(volume, step)?;
                }
                if volume <= 0. {
                    continue;
                }
                trace!(op.ticket, amount, capacity, volume, min, maximum,);
                let parts = match lots {
                    Some(r) => r.chunks(volume, price, closing, self.rules.min_notional)?,
                    None => chunks(volume, bounds)?,
                };
                for quantity in parts {
                    trace!(
                        op.ticket,
                        quantity,
                        price,
                        offset,
                        minimum,
                        self.rules.min_notional,
                        closing,
                    );
                    if crate::sizing::below_quantity(quantity, minimum) {
                        return Err(Failure::blocked(
                            "COMMON.SIZING.BELOW_MIN_QUANTITY",
                            "委托量小于交易所最小数量",
                        ));
                    }
                    if !closing
                        && crate::sizing::below_notional(quantity, price, self.rules.min_notional)?
                    {
                        return Err(Failure::blocked(
                            "COMMON.SIZING.BELOW_MIN_NOTIONAL",
                            "委托金额小于最小名义金额",
                        ));
                    }
                    pieces.push_back(Submission {
                        parent: parent.clone(),
                        intent: op.ticket,
                        handle,
                        ..Submission::new(buy, market, quantity, price, offset, self.rules.dual)
                    });
                    amount -= quantity;
                    *capacity -= quantity;
                }
            }
        }
        Ok(pieces)
    }

    fn send(
        &mut self,
        action: Action,
        book: &mut Resident,
        batch: &mut Batch,
        target: Option<&TargetExecution>,
    ) -> LedgerResult<()> {
        let ticket = book.ticket();
        if let Action::Submit(piece) = &action {
            let budget = match self.permission {
                TradingPermission::Direct(limits) => crate::execution::SubmissionBudget {
                    managed: None,
                    limit: crate::execution::VolumeLimit::Direct {
                        limits,
                        hedged: self.rules.dual || self.rules.offset,
                    },
                    protect: self.rules.managed().then_some(true),
                },
                TradingPermission::Target => target
                    .ok_or_else(|| runtime("调仓委托缺少授权"))?
                    .plan
                    .budget(piece)?,
                TradingPermission::ReduceOnly(side) => {
                    if piece.buy != (side == PositionSide::Short) || piece.offset == "open" {
                        return Err(runtime("减仓权限禁止开仓或反向平仓"));
                    }
                    let request = self
                        .reduction
                        .as_ref()
                        .ok_or_else(|| runtime("减仓请求已失效"))?;
                    crate::execution::SubmissionBudget {
                        managed: Some(crate::managed::Managed {
                            owner: format!("exit:{}", request.id),
                            preserve: false,
                            side: OrderSide::from_order(piece.buy, true),
                            unit_cost: 0.,
                            band: None,
                            max_position: 0.,
                        }),
                        limit: crate::execution::VolumeLimit::Reduction(request.quantity),
                        protect: None,
                    }
                }
            };
            book.reserve(&self.symbol, piece, budget, ticket, self.orders.id)?;
        }
        self.pending = Some(ticket);
        batch.commands.push(Command {
            ticket,
            leg: self.orders.id,
            symbol: self.symbol.clone(),
            action,
        });
        Ok(())
    }

    // 同一品种发送串行。旧单的柜台累计成交与逐笔成交相符之前，不产生替换请求。
    fn step(
        &mut self,
        book: &mut Resident,
        op: &mut Operation,
        now: f64,
        batch: &mut Batch,
        target: Option<&TargetExecution>,
    ) -> Result<Option<Action>, Failure> {
        if op.pieces.as_ref().is_some_and(VecDeque::is_empty) {
            op.result = Some(Ok("sent"));
            return Ok(None);
        }
        // 意图可在前一笔撤单或审计失败前入队，出队时仍须服从失败状态。
        if let Some(error) = &self.error {
            if !op.cancel()
                || self.orders.leave.get(&op.handle()) == Some(&LeaveOrder::CancelUnconfirmed)
            {
                return Err(error.clone());
            }
        }
        if now >= op.deadline {
            // 撤单排队或回执传输期间可能已成交。先读终态与逐笔，过期只禁止新发送。
            if op.pieces.is_none() && op.intent.handle().is_some() {
                let status = book.order_view(self.orders.id, op.handle(), false)?.1;
                if matches!(status, "filled" | "cancelled" | "rejected") {
                    if op.cancel() || status == "filled" {
                        op.result = Some(Ok(if op.cancel() { status } else { "unchanged" }));
                        return Ok(None);
                    }
                } else if !op.cancels.is_empty() || op.ticket == 0 {
                    return Err(Failure {
                        code: "COMMON.ORDER.TERMINAL_UNCONFIRMED".into(),
                        ..Failure::failed("撤单后终态或成交未确认，禁止补单")
                    });
                }
            }
            return Err(Failure::blocked(
                "COMMON.EXECUTION.TIMEOUT",
                "操作已超过截止时间",
            ));
        }
        batch.by(op.deadline);
        if let Intent::Exercise(ref action, qty, check, _) = op.intent {
            if !self.option || self.exercise_done || target.is_none_or(|t| qty as f64 != t.target())
            {
                return Err(Failure::failed("期权指令与本轮账户目标不符"));
            }
            if let Some(id) = op.exercise.as_ref() {
                if now >= op.next_check {
                    return Ok(Some(Action::QueryExercise(id.clone())));
                }
                batch.by(op.next_check);
                return Ok(None);
            }
            return Ok(Some(Action::Exercise(action.clone(), qty, check)));
        }
        if op.pieces.is_none() && op.intent.handle().is_some() {
            let handle = op.handle();
            let mut unresolved = None;
            for (key, _) in book.leg_orders(self.orders.id, Some(handle)) {
                let order = book.account.orders[key].read();
                if !order.terminal() {
                    if !book.session.cancel_sent(key) && op.cancels.insert(key.1.clone()) {
                        return Ok(Some(Action::Cancel(
                            key.clone(),
                            !matches!(op.intent, Intent::Cancel(_)) && op.cancels.len() == 1,
                        )));
                    }
                    unresolved.get_or_insert_with(|| Action::Reconcile(key.clone()));
                } else if unresolved.is_none() {
                    unresolved = repair_fill(key, &order);
                }
            }
            if unresolved.is_some() {
                if now >= op.next_check {
                    return Ok(unresolved);
                }
                batch.by(op.next_check);
                return Ok(None);
            }
            if op.cancel() {
                op.result = Some(Ok(book.order_view(self.orders.id, handle, false)?.1));
                return Ok(None);
            }
        }
        let request = match op.intent {
            Intent::Submit(q) | Intent::Replace(_, q) => q,
            _ => unreachable!(),
        };
        if self.orders.returned {
            return Err(Failure::failed("策略已退出或订单审计保存失败"));
        }
        if op.pieces.is_none() {
            let _leg = crate::decision::leg(self.orders.id);
            let split = self.split(book, request, op, target);
            trace!(
                op.ticket,
                count = split.as_ref().ok().map(VecDeque::len),
                error = split.as_ref().err().map(|e| e.code.as_str()),
            );
            let pieces = split?;
            if pieces.is_empty() {
                if matches!(op.intent, Intent::Replace(..)) {
                    op.result = Some(Ok("unchanged"));
                    return Ok(None);
                }
                return Err(Failure::blocked(
                    "COMMON.NO_AVAILABLE_POSITION",
                    "当前没有可委托数量",
                ));
            }
            if request.3 {
                self.orders.leave.insert(op.handle(), LeaveOrder::Retain);
            } else {
                self.orders.leave.remove(&op.handle());
            }
            op.pieces = Some(pieces);
        }
        let pieces = op.pieces.as_mut().unwrap();
        if !book.readable(Some(&self.symbol)) {
            if let Some(request) = self.repair_action(book) {
                return Ok(self.repair(request, now, batch));
            }
        }
        let piece = pieces.pop_front().unwrap();
        Ok(Some(Action::Submit(piece)))
    }

    pub(super) fn complete(
        &mut self,
        book: &mut Resident,
        action: &Action,
        reply: Reply,
        now: f64,
    ) -> LedgerResult<()> {
        match action {
            Action::Reconcile(key) | Action::Trades(key) => {
                // 单笔查询刚揭示逐笔缺口时立即补查。同类请求失败或无进展时仍按原周期重试。
                let missing = matches!(action, Action::Reconcile(key)
                    if reply.failure.is_none() && book.session.get(key).is_some_and(|o| o.gap() == Some(Gap::Trades)));
                let next = if missing { now } else { now + 2. };
                let _leg = crate::decision::leg(self.orders.id);
                let (_, order) = key;
                trace!(
                    order,
                    trades = matches!(action, Action::Trades(_)),
                    missing,
                    now,
                    next,
                    error = reply.failure.as_ref().map(|e| e.code.as_str()),
                );
                self.orders.next_check = Some(next);
                if let Some(op) = self.orders.operations.front_mut() {
                    op.next_check = self.orders.next_check.unwrap();
                }
                return Ok(());
            }
            _ => {}
        }
        let op = self
            .orders
            .operations
            .front_mut()
            .ok_or_else(|| runtime("意图已结束"))?;
        if let Some(mut f) = reply.failure {
            // 行情或限频可在进入交易接口发送窗口之前阻断，已分配的排队占用也必须释放。
            if matches!(action, Action::Submit(_)) {
                if let Some(r) = book.session.execution.reservations.get(&self.symbol) {
                    book.fail_send(&self.symbol, r.token, false)?;
                }
            }
            if f.code == "COMMON.EXECUTION.CANCELLED" && matches!(op.result, Some(Ok("withdrawn")))
            {
                if let Action::Cancel(key, _) = action {
                    op.cancels.remove(&key.1);
                }
                return Ok(());
            }
            if let Action::Cancel(key, _) = action {
                if f.code == "COMMON.ACCOUNT_CONTROL.REPLACE_DEFERRED" {
                    op.cancels.remove(&key.1);
                    op.result = Some(Err(f));
                } else if f.code == "COMMON.ACCOUNT_CONTROL.BLOCKED"
                    && !book.session.get(key).is_some_and(|order| order.terminal())
                {
                    // 流控在发出前拒绝了撤单。保留原单的占用，禁止重报，后续成交仍按回报入账。
                    f.message = format!(
                        "{}，撤单请求未发送，原委托 {} {} 可能仍有效，请核对最近委托",
                        f.message, key.0, key.1
                    );
                    op.result = Some(Err(f));
                } else if f.code == "COMMON.CANCEL.RESTRICTED" {
                    op.result = Some(Err(f));
                } else {
                    op.next_check = now;
                }
                return Ok(());
            }
            if book.unknown.contains(&self.symbol) {
                f.code = "COMMON.ORDER.SEND_UNKNOWN".into();
                f.blocked = false;
                self.error.get_or_insert(f.clone());
            }
            op.result = Some(Err(f));
            return Ok(());
        }
        match action {
            Action::Submit(piece) => {
                let key = (
                    self.symbol.clone(),
                    reply.id.ok_or_else(|| runtime("缺少下单回执"))?,
                );
                if !book
                    .session
                    .execution
                    .owned
                    .get(&key)
                    .is_some_and(|o| o.leg == self.orders.id && o.handle == piece.handle)
                {
                    return Err(runtime("报单回执与执行归属不符"));
                }
                self.orders.next_check = None;
            }
            Action::Cancel(..) => {
                op.next_check = now + 0.5;
            }
            Action::Exercise(..) | Action::QueryExercise(_) => {
                if let Some(id) = reply.id {
                    op.exercise = Some(id);
                }
                match reply.exercise_status.as_deref() {
                    Some("executed" | "abandoned") => {
                        self.exercise_done = true;
                        op.result = Some(Ok("confirmed"));
                    }
                    Some("cancelled" | "failed") => {
                        op.result = Some(Err(Failure::failed("期权指令撤销或执行失败")))
                    }
                    _ => {
                        if let Intent::Exercise(_, _, _, interval) = op.intent {
                            op.next_check = now + interval;
                        }
                    }
                }
            }
            _ => return Err(invalid("未知品种操作")),
        }
        Ok(())
    }

    fn repair_action(&self, book: &Resident) -> Option<Action> {
        book.leg_orders(self.orders.id, None)
            .into_iter()
            .find_map(|(k, _)| {
                let o = book.account.orders[k].read();
                if book.session.missing(k) || (!book.session.complete && !o.terminal()) {
                    return Some(Action::Reconcile(k.clone()));
                }
                repair_fill(k, &o)
            })
    }

    fn repair(&mut self, request: Action, now: f64, batch: &mut Batch) -> Option<Action> {
        let next = *self.orders.next_check.get_or_insert(now + 0.5);
        if now >= next {
            return Some(request);
        }
        batch.by(next);
        None
    }

    pub(super) fn progress(
        &mut self,
        book: &mut Resident,
        now: f64,
        batch: &mut Batch,
        target: Option<&TargetExecution>,
    ) -> LedgerResult<bool> {
        if book.account.invalid && self.error.is_none() {
            self.error = Some(Failure::blocked(
                "COMMON.POSITION.UNCONFIRMED",
                "委托或成交需要重新核对，已阻断新单并收回本腿挂单",
            ));
        }
        self.resolve_waits(book, now, batch);
        loop {
            if let Some(mut op) = self.orders.operations.pop_front() {
                if op.result.is_none() {
                    match self.step(book, &mut op, now, batch, target) {
                        Ok(Some(action)) => match self.send(action, book, batch, target) {
                            Ok(()) => {
                                self.orders.operations.push_front(op);
                                return Ok(false);
                            }
                            Err(error) => op.result = Some(Err(error.into())),
                        },
                        Err(f) => op.result = Some(Err(f)),
                        _ => {}
                    }
                }
                let Some(result) = op.result.take() else {
                    self.orders.operations.push_front(op);
                    return Ok(false);
                };
                match result {
                    Ok("withdrawn") => {
                        let handle = op.handle();
                        self.orders.leave.remove(&handle);
                        // 额度等待前已拆单，但尚未发出的意图没有柜台委托。
                        // 只收回已获回执且归属本腿的部分，未发送的分片随 op 丢弃。
                        if (op.pieces.is_some() || !op.cancels.is_empty())
                            && book
                                .owned_orders(self.orders.id, Some(handle))
                                .next()
                                .is_some()
                        {
                            let mut cancel = Operation::new(0, Intent::Cancel(handle), now + 10.);
                            cancel.cancels = op.cancels;
                            self.orders.operations.push_front(cancel);
                        }
                    }
                    Ok(status) => batch.complete(
                        self.orders.instance,
                        op.ticket,
                        Ok(status),
                        op.handle(),
                        None,
                    ),
                    Err(f) => {
                        if op.pieces.is_none()
                            && (op.ticket == 0 || !op.cancels.is_empty())
                            && !matches!(
                                book.order_view(self.orders.id, op.handle(), false)?.1,
                                "filled" | "cancelled" | "rejected"
                            )
                        {
                            self.orders
                                .leave
                                .insert(op.handle(), LeaveOrder::CancelUnconfirmed);
                            self.error.get_or_insert(f.clone());
                        }
                        batch.complete(self.orders.instance, op.ticket, Err(f), 0, None);
                    }
                }
                continue;
            }
            if !self.orders.returned && !book.account.invalid {
                let Some(request) = self.repair_action(book) else {
                    self.orders.next_check = None;
                    return Ok(false);
                };
                if let Some(action) = self.repair(request, now, batch) {
                    self.send(action, book, batch, target)?;
                }
                return Ok(false);
            }
            let mut cancel = None;
            for (key, owner) in book.leg_orders(self.orders.id, None) {
                let order = book.account.orders[key].read();
                if order.terminal() && order.aligned() {
                    continue;
                }
                match self.orders.leave.get(&owner.handle) {
                    Some(LeaveOrder::CancelUnconfirmed) => continue,
                    Some(LeaveOrder::Retain)
                        if self.error.is_none() && self.reduction.is_none() =>
                    {
                        self.resting = true
                    }
                    _ => {
                        cancel = Some(owner.handle);
                        break;
                    }
                }
            }
            if let Some(handle) = cancel {
                self.orders.operations.push_back(Operation::new(
                    0,
                    Intent::Cancel(handle),
                    now + 10.,
                ));
                continue;
            }
            return Ok(self.orders.returned);
        }
    }
}

/// 常驻回调只借用一次直接交易端口。复用任务实例的方向校验、拆单、平今平昨和最小金额规则，
/// 不注册调仓 Job，不占用账户的执行编号。
pub struct DirectPlan {
    owner: String,
    pub pieces: VecDeque<Submission>,
    symbol: String,
    limits: TradingLimits,
    hedged: bool,
    protect: bool,
}

impl TradingApi {
    pub fn plan_direct(
        &self,
        book: &Resident,
        spec: DirectSpec,
        request: OrderRequest,
    ) -> Result<DirectPlan, Failure> {
        let DirectSpec {
            symbol,
            rules,
            limits,
        } = spec;
        if self.leg().is_some()
            || !self.accepts(&symbol)
            || rules.clear
            || rules.side_targets.is_some()
            || !limits.max_position.is_finite()
            || limits.max_position <= 0.
            || !limits.max_order.is_finite()
            || limits.max_order <= 0.
        {
            return Err(Failure::failed("自主交易授权无效"));
        }
        let instance = TradingInstance::new(
            symbol.clone(),
            rules,
            TradingPermission::Direct(limits),
            false,
        );
        let (intent, side) = instance.authorize_intent(book, Intent::Direct(request))?;
        let Intent::Submit(quote) = intent else {
            return Err(Failure::failed("缺少自主委托"));
        };
        if !quote.1.is_finite() || quote.1 <= 0. {
            return Err(Failure::failed("委托价格无效"));
        }
        let mut operation = Operation::new(0, intent, f64::INFINITY);
        operation.side = side;
        let pieces = instance.split(book, quote, &operation, None)?;
        if pieces.is_empty() || !same(pieces.iter().map(|p| p.quantity).sum(), request.quantity) {
            return Err(Failure::failed("自主委托未能完整拆分"));
        }
        Ok(DirectPlan {
            owner: self.owner().execution.clone(),
            pieces,
            symbol,
            limits,
            hedged: instance.rules.dual || instance.rules.offset,
            protect: instance.rules.managed(),
        })
    }
}

impl DirectPlan {
    fn managed(
        &self,
        piece: &Submission,
        unit_cost: f64,
        band: Option<crate::execution::BasePosition>,
    ) -> crate::managed::Managed {
        crate::managed::Managed {
            preserve: true,
            owner: self.owner.clone(),
            unit_cost,
            band,
            max_position: self.limits.max_position,
            side: OrderSide::from_order(piece.buy, piece.offset != "open"),
        }
    }

    pub fn check_capacity(
        &self,
        book: &Resident,
        unit_cost: f64,
        band: Option<crate::execution::BasePosition>,
    ) -> LedgerResult<()> {
        let piece = self
            .pieces
            .front()
            .ok_or_else(|| crate::resident::invalid("缺少自主委托"))?;
        let order = self.managed(piece, unit_cost, band);
        book.check_managed(
            &self.symbol,
            self.pieces.iter().map(|p| p.quantity).sum(),
            None,
            &order,
        )
    }

    pub fn reserve(
        &self,
        book: &mut Resident,
        piece: &Submission,
        unit_cost: f64,
        band: Option<crate::execution::BasePosition>,
    ) -> LedgerResult<u64> {
        let ticket = book.ticket();
        let budget = crate::execution::SubmissionBudget {
            managed: Some(self.managed(piece, unit_cost, band)),
            limit: crate::execution::VolumeLimit::Direct {
                limits: self.limits,
                hedged: self.hedged,
            },
            protect: self.protect.then_some(true),
        };
        book.reserve(&self.symbol, piece, budget, ticket, 0)?;
        Ok(ticket)
    }
}

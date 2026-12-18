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
type OrderOwnership = (u64, u64, Option<(String, f64)>);
pub type QuoteRequest = (Option<f64>, f64, bool, bool);

fn accumulate_order(
    order: &Order,
    filled: &mut f64,
    pending: &mut f64,
    terminal: &mut bool,
) -> bool {
    let fill = order.fill_state();
    *filled += fill.effective;
    if !order.terminal() {
        *pending += fill.remaining;
        *terminal = false;
    }
    fill.aligned
}

fn repair_fill(key: &Key, order: &Order) -> Option<Action> {
    match order.gap()? {
        Gap::Trades => Some(Action::Trades(key.clone())),
        Gap::Report => Some(Action::Reconcile(key.clone())),
    }
}

#[derive(axile_trace::TraceVariant)]
pub enum Intent {
    Submit(QuoteRequest),
    Cancel(u64),
    Replace(u64, QuoteRequest),
    Exercise(String, u64, bool, f64),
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

pub(super) struct Operation {
    ticket: u64,
    intent: Intent,
    pub deadline: f64,
    cancels: HashSet<String>,
    next_check: f64,
    pieces: Option<VecDeque<Submission>>,
    exercise: Option<String>,
    pub(super) replacing: Option<(String, f64)>,
    pub(super) result: Option<Result<&'static str, Failure>>,
}

impl Operation {
    fn new(ticket: u64, intent: Intent, deadline: f64) -> Self {
        Self {
            ticket,
            intent,
            deadline,
            cancels: HashSet::new(),
            next_check: 0.,
            pieces: None,
            exercise: None,
            replacing: None,
            result: None,
        }
    }
    fn handle(&self) -> u64 {
        match self.intent {
            Intent::Cancel(h) | Intent::Replace(h, _) => h,
            _ => self.ticket,
        }
    }
    fn cancel(&self) -> bool {
        matches!(self.intent, Intent::Cancel(_))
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

impl Driver {
    // 发送登记可能由原生请求或先到的回执触发，归属在首次取得委托编号时确定。
    pub(crate) fn submission(&self, symbol: &str) -> Option<OrderOwnership> {
        let job = self
            .jobs
            .iter()
            .find(|j| j.symbol == symbol && j.pending.is_some())?;
        let op = job.leg.operations.front()?;
        matches!(op.intent, Intent::Submit(_) | Intent::Replace(..))
            .then(|| (job.leg.id, op.handle(), op.replacing.clone()))
    }
}

#[axile_trace::trace_impl(MAP_2, ticket)]
impl Resident {
    pub(crate) fn replacement_basis(&self, symbol: &str) -> Option<(String, f64)> {
        self.session
            .execution
            .driver
            .as_ref()?
            .submission(symbol)?
            .2
    }

    fn leg_orders(&self, leg: u64, handle: Option<u64>) -> Vec<(&Key, &Ownership)> {
        let mut keys: Vec<_> = self
            .session
            .execution
            .owned
            .iter()
            .filter(|(_, o)| o.leg == leg && handle.is_none_or(|h| h == o.handle))
            .collect();
        keys.sort_unstable_by_key(|(_, o)| o.seq);
        keys
    }

    fn next_fill(&self, leg: u64, read: &mut HashSet<usize>) -> Option<TradeRow> {
        let mut next = None;
        for (key, owner) in &self.session.execution.owned {
            if owner.leg != leg {
                continue;
            }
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

    pub fn strategy_orders(&self, run: &str, leg: u64) -> LedgerResult<Vec<u64>> {
        self.driver(run)?.job(leg)?;
        let mut seen = HashSet::new();
        Ok(self
            .leg_orders(leg, None)
            .into_iter()
            .filter_map(|(_, o)| seen.insert(o.handle).then_some(o.handle))
            .collect())
    }

    pub fn strategy_trades(
        &self,
        run: &str,
        leg: u64,
        handle: Option<u64>,
    ) -> LedgerResult<Vec<TradeRow>> {
        self.driver(run)?.job(leg)?;
        Ok(self.trade_rows(self.leg_orders(leg, handle).into_iter().map(|(k, _)| k)))
    }

    pub fn strategy_position(&self, run: &str, leg: u64) -> LedgerResult<PositionView> {
        self.driver(run)?.job(leg)?.view(self)
    }

    pub fn strategy_volume(
        &mut self,
        run: &str,
        leg: u64,
        volume: Option<f64>,
        cumulative_at: Option<i64>,
    ) -> LedgerResult<Option<f64>> {
        self.with_driver(run, |d, _| {
            let leg = &mut d.job_mut(leg)?.leg;
            leg.add_volume(volume, cumulative_at);
            Ok(leg.market_volume)
        })
    }

    pub fn strategy_order(&self, run: &str, leg: u64, handle: u64) -> LedgerResult<OrderView> {
        self.driver(run)?.job(leg)?;
        self.order_view(leg, handle, true)
    }

    fn order_view(&self, leg: u64, handle: u64, details: bool) -> LedgerResult<OrderView> {
        let mut keys = Vec::new();
        let mut initial_price = 0.;
        let (mut quantity, mut filled, mut pending, mut price) = (0., 0., 0., 0.);
        let (mut rejected, mut sent, mut terminal, mut aligned) = (false, false, true, true);
        let mut found = false;
        for (key, owner) in &self.session.execution.owned {
            if owner.leg != leg || owner.handle != handle {
                continue;
            }
            found = true;
            let order = self.account.orders[key].read();
            if details {
                keys.push((owner.seq, key, order.fields.3));
            }
            if owner.parent.is_none() {
                quantity += order.fields.2
            }
            aligned &= accumulate_order(&order, &mut filled, &mut pending, &mut terminal);
            rejected |= order.fields.4 == crate::activity::REJECTED;
            sent |= !order.reported || order.fields.4 == crate::activity::SUBMITTED;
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

    pub fn watch(
        &mut self,
        run: &str,
        leg: u64,
        condition: Condition,
        deadline: Option<f64>,
    ) -> LedgerResult<u64> {
        self.with_driver(run, |d, book| {
            if let Condition::Order(h, _) = condition {
                book.order_view(leg, h, false)?;
            }
            let ticket = book.ticket();
            let job = d.job_mut(leg)?;
            if job.leg.returned || deadline.is_some_and(|v| !v.is_finite()) {
                return Err(invalid("等待请求无效"));
            }
            job.leg.waits.push(Wait {
                ticket,
                condition,
                deadline: deadline.unwrap_or(f64::INFINITY),
            });
            Ok(ticket)
        })
    }

    pub fn withdraw(&mut self, run: &str, leg: u64, ticket: u64) {
        if self.execution() != Some(run) {
            return;
        }
        let Some(driver) = self.session.execution.driver.as_mut() else {
            return;
        };
        let Ok(job) = driver.job_mut(leg) else { return };
        job.leg.waits.retain(|w| w.ticket != ticket);
        let ops = &mut job.leg.operations;
        let Some(index) = ops.iter().position(|o| o.ticket == ticket) else {
            return;
        };
        if index > 0
            || (job.pending.is_none() && ops[0].pieces.is_none() && ops[0].cancels.is_empty())
        {
            ops.remove(index);
        } else {
            // 已进入渠道的调用须保留归属，等回执后再收回可能已发出的订单。
            ops[0].result = Some(Ok("withdrawn"));
        }
    }

    pub fn market_event(&mut self, run: &str, leg: u64, trade: bool, volume: Option<f64>) -> bool {
        if self.execution() != Some(run) {
            return false;
        }
        let Some(d) = self.session.execution.driver.as_mut() else {
            return false;
        };
        let Ok(job) = d.job_mut(leg) else {
            return false;
        };
        job.leg.add_volume(volume, None);
        let mut wake = false;
        for w in &mut job.leg.waits {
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

    #[record(crate::engine::trace)]
    pub fn request(
        &mut self,
        run: &str,
        leg: u64,
        intent: Intent,
        deadline: Option<f64>,
    ) -> LedgerResult<u64> {
        self.with_driver(run, |d, book| {
            let ticket = book.ticket();
            if d.stop.is_some() {
                return Err(runtime("执行正在终止"));
            }
            if deadline.is_some_and(|t| !t.is_finite()) {
                return Err(invalid("操作截止时间无效"));
            }
            let deadline = deadline
                .unwrap_or(f64::INFINITY)
                .min(d.deadline.unwrap_or(f64::INFINITY));
            let persist = d.persist;
            let job = d.job_mut(leg)?;
            if job.leg.returned {
                return Err(runtime("策略已退出"));
            }
            if let Intent::Cancel(h) | Intent::Replace(h, _) = intent {
                book.order_view(leg, h, false)?;
                if job.leg.leave.get(&h) == Some(&LeaveOrder::CancelUnconfirmed) {
                    return Err(runtime("撤单尚未核清，禁止重复撤单和替换"));
                }
            }
            if !matches!(intent, Intent::Cancel(_)) {
                if let Some(e) = job.error.as_ref() {
                    return Err(runtime(e.message.clone()));
                }
            }
            if let Intent::Submit((qty, price, market, keep))
            | Intent::Replace(_, (qty, price, market, keep)) = &intent
            {
                if job.option
                    || !price.is_finite()
                    || (!*market && *price <= 0.)
                    || qty.is_some_and(|q| q <= 0. || !q.is_finite())
                {
                    return Err(invalid("委托意图价格或数量无效"));
                }
                if *keep && (!persist || job.rules.clear) {
                    return Err(runtime("保留挂单需要持久化审计，清仓不能保留挂单"));
                }
            }
            job.leg
                .operations
                .push_back(Operation::new(ticket, intent, deadline));
            Ok(ticket)
        })
    }
}

impl Leg {
    fn add_volume(&mut self, volume: Option<f64>, cumulative_at: Option<i64>) {
        let Some(n) = volume.filter(|n| n.is_finite() && *n >= 0.) else {
            self.market_volume = None;
            return;
        };
        // 累计流只在策略取数时采样。首值是起点，迟到帧不能倒退起点，新帧回退说明区间无法核清。
        let delta = if let Some(at) = cumulative_at {
            let previous = self.market_counter;
            if previous.is_some_and(|(last, amount)| at < last || (at == last && n <= amount)) {
                return;
            }
            self.market_counter = Some((at, n));
            previous.map_or(0., |(_, amount)| n - amount)
        } else {
            n
        };
        self.market_volume = self
            .market_volume
            .filter(|_| delta >= 0.)
            .map(|v| v + delta);
    }
}

pub fn position_side(buy: bool, closing: bool) -> &'static str {
    if buy == closing {
        "SHORT"
    } else {
        "LONG"
    }
}

impl Job {
    fn closing(&self, book: &Resident, p: PositionQuantities) -> bool {
        if book.opening_leg(&self.symbol, self.leg.buy) {
            return false;
        }
        if self.rules.dual || self.rules.offset {
            if self.leg.buy {
                p.2 > 0.
            } else {
                p.1 > 0.
            }
        } else if self.leg.buy {
            p.0 < 0.
        } else {
            p.0 > 0.
        }
    }
    fn orderable(&self, quantity: f64, position: PositionQuantities) -> LedgerResult<f64> {
        let mut qty = match self.rules.step {
            Some(step) => crate::sizing::quantize(quantity, step)?,
            None => quantity,
        };
        if self.rules.stock {
            if let Some(max) = self.rules.limit.1 {
                qty = qty.min(max as f64);
            }
            // 零股只允许卖清可用的全部多仓。科创板够起点后按一股递增。
            if !self.leg.buy && qty == position.1 && qty == position.3 {
                return Ok(qty);
            }
            if self.symbol.ends_with(".SH")
                && (self.symbol.starts_with("688") || self.symbol.starts_with("689"))
            {
                return Ok(if qty >= 200. { qty } else { 0. });
            }
            qty -= qty % 100.;
        }
        Ok(qty)
    }

    fn view(&self, book: &Resident) -> LedgerResult<PositionView> {
        let leg = &self.leg;
        let target = self.target(book);
        let mut filled = 0.;
        let mut pending = 0.;
        let mut terminal = true;
        for (k, _) in book
            .session
            .execution
            .owned
            .iter()
            .filter(|(_, o)| o.leg == leg.id)
        {
            let order = book.account.orders[k].read();
            accumulate_order(&order, &mut filled, &mut pending, &mut terminal);
        }
        if let Some(order) = book.session.execution.symbols[&self.symbol].reservation {
            if order.state != crate::execution::SendState::Registered {
                pending += order.qty;
            }
            terminal = false;
        }
        let remaining = ((target - leg.start).abs() - filled).max(0.);
        let Ok(p) = book.position_quantities(&self.symbol) else {
            return Ok((
                None,
                (
                    leg.start,
                    target,
                    leg.started,
                    leg.buy,
                    (target - leg.start) * leg.start < 0.,
                    self.rules.clear,
                ),
                (filled, pending, remaining, 0., false),
            ));
        };
        let closing = self.closing(book, p);
        let residual = if leg.buy { target - p.0 } else { p.0 - target };
        let mut available = (residual.min(remaining) - pending).max(0.);
        if closing {
            available = available.min(if leg.buy { p.4 } else { p.3 });
        }
        available = self.orderable(available, p)?;
        let finished = terminal && same(target, p.0) && same(remaining, 0.);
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
        let leg = &mut self.leg;
        leg.waits.retain(|w| {
            if let Some(f) = self.error.as_ref().filter(|_| book.account.invalid) {
                batch.reject(w.ticket, f.clone());
                return false;
            }
            let mut trade = None;
            let mut outcome = "ready";
            let satisfied = match &w.condition {
                Condition::Until => now >= w.deadline,
                Condition::Quote(ready) | Condition::Market(ready) => *ready,
                Condition::Order(handle, _) => {
                    book.order_view(leg.id, *handle, false).is_ok_and(|o| {
                        outcome = o.1;
                        matches!(outcome, "filled" | "cancelled" | "rejected")
                    })
                }
                Condition::Trade => {
                    trade = book.next_fill(leg.id, &mut leg.fills_read);
                    trade.is_some()
                }
            };
            let quote = matches!(w.condition, Condition::Order(_, Some(true)));
            if satisfied || quote || now >= w.deadline {
                batch.completed.push(Notice {
                    ticket: w.ticket,
                    status: if satisfied {
                        outcome
                    } else if quote {
                        "quote"
                    } else {
                        "timeout"
                    },
                    handle: 0,
                    error: None,
                    trade,
                });
                false
            } else {
                batch.by(w.deadline);
                true
            }
        });
    }
}

// 交易所的整手上限可能无法覆盖最后一手。给尾单留足最小量，永不凑大委托。
fn chunks(qty: f64, (minimum, maximum): (Option<u64>, Option<u64>)) -> Result<Vec<f64>, Failure> {
    if minimum.is_none() && maximum.is_none() {
        return Ok(vec![qty]);
    }
    if qty.fract() != 0. {
        return Err(Failure::failed("合约委托数量必须是整手"));
    }
    let total = qty as u64;
    let min = minimum.unwrap_or(1);
    let max = maximum.unwrap_or(total);
    if min == 0 || min > max || total < min {
        return Err(Failure::blocked(
            "COMMON.SIZING.BELOW_MIN_QUANTITY",
            "下单数量低于最小手数",
        ));
    }
    let n = total.div_ceil(max).min(total / min);
    let mut left = total;
    let mut out = Vec::new();
    for after in (0..n).rev() {
        let q = max.min(left - after * min);
        out.push(q as f64);
        left -= q;
    }
    Ok(out)
}

#[axile_trace::trace_impl(MAP_3, aligned, left, total, handle, ticket, missing)]
impl Job {
    fn split(
        &self,
        book: &Resident,
        q: QuoteRequest,
        op: &Operation,
    ) -> Result<VecDeque<Submission>, Failure> {
        book.check_submission(&self.symbol)?;
        let (requested, mut price, market, _) = q;
        if let Some(tick) = self.rules.tick.filter(|_| !market) {
            let aligned = crate::sizing::quantize(price, tick)?;
            if aligned <= 0. || (price - aligned).abs() > tick * 1e-8 {
                return Err(Failure::blocked(
                    "COMMON.ORDER.PRICE_TICK",
                    "报价不符合最小价位",
                ));
            }
            price = aligned;
        }
        let (position, (_, _, _, buy, closing, _), (_, _, _, available, _)) = self.view(book)?;
        let left = match requested {
            Some(qty) if qty < available => self.orderable(
                qty,
                position.ok_or_else(|| Failure::failed("无法确认委托持仓"))?,
            )?,
            _ => available,
        };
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
            let keys = book.leg_orders(self.leg.id, Some(h));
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
        let bounds = if market {
            self.rules.market
        } else {
            self.rules.limit
        };
        let side = self.rules.dual.then_some(position_side(buy, closing));
        let total = left.min(limits.iter().map(|(_, q)| q).sum());
        if total <= 0. {
            return Ok(pieces);
        }
        // 所有原单共享同一批今昨仓，先按总可补量规划一次，再按原单额度切分。
        let decision = if closing && self.rules.offset {
            let p = self
                .rules
                .close
                .as_ref()
                .ok_or_else(|| Failure::failed("缺少交易所平仓规则"))?;
            Some(
                crate::futures::plan_close(book, &self.symbol, !buy, total, p)
                    .map_err(Failure::failed)?,
            )
        } else {
            None
        };
        let mut legs = match decision {
            Some(close) => close.3,
            None => vec![(total, if closing { "close" } else { "open" })],
        };
        for (parent, mut amount) in limits {
            for (capacity, offset) in &mut legs {
                let mut volume = amount.min(*capacity);
                if let Some(step) = self.rules.step {
                    volume = crate::sizing::quantize(volume, step)?;
                }
                if volume <= 0. {
                    continue;
                }
                for quantity in chunks(volume, bounds)? {
                    if self
                        .rules
                        .min_quantity
                        .is_some_and(|v| quantity < v && !crate::execution::same_fill(quantity, v))
                    {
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
                        buy,
                        market,
                        quantity,
                        price: if market { 0. } else { price },
                        offset,
                        side,
                        reduce_only: closing && self.rules.dual,
                        parent: parent.clone(),
                        intent: op.ticket,
                        handle,
                    });
                    amount -= quantity;
                    *capacity -= quantity;
                }
            }
        }
        Ok(pieces)
    }

    fn send(&mut self, action: Action, book: &mut Resident, batch: &mut Batch) -> LedgerResult<()> {
        let ticket = book.ticket();
        if let Action::Submit(piece) = &action {
            book.reserve(&self.symbol, piece, ticket)?;
        }
        self.pending = Some(ticket);
        batch.commands.push(Command {
            ticket,
            leg: self.leg.id,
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
    ) -> Result<Option<Action>, Failure> {
        if op.pieces.as_ref().is_some_and(VecDeque::is_empty) {
            op.result = Some(Ok("sent"));
            return Ok(None);
        }
        // 意图可在前一笔撤单或审计失败前入队，出队时仍须服从失败状态。
        if let Some(error) = &self.error {
            if !op.cancel()
                || self.leg.leave.get(&op.handle()) == Some(&LeaveOrder::CancelUnconfirmed)
            {
                return Err(error.clone());
            }
        }
        if now >= op.deadline {
            // 撤单排队或回执传输期间可能已成交。先读终态与逐笔，过期只禁止新发送。
            if op.pieces.is_none() && matches!(op.intent, Intent::Replace(..) | Intent::Cancel(_)) {
                let status = book.order_view(self.leg.id, op.handle(), false)?.1;
                if matches!(status, "filled" | "cancelled" | "rejected") {
                    if op.cancel() || status == "filled" {
                        op.result = Some(Ok(if op.cancel() {
                            "confirmed"
                        } else {
                            "unchanged"
                        }));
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
            if !self.option || self.leg.exercise_done || qty as f64 != self.target(book) {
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
        if op.pieces.is_none() && matches!(op.intent, Intent::Replace(..) | Intent::Cancel(_)) {
            let handle = op.handle();
            let mut unresolved = None;
            for (key, _) in book.leg_orders(self.leg.id, Some(handle)) {
                let order = book.account.orders[key].read();
                if !order.terminal() {
                    if op.cancels.insert(key.1.clone()) {
                        return Ok(Some(Action::Cancel(
                            key.clone(),
                            !op.cancel() && op.cancels.len() == 1,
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
                op.result = Some(Ok("confirmed"));
                return Ok(None);
            }
        }
        let request = match op.intent {
            Intent::Submit(q) | Intent::Replace(_, q) => q,
            _ => unreachable!(),
        };
        if self.leg.returned || self.persist_failed {
            return Err(Failure::failed("策略已退出或订单审计保存失败"));
        }
        if op.pieces.is_none() {
            let pieces = self.split(book, request, op)?;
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
                self.leg.leave.insert(op.handle(), LeaveOrder::Retain);
            } else {
                self.leg.leave.remove(&op.handle());
            }
            op.pieces = Some(pieces);
        }
        let pieces = op.pieces.as_mut().unwrap();
        if !book.readable(Some(&self.symbol)) {
            if let Some(action) = self.repair_action(book) {
                return Ok(self.schedule_repair(action, now, batch));
            }
        }
        let piece = pieces.pop_front().unwrap();
        op.replacing = piece.parent.clone();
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
            Action::SaveOrders(_, _, updates) => {
                if let Some(f) = reply.failure {
                    self.persist_failed = true;
                    self.error.get_or_insert(f);
                } else {
                    for (revision, row) in updates {
                        if let Some(owner) = book
                            .session
                            .execution
                            .owned
                            .get_mut(&(row.0.clone(), row.1.clone()))
                        {
                            owner.saved = Some(*revision);
                        }
                    }
                }
                return Ok(());
            }
            Action::Reconcile(_) | Action::Trades(_) => {
                // 单笔查询刚揭示逐笔缺口时立即补查。同类请求失败或无进展时仍按原周期重试。
                let missing = matches!(action, Action::Reconcile(key)
                    if reply.failure.is_none() && book.session.get(key).is_some_and(|o| o.gap() == Some(Gap::Trades)));
                self.leg.next_check = Some(if missing { now } else { now + 2. });
                if let Some(op) = self.leg.operations.front_mut() {
                    op.next_check = self.leg.next_check.unwrap();
                }
                return Ok(());
            }
            _ => {}
        }
        let op = self
            .leg
            .operations
            .front_mut()
            .ok_or_else(|| runtime("意图已结束"))?;
        if let Some(mut f) = reply.failure {
            // 行情或限频可在进入渠道发送窗口之前阻断，已分配的排队占用也必须释放。
            if matches!(action, Action::Submit(_)) {
                if let Some(r) = book.session.execution.symbols[&self.symbol].reservation {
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
                } else if f.code == "COMMON.CANCEL.RESTRICTED" {
                    op.result = Some(Err(f));
                } else {
                    op.next_check = now;
                }
                return Ok(());
            }
            if book.recovery.unknown.contains(&self.symbol) {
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
                    .is_some_and(|o| o.leg == self.leg.id && o.handle == piece.handle)
                {
                    return Err(runtime("报单回执与执行归属不符"));
                }
                self.leg.next_check = None;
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
                        self.leg.exercise_done = true;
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
        book.leg_orders(self.leg.id, None)
            .into_iter()
            .find_map(|(k, _)| {
                let o = book.account.orders[k].read();
                if !o.reported
                    || book.session.missing(k)
                    || (!book.session.complete && !o.terminal())
                {
                    return Some(Action::Reconcile(k.clone()));
                }
                repair_fill(k, &o)
            })
    }

    fn schedule_repair(&mut self, request: Action, now: f64, batch: &mut Batch) -> Option<Action> {
        let next = *self.leg.next_check.get_or_insert(now + 0.5);
        if now >= next {
            return Some(request);
        }
        batch.by(next);
        None
    }

    fn checkpoint(&self, book: &Resident) -> Option<Action> {
        let mut updates = Vec::new();
        let mut initial = true;
        for (k, owner) in &book.session.execution.owned {
            if k.0 != self.symbol {
                continue;
            }
            let order = book.account.orders.get(k)?.read();
            initial &= owner.saved.is_none();
            if owner.saved == Some(order.revision) {
                continue;
            }
            let f = &order.fields;
            let row = (
                k.0.clone(),
                k.1.clone(),
                f.0.clone(),
                f.1.clone(),
                f.2,
                f.3,
                f.4.clone(),
                order.effective(),
            );
            updates.push((order.revision, row));
        }
        if updates.is_empty() {
            return None;
        }
        let start = book.session.execution.symbols[&self.symbol].baseline;
        // 变化行与同一时刻的预期仓位原子入审计；跨阶段和改价都沿用本轮起点。
        let expected = if updates
            .iter()
            .all(|(_, row)| crate::activity::terminal(&row.6))
        {
            let mut rows: Vec<_> = book
                .session
                .execution
                .owned
                .keys()
                .filter(|k| k.0 == self.symbol)
                .map(|k| book.account.orders[k].read().evidence(k))
                .collect();
            rows.sort_unstable_by(|a, b| a.1.cmp(&b.1));
            crate::execution::confirmed_position(start, &rows)
        } else {
            None
        };
        Some(Action::SaveOrders(
            initial.then_some(start),
            expected,
            updates,
        ))
    }

    pub(super) fn progress(
        &mut self,
        book: &mut Resident,
        now: f64,
        persist: bool,
        batch: &mut Batch,
    ) -> LedgerResult<bool> {
        if persist && !self.persist_failed {
            if let Some(action) = self.checkpoint(book) {
                self.send(action, book, batch)?;
                return Ok(false);
            }
        }
        if book.account.invalid && self.error.is_none() {
            self.error = Some(Failure::blocked(
                "COMMON.POSITION.UNCONFIRMED",
                "委托或成交需要重新核对，已阻断新单并收回本腿挂单",
            ));
        }
        self.resolve_waits(book, now, batch);
        loop {
            if let Some(mut op) = self.leg.operations.pop_front() {
                if op.result.is_none() {
                    match self.step(book, &mut op, now, batch) {
                        Ok(Some(action)) => match self.send(action, book, batch) {
                            Ok(()) => {
                                self.leg.operations.push_front(op);
                                return Ok(false);
                            }
                            Err(error) => op.result = Some(Err(error.into())),
                        },
                        Err(f) => op.result = Some(Err(f)),
                        _ => {}
                    }
                }
                let Some(result) = op.result.take() else {
                    self.leg.operations.push_front(op);
                    return Ok(false);
                };
                match result {
                    Ok("withdrawn") => {
                        let handle = op.handle();
                        self.leg.leave.remove(&handle);
                        if op.pieces.is_some() || !op.cancels.is_empty() {
                            let mut cancel = Operation::new(0, Intent::Cancel(handle), now + 10.);
                            cancel.cancels = op.cancels;
                            self.leg.operations.push_front(cancel);
                        }
                    }
                    Ok(status) => batch.resolve(op.ticket, status, op.handle()),
                    Err(f) => {
                        if op.pieces.is_none()
                            && (op.ticket == 0 || !op.cancels.is_empty())
                            && !matches!(
                                book.order_view(self.leg.id, op.handle(), false)?.1,
                                "filled" | "cancelled" | "rejected"
                            )
                        {
                            self.leg
                                .leave
                                .insert(op.handle(), LeaveOrder::CancelUnconfirmed);
                            self.error.get_or_insert(f.clone());
                        }
                        batch.reject(op.ticket, f);
                    }
                }
                continue;
            }
            if !self.leg.returned && !book.account.invalid {
                let Some(request) = self.repair_action(book) else {
                    self.leg.next_check = None;
                    return Ok(false);
                };
                if let Some(action) = self.schedule_repair(request, now, batch) {
                    self.send(action, book, batch)?;
                }
                return Ok(false);
            }
            let mut cancel = None;
            for (key, owner) in book.leg_orders(self.leg.id, None) {
                let order = book.account.orders[key].read();
                if order.terminal() && order.aligned() {
                    continue;
                }
                match self.leg.leave.get(&owner.handle) {
                    Some(LeaveOrder::CancelUnconfirmed) => continue,
                    Some(LeaveOrder::Retain) if self.error.is_none() => self.resting = true,
                    _ => {
                        cancel = Some(owner.handle);
                        break;
                    }
                }
            }
            if let Some(handle) = cancel {
                self.leg
                    .operations
                    .push_back(Operation::new(0, Intent::Cancel(handle), now + 10.));
                continue;
            }
            return Ok(self.leg.returned);
        }
    }
}

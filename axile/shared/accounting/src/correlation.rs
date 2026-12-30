//! 委托、实时逐笔和资产校准共用会话内的委托身份及成交实体。
use crate::activity::{OrderInfo, OrderRow, Shared, Trade, TradeInfo, TradeRow};
use crate::execution::same_fill;
use crate::resident::{invalid, runtime, Key, LedgerResult, Resident, TradeTerms};
use crate::session::{Fill, PendingFill, Session};
use std::collections::HashMap;
use std::num::NonZeroU128;

type Identity = (String, String, String, String);

fn identity(symbol: &str, day: &str, exchange: &str, order: &str) -> Option<Identity> {
    if day.is_empty() || exchange.is_empty() || order.is_empty() {
        return None;
    }
    Some((symbol.into(), day.into(), exchange.into(), order.into()))
}

fn trade_identity(row: &TradeRow) -> Option<Identity> {
    identity(&row.0 .0, &row.0 .1, &row.0 .2, &row.2.exchange_order_id)
}

fn compatible(a: &str, b: &str) -> bool {
    a.is_empty() || b.is_empty() || a == b
}

impl Trade {
    pub(crate) fn agrees(&self, fields: &Fill, info: &TradeInfo) -> bool {
        compatible(&fields.0, &self.fields.0) && self.agrees_with_fill(fields, info)
    }

    fn agrees_with_fill(&self, fields: &Fill, info: &TradeInfo) -> bool {
        compatible(&info.client_order_id, &self.info.client_order_id)
            && compatible(&info.exchange_order_id, &self.info.exchange_order_id)
            && same_fill(fields.2, self.fields.2)
            && same_fill(fields.3, self.fields.3)
            && compatible(&info.direction, &self.info.direction)
            && compatible(&info.offset, &self.info.offset)
            && compatible(&info.position_side, &self.info.position_side)
    }
}

impl Session {
    fn check_binding(&mut self, key: Identity, id: &str) -> LedgerResult<Option<Identity>> {
        match self.order_ids.get(&key) {
            None => Ok(Some(key)),
            Some(old) if old == id => Ok(None),
            Some(_) => {
                self.identity_conflict = true;
                Err(runtime("订单关联有歧义"))
            }
        }
    }

    pub(crate) fn order_binding(
        &mut self,
        key: &Key,
        info: &OrderInfo,
    ) -> LedgerResult<Option<Identity>> {
        let Some(identity) = identity(
            &key.0,
            &info.trading_day,
            &info.exchange_id,
            &info.exchange_order_id,
        ) else {
            return Ok(None);
        };
        self.check_binding(identity, &key.1)
    }

    pub(crate) fn bind(&mut self, key: Option<Identity>, id: &str) {
        if let Some(key) = key {
            self.order_ids.insert(key, id.to_owned());
            self.retry_pending = true;
        }
    }

    pub fn associate_order(&mut self, key: &Key, info: &OrderInfo) -> LedgerResult<()> {
        let binding = self.order_binding(key, info)?;
        self.bind(binding, &key.1);
        Ok(())
    }
}

impl Resident {
    pub fn blocked(&self) -> bool {
        self.session.identity_conflict || !self.session.pending_fills.is_empty()
    }

    fn prepare_fill(&self, row: &mut TradeRow) -> Result<Option<String>, ()> {
        crate::activity::normalize_fill(row);
        if row.2.exchange_order_id.is_empty() {
            if let Some(old) = self.account.trades.get(&row.0) {
                row.2
                    .exchange_order_id
                    .clone_from(&old.read().info.exchange_order_id);
            }
        }
        self.resolve_fill(row)
    }

    // Ok(None) 只表示尚无归属，冲突不能按缺失处理。
    fn resolve_fill(&self, row: &TradeRow) -> Result<Option<String>, ()> {
        let mut id = row.1 .0.clone();
        let exchange = &row.2.exchange_order_id;
        if row.0 .1.is_empty() && row.0 .2.is_empty() && !exchange.is_empty() {
            if let Some(client) = self
                .session
                .exchange_orders
                .get(&(row.0 .0.clone(), exchange.clone()))
            {
                if (!compatible(&id, client) && &id != exchange)
                    || !compatible(&row.2.client_order_id, client)
                {
                    return Err(());
                }
                id.clone_from(client);
            }
        }
        if let Some(entity) = self.account.trades.get(&row.0) {
            let old = entity.read();
            if !compatible(&id, &old.fields.0) || !old.agrees_with_fill(&row.1, &row.2) {
                return Err(());
            }
            if id.is_empty() {
                id.clone_from(&old.fields.0);
            }
        }
        if let Some(mapped) = trade_identity(row).and_then(|k| self.session.order_ids.get(&k)) {
            if !compatible(&id, mapped) {
                return Err(());
            }
            id.clone_from(mapped);
        }
        Ok((!id.is_empty()).then_some(id))
    }

    pub fn trade_order(&self, row: &TradeRow) -> Option<String> {
        if self.session.identity_conflict {
            return None;
        }
        self.resolve_fill(row).ok().flatten()
    }

    fn conflict(&mut self) -> LedgerResult<bool> {
        self.session.identity_conflict = true;
        self.account.invalidate();
        Err(runtime("同一成交的归属或成交明细冲突，无法唯一核对"))
    }

    /// 同一帧的逐笔和累计量在一次账本借用内提交，消费方不会看到中间状态。
    pub fn record_trade(
        &mut self,
        row: TradeRow,
        terms: TradeTerms,
        report: Option<(OrderRow, String)>,
    ) -> LedgerResult<bool> {
        self.record_trade_with_trace(row, terms, report, || None)
    }

    /// 只有首次挂起的有效成交才需要引用原始记录。重报不能替换该引用。
    pub fn record_trade_with_trace(
        &mut self,
        mut row: TradeRow,
        terms: TradeTerms,
        report: Option<(OrderRow, String)>,
        pending_trace: impl FnOnce() -> Option<NonZeroU128>,
    ) -> LedgerResult<bool> {
        if let Some((order, _)) = &report {
            if order.key.0 != row.0 .0
                || !compatible(&row.1 .0, &order.key.1)
                || !compatible(&row.2.exchange_order_id, &order.info.exchange_order_id)
            {
                self.account.invalidate();
                return Err(crate::resident::invalid("成交和同帧委托身份不一致"));
            }
            row.1 .0.clone_from(&order.key.1);
        }
        let Ok(id) = self.prepare_fill(&mut row) else {
            return self.conflict();
        };
        let Some(id) = id else {
            if row.0 .0.is_empty() || row.0 .3.is_empty() {
                return self.conflict();
            }
            if !crate::activity::valid_fill(&row.1) {
                self.account.invalidate();
                return Ok(false);
            }
            if let Some(entity) = self.account.trades.get(&row.0) {
                let mut trade = entity.write();
                trade.info.exchange_order_id = row.2.exchange_order_id;
                trade.info.realized_pnl = trade.info.realized_pnl.or(row.2.realized_pnl);
            } else {
                self.account
                    .trades
                    .insert(row.0.clone(), Shared::new(Trade::from_row(&row)));
                self.session.pending_fills.push(PendingFill {
                    key: row.0,
                    terms,
                    trace: pending_trace(),
                });
            }
            return Ok(false);
        };
        row.1 .0 = id;
        if crate::activity::valid_fill(&row.1) && !row.0 .0.is_empty() && !row.0 .3.is_empty() {
            if let Some(key) = trade_identity(&row) {
                let binding = self.session.check_binding(key, &row.1 .0)?;
                self.session.bind(binding, &row.1 .0);
            }
        }
        // 重报可能已携带委托号，先取出首次回报的记录，避免在重试时二次入账。
        if let Some(index) = self
            .session
            .pending_fills
            .iter()
            .position(|p| p.key == row.0)
        {
            let pending = self.session.pending_fills.remove(index);
            self.resolve_trace(pending.trace, &row);
        }
        self.settle_trades();
        let delivered = self.book_trade(row, terms);
        if let Some((order, sampled)) = report {
            self.accept_report(order, None, sampled)?;
        }
        Ok(delivered)
    }

    pub fn settle_trades(&mut self) {
        if !std::mem::take(&mut self.session.retry_pending) || self.session.pending_fills.is_empty()
        {
            return;
        }
        for pending in std::mem::take(&mut self.session.pending_fills) {
            let mut row = self.account.trades[&pending.key].read().row(&pending.key);
            if let Some(id) = self.trade_order(&row) {
                row.1 .0 = id;
                self.resolve_trace(pending.trace, &row);
                self.book_trade(row, pending.terms);
            } else {
                self.session.pending_fills.push(pending);
            }
        }
    }

    /// Even a push with an order number can precede its synchronous receipt.
    /// A symbol selects a reservation, never a leg. Only its confirmed order
    /// number (or an explicit exchange alias) can release these references.
    pub fn report_leg(
        &mut self,
        key: &crate::resident::Key,
        pending: impl FnOnce() -> Option<NonZeroU128>,
    ) -> Option<u64> {
        if self.session.identity_conflict || key.1.is_empty() {
            return None;
        }
        if let Some(leg) = self.order_leg(key) {
            return Some(leg);
        }
        let reservation = self.session.execution.reservations.get_mut(&key.0)?;
        if reservation.state == crate::execution::SendState::Sending {
            const MAX_EARLY_CALLBACKS: usize = 256;
            if reservation.early_traces.len() < MAX_EARLY_CALLBACKS {
                if let Some(reference) = pending() {
                    reservation.early_traces.push((key.1.clone(), reference));
                }
            }
        }
        None
    }

    fn resolve_trace(&mut self, reference: Option<NonZeroU128>, row: &TradeRow) {
        if let Some(reference) = reference {
            if let Some(leg) =
                self.report_leg(&(row.0 .0.clone(), row.1 .0.clone()), || Some(reference))
            {
                self.session.resolved_traces.push((reference, leg));
            }
        }
    }

    pub fn take_resolved_traces(&mut self) -> Vec<(NonZeroU128, u64)> {
        std::mem::take(&mut self.session.resolved_traces)
    }

    // 校准必须整批通过才能发布新关联。先收集身份，再解析同批中缺少本地编号的成交。
    pub(crate) fn align_fills(&self, rows: &mut [TradeRow]) -> Option<HashMap<Identity, String>> {
        let mut ids = HashMap::new();
        for row in rows.iter_mut() {
            if let Some(id) = self.prepare_fill(row).ok()? {
                if let Some(key) = trade_identity(row) {
                    if ids.entry(key).or_insert_with(|| id.clone()) != &id {
                        return None;
                    }
                }
                row.1 .0 = id;
            }
        }
        for row in rows {
            if row.1 .0.is_empty() {
                row.1 .0 = ids.get(&trade_identity(row)?)?.clone();
            }
        }
        Some(ids)
    }
}

pub(crate) fn side(
    row: &crate::activity::TradeRow,
    cash_stock: bool,
) -> Option<(bool, bool, Option<f64>)> {
    let buy = match row.2.direction.as_str() {
        crate::activity::BUY => true,
        crate::activity::SELL => false,
        _ => return None,
    };
    let offset = row.2.offset.as_str();
    if cash_stock && (row.2.weak_identity || offset != if buy { "OPEN" } else { "CLOSE" }) {
        return None;
    }
    let today = match offset {
        "OPEN" => return Some((buy, true, None)),
        "CLOSETODAY" => Some(row.1 .2),
        "CLOSEYESTERDAY" => Some(0.),
        "CLOSE" => None,
        _ => return None,
    };
    Some((!buy, false, today))
}
pub(crate) fn confirmed(
    row: crate::activity::TradeRow,
    cash_stock: bool,
) -> LedgerResult<crate::ConfirmedFill> {
    let (long, open, _) =
        side(&row, cash_stock).ok_or_else(|| invalid("无法核对成交的持仓方向和开平"))?;
    Ok((row, (long, open)))
}
pub type TotalsInput = (
    String,
    bool,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
);
type TurnKey = (String, bool, bool);
pub struct Turnover {
    totals: HashMap<TurnKey, (f64, Option<f64>)>,
    pub volume: f64,
}
impl Turnover {
    pub fn new(rows: Vec<TotalsInput>) -> Option<Self> {
        let mut result = Self {
            totals: HashMap::new(),
            volume: 0.,
        };
        for (symbol, long, unit, open, open_amount, close, close_amount) in rows {
            for (opening, qty, amount) in
                [(true, open?, open_amount), (false, close?, close_amount)]
            {
                if qty == 0. {
                    continue;
                }
                result.volume += qty;
                let item = result
                    .totals
                    .entry((symbol.clone(), long, opening))
                    .or_insert((0., Some(0.)));
                item.0 += qty;
                item.1 = item
                    .1
                    .zip(amount)
                    .zip(unit.filter(|n| *n != 0.))
                    .map(|((base, v), u)| base + v / u);
            }
        }
        Some(result)
    }
    pub fn match_trades(
        &self,
        rows: Vec<crate::activity::TradeRow>,
    ) -> Option<Vec<crate::ConfirmedFill>> {
        let mut actual = HashMap::<TurnKey, (f64, f64)>::new();
        let mut fills = Vec::with_capacity(rows.len());
        for row in rows {
            let fill = confirmed(row, false).ok()?;
            let ((key, fields, ..), (long, open)) = &fill;
            if key.2.is_empty() {
                return None;
            }
            let totals = actual.entry((key.0.clone(), *long, *open)).or_default();
            totals.0 += fields.2;
            totals.1 += fields.2 * fields.3;
            fills.push(fill);
        }
        if actual.len() != self.totals.len() {
            return None;
        }
        for (key, (volume, value)) in &self.totals {
            let (qty, amount) = actual.get(key)?;
            if volume != qty
                || value.is_some_and(|v| {
                    !v.is_finite()
                        || !amount.is_finite()
                        || (v - amount).abs() > 1e-7_f64.max(1e-9 * v.abs().max(amount.abs()))
                })
            {
                return None;
            }
        }
        Some(fills)
    }
}

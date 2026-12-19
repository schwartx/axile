//! 标准委托、逐笔和资产校准共享成交身份。只有已归属的逐笔才进入持仓计算。
use crate::activity::{OrderInfo, OrderRow, TradeInfo, TradeRow};
use crate::execution::same_fill;
use crate::resident::{runtime, Key, LedgerResult, Resident, TradeTerms};
use crate::session::{Fill, Session};
use crate::ConfirmedFill;

fn compatible(a: &str, b: &str) -> bool {
    a.is_empty() || b.is_empty() || a == b
}

fn agrees(row: &TradeRow, fill: &Fill, info: &TradeInfo) -> bool {
    compatible(&row.1 .0, &fill.0)
        && compatible(&row.2.exchange_order_id, &info.exchange_order_id)
        && same_fill(row.1 .2, fill.2)
        && same_fill(row.1 .3, fill.3)
        && compatible(&row.2.direction, &info.direction)
        && compatible(&row.2.offset, &info.offset)
}

impl Session {
    pub fn associate_order(&mut self, key: &Key, info: &OrderInfo) -> LedgerResult<()> {
        if info.exchange_order_id.is_empty()
            || info.trading_day.is_empty()
            || info.exchange_id.is_empty()
        {
            return Ok(());
        }
        let identity = (
            key.0.clone(),
            info.trading_day.clone(),
            info.exchange_id.clone(),
            info.exchange_order_id.clone(),
        );
        match self.order_ids.entry(identity) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(key.1.clone());
                self.retry_pending = true;
            }
            std::collections::hash_map::Entry::Occupied(slot) if slot.get() != &key.1 => {
                self.identity_conflict = true;
                return Err(runtime("订单关联有歧义"));
            }
            _ => {}
        }
        Ok(())
    }
}

impl Resident {
    pub fn blocked(&self) -> bool {
        self.session.identity_conflict
            || !self.session.pending_fills.is_empty()
            || self.channels.awaiting_receipt()
    }

    pub fn trade_order(&self, row: &TradeRow) -> Option<String> {
        if self.session.identity_conflict {
            return None;
        }
        let (symbol, day, exchange, _) = &row.0;
        let id = &row.2.exchange_order_id;
        let mapped = self.session.order_ids.get(&(
            symbol.clone(),
            day.clone(),
            exchange.clone(),
            id.clone(),
        ));
        if let Some(old) = self.account.trades.get(&row.0) {
            let old = old.read();
            if !agrees(row, &old.fields, &old.info) || mapped.is_some_and(|v| *v != old.fields.0) {
                return None;
            }
            return Some(old.fields.0.clone());
        }
        mapped.cloned()
    }

    fn conflict(&mut self) -> LedgerResult<bool> {
        self.session.identity_conflict = true;
        self.account.invalidate();
        Err(runtime("同一成交的归属或成交明细冲突，无法唯一核对"))
    }

    pub fn record_trade(
        &mut self,
        mut row: TradeRow,
        terms: TradeTerms,
        report: Option<(OrderRow, String)>,
    ) -> LedgerResult<bool> {
        row.0 .3 = row.0 .3.trim().to_owned();
        let pending = self
            .session
            .pending_fills
            .iter()
            .position(|(old, _)| old.0 == row.0);
        if let Some(i) = pending {
            let old = &self.session.pending_fills[i].0;
            if !agrees(&row, &old.1, &old.2) {
                return self.conflict();
            }
            if row.2.exchange_order_id.is_empty() {
                row.2.exchange_order_id.clone_from(&old.2.exchange_order_id);
            }
        }
        let deferred = row.1 .0.is_empty();
        if !deferred
            && !row.2.exchange_order_id.is_empty()
            && self.trade_order(&row).is_some_and(|id| id != row.1 .0)
        {
            return self.conflict();
        }
        if deferred {
            if let Some((order, _)) = report.as_ref() {
                self.session.associate_order(&order.0, &order.2)?;
            }
            if let Some(id) = self.trade_order(&row) {
                row.1 .0 = id;
            } else if self.session.identity_conflict || self.account.trades.contains_key(&row.0) {
                return self.conflict();
            } else {
                if row.0 .0.is_empty() || row.0 .3.is_empty() {
                    return self.conflict();
                }
                if let Some(i) = pending {
                    let old = &mut self.session.pending_fills[i].0;
                    if old.2.exchange_order_id.is_empty() {
                        old.2.exchange_order_id = row.2.exchange_order_id;
                    }
                } else {
                    self.session.pending_fills.push((row, terms));
                }
                if let Some((order, time)) = report {
                    self.accept_report(order, None, false, false, None, time)?;
                }
                return Ok(false);
            }
        }
        if let Some(i) = pending {
            self.session.pending_fills.remove(i);
        }
        if !deferred {
            return self.book_trade(row, terms, report);
        }
        self.deliver_resolved(row, terms, report)
    }

    fn deliver_resolved(
        &mut self,
        row: TradeRow,
        terms: TradeTerms,
        report: Option<(OrderRow, String)>,
    ) -> LedgerResult<bool> {
        let delivered = self.book_trade(row.clone(), terms, report)?;
        if delivered {
            self.session.trade_events.push(row);
        }
        Ok(delivered)
    }

    pub fn settle_trades(&mut self) -> LedgerResult<()> {
        if !std::mem::take(&mut self.session.retry_pending) || self.session.pending_fills.is_empty()
        {
            return Ok(());
        }
        // 仅新增编号或采纳完整校准后重试，按成交首次到达顺序入账。
        let pending = std::mem::take(&mut self.session.pending_fills);
        for (mut row, terms) in pending {
            if let Some(id) = self.trade_order(&row) {
                row.1 .0 = id;
                self.deliver_resolved(row, terms, None)?;
            } else {
                self.session.pending_fills.push((row, terms));
            }
        }
        Ok(())
    }

    pub(crate) fn fills_aligned(&self, confirmed: Option<&[ConfirmedFill]>) -> bool {
        if self.session.identity_conflict {
            return false;
        }
        for (pending, _) in &self.session.pending_fills {
            let Some((row, _)) =
                confirmed.and_then(|rows| rows.iter().find(|(r, _)| r.0 == pending.0))
            else {
                return false;
            };
            if !agrees(pending, &row.1, &row.2) {
                return false;
            }
        }
        true
    }
}

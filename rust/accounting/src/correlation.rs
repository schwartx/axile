//! 委托、实时逐笔和资产校准共用会话内的委托身份及成交实体。
use crate::activity::{OrderInfo, OrderRow, Shared, Trade, TradeInfo, TradeRow};
use crate::execution::same_fill;
use crate::resident::{runtime, Key, LedgerResult, Resident, TradeTerms};
use crate::session::{Fill, Session};
use std::collections::HashMap;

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
        compatible(&fields.0, &self.fields.0)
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
        self.session.identity_conflict
            || !self.session.pending_fills.is_empty()
            || self.channels.awaiting_receipt()
    }

    // Ok(None) 只表示尚无归属，冲突不能按缺失处理。
    fn resolve_fill(&self, row: &TradeRow) -> Result<Option<String>, ()> {
        let mut id = row.1 .0.clone();
        if let Some(entity) = self.account.trades.get(&row.0) {
            let old = entity.read();
            if !old.agrees(&row.1, &row.2) {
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

    pub fn record_trade(
        &mut self,
        mut row: TradeRow,
        terms: TradeTerms,
        report: Option<(OrderRow, String)>,
    ) -> LedgerResult<bool> {
        row.0 .3 = row.0 .3.trim().to_owned();
        let deferred = row.1 .0.is_empty();
        if let Some((order, _)) = &report {
            if order.0 .0 != row.0 .0
                || !compatible(&row.1 .0, &order.0 .1)
                || !compatible(&row.2.exchange_order_id, &order.2.exchange_order_id)
            {
                self.account.invalidate();
                return Err(crate::resident::invalid("成交和同帧委托身份不一致"));
            }
            row.1 .0.clone_from(&order.0 .1);
        }
        if let Some(old) = self.account.trades.get(&row.0) {
            let t = old.read();
            if row.2.exchange_order_id.is_empty() {
                row.2
                    .exchange_order_id
                    .clone_from(&t.info.exchange_order_id);
            }
        }
        let Ok(id) = self.resolve_fill(&row) else {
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
                entity.write().info.exchange_order_id = row.2.exchange_order_id;
            } else {
                self.account
                    .trades
                    .insert(row.0.clone(), Shared::new(Trade::from_row(&row)));
                self.session.pending_fills.push((row.0, terms));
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
        self.session.pending_fills.retain(|(key, _)| key != &row.0);
        self.settle_trades()?;
        if deferred {
            self.deliver_resolved(row, terms, report)
        } else {
            self.book_trade(row, terms, report)
        }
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
        for (key, terms) in std::mem::take(&mut self.session.pending_fills) {
            let mut row = self.account.trades[&key].read().row(&key);
            if let Some(id) = self.trade_order(&row) {
                row.1 .0 = id;
                self.deliver_resolved(row, terms, None)?;
            } else {
                self.session.pending_fills.push((key, terms));
            }
        }
        Ok(())
    }

    // 校准必须整批通过才能发布新关联。先收集身份，再解析同批中缺少本地编号的成交。
    pub(crate) fn align_fills(&self, rows: &mut [TradeRow]) -> Option<HashMap<Identity, String>> {
        let mut ids = HashMap::new();
        for row in rows.iter_mut() {
            row.0 .3 = row.0 .3.trim().to_owned();
            if let Some(old) = self.account.trades.get(&row.0) {
                let old = old.read();
                if row.2.exchange_order_id.is_empty() {
                    row.2
                        .exchange_order_id
                        .clone_from(&old.info.exchange_order_id);
                }
            }
            if let Some(id) = self.resolve_fill(row).ok()? {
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

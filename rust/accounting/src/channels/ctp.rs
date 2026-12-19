use super::{Channels, Identity, Payload};
use crate::activity::TradeRow;
use crate::resident::{runtime, LedgerResult, Resident, TradeTerms};

impl Channels {
    pub fn restore(&mut self, facts: impl Iterator<Item = (String, Payload)>) {
        self.restored = facts.map(|(id, fact)| (id, (fact, false))).collect();
    }
    pub fn submission(&self, id: &str) -> Option<&Payload> {
        self.restored.get(id).map(|(fact, _)| fact)
    }
    pub fn reported(&mut self, id: &str, fact: Option<Payload>) {
        if let Some(updated) = fact {
            if let Some(entry) = self.restored.get_mut(id) {
                *entry = (updated, true);
            }
        } else {
            self.restored.remove(id);
        }
    }
    pub fn associate_order(
        &mut self,
        info: &crate::activity::OrderInfo,
        id: &str,
    ) -> LedgerResult<()> {
        let Some((_, _, _, exchange_order, _)) = &info.ctp_key else {
            return Ok(());
        };
        if exchange_order.is_empty() || info.trading_day.is_empty() || info.exchange_id.is_empty() {
            return Ok(());
        }
        let key = (
            info.trading_day.clone(),
            info.exchange_id.clone(),
            exchange_order.clone(),
        );
        if self.ambiguous.contains(&key) || self.exchange.get(&key).is_some_and(|old| old != id) {
            let message = format!("订单关联有歧义: {key:?}");
            self.ambiguous.insert(key);
            return Err(crate::resident::runtime(message));
        }
        self.exchange.entry(key).or_insert_with(|| id.to_owned());
        Ok(())
    }
    pub fn missing_order(&self, key: &Identity) -> bool {
        !self.exchange.contains_key(key)
    }
    fn hold(&mut self, order: Identity, row: TradeRow, unit: Option<f64>, queried: bool) {
        if let Some((old, fact, multiple, historical)) =
            self.unresolved.iter_mut().find(|(_, t, _, _)| t.0 == row.0)
        {
            if !queried {
                *historical = false;
                *multiple = unit;
            }
            if old.2.is_empty() && !order.2.is_empty() {
                *old = order;
                *fact = row;
            } else if !order.2.is_empty() && *old != order {
                self.ambiguous.insert(old.clone());
                self.ambiguous.insert(order);
            }
            return;
        }
        self.unresolved.push((order, row, unit, queried));
    }
    fn release(&mut self, key: &crate::session::FillKey) {
        self.unresolved.retain(|(_, row, _, _)| &row.0 != key);
    }
    pub fn blocked(&self) -> bool {
        self.restored.values().any(|(_, reported)| !reported)
            || !self.ambiguous.is_empty()
            || !self.unresolved.is_empty()
    }
}

impl Resident {
    pub fn ctp_trade(
        &mut self,
        mut row: TradeRow,
        unit: Option<f64>,
        queried: bool,
    ) -> LedgerResult<Option<TradeRow>> {
        row.0 .3 = row.0 .3.trim().to_owned();
        let key = (
            row.0 .1.clone(),
            row.0 .2.clone(),
            row.2.order_sys_id.clone(),
        );
        let ambiguous = self.channels.ambiguous.contains(&key);
        let Some(id) = self.channels.exchange.get(&key).filter(|_| !ambiguous) else {
            self.channels.hold(key.clone(), row, unit, queried);
            return if queried || ambiguous {
                Err(runtime(format!(
                    "CTP 成交缺少唯一可验证的订单关联: {key:?}"
                )))
            } else {
                Ok(None)
            };
        };
        row.1 .0.clone_from(id);
        if queried {
            return Ok(Some(row));
        }
        let terms = TradeTerms::Instrument {
            unit,
            cash_stock: false,
            require_close_split: true,
        };
        let delivered = self.record_trade(row.clone(), terms, None)?;
        self.channels.release(&row.0);
        if delivered {
            self.channels.trade_events.push(row);
        }
        Ok(None)
    }

    pub fn settle_ctp_trades(&mut self) -> LedgerResult<()> {
        let mut i = 0;
        while i < self.channels.unresolved.len() {
            let (key, row, unit, historical) = &self.channels.unresolved[i];
            if self.channels.missing_order(key) || self.channels.ambiguous.contains(key) {
                i += 1;
                continue;
            }
            // 只在查询中见过的成交由资产核对消费，不能作为实时增量重记。
            if *historical {
                self.channels.unresolved.remove(i);
            } else {
                self.ctp_trade(row.clone(), *unit, false)?;
            }
        }
        Ok(())
    }

    pub fn ctp_order_fields(
        &self,
        key: &crate::resident::Key,
    ) -> Option<(crate::activity::CtpKey, String)> {
        let order = self.session.get(key)?;
        Some((order.info.ctp_key.clone()?, order.info.exchange_id.clone()))
    }
}

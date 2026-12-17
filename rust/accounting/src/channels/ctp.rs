use super::{Channels, Identity, Payload};
use crate::resident::{LedgerResult, Resident};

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
    pub fn resolve(&self, key: &Identity) -> (Option<String>, bool) {
        (
            self.exchange.get(key).cloned(),
            self.ambiguous.contains(key),
        )
    }
    pub fn hold(&mut self, key: crate::session::FillKey, order: Identity, row: Payload) {
        if let Some((_, old, payload)) = self.unresolved.iter_mut().find(|(id, _, _)| id == &key) {
            if old.2.is_empty() && !order.2.is_empty() {
                *old = order;
                *payload = row;
            } else if !order.2.is_empty() && *old != order {
                self.ambiguous.insert(old.clone());
                self.ambiguous.insert(order);
            }
            return;
        }
        self.unresolved.push((key, order, row));
    }
    pub fn ready_trades<'a>(
        &'a self,
        day: &'a str,
    ) -> impl Iterator<Item = (&'a Payload, &'a String)> {
        self.unresolved.iter().filter_map(move |(_, order, row)| {
            self.exchange
                .get(order)
                .filter(|_| order.0 == day && !self.ambiguous.contains(order))
                .map(|id| (row, id))
        })
    }
    pub fn release(&mut self, key: &crate::session::FillKey) {
        self.unresolved.retain(|(k, _, _)| k != key);
    }
    pub fn blocked(&self) -> bool {
        self.restored.values().any(|(_, reported)| !reported)
            || !self.ambiguous.is_empty()
            || !self.unresolved.is_empty()
    }
}

impl Resident {
    pub fn ctp_order_fields(
        &self,
        key: &crate::resident::Key,
    ) -> Option<(crate::activity::CtpKey, String)> {
        let order = self.session.get(key)?;
        Some((order.info.ctp_key.clone()?, order.info.exchange_id.clone()))
    }
}

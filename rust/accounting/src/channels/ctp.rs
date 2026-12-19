use super::{Channels, Payload};
use crate::resident::Resident;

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
    pub fn awaiting_receipt(&self) -> bool {
        self.restored.values().any(|(_, reported)| !reported)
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

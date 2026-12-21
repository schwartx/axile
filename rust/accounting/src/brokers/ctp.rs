use crate::resident::Resident;

impl Resident {
    pub fn ctp_order_fields(
        &self,
        key: &crate::resident::Key,
    ) -> Option<(crate::activity::CtpKey, String)> {
        let order = self.session.get(key)?;
        Some((order.info.ctp_key.clone()?, order.info.exchange_id.clone()))
    }
}

use crate::resident::{Key, Resident};
use std::collections::HashMap;

#[derive(Default)]
pub struct Delivery {
    pending: Vec<f64>,
    written: Option<f64>,
}

impl Delivery {
    pub(crate) fn is_empty(&self) -> bool {
        self.pending.is_empty() && self.written.is_none()
    }
    pub fn claim(&mut self, filled: f64) -> bool {
        if self.written.is_some_and(|q| q >= filled) || self.pending.iter().any(|q| *q >= filled) {
            return false;
        }
        self.pending.push(filled);
        true
    }
    pub fn finish(&mut self, filled: f64, written: bool) {
        self.pending.retain(|q| *q != filled);
        if written {
            self.written = Some(self.written.map_or(filled, |q| q.max(filled)));
        }
    }
}

// 归属冻结到原执行的输出端。回报先于登记、写入失败、成交迟到均重用同一个交付判定。
pub type Output = std::sync::Arc<dyn std::any::Any + Send + Sync>;
#[derive(Default)]
pub struct Audit {
    origins: HashMap<Key, (Output, Delivery)>,
    pub ready: Vec<(crate::activity::OrderRow, Output)>,
}

impl Audit {
    pub fn discard(&mut self, key: &Key) {
        self.origins.remove(key);
    }

    pub fn idle(&self) -> bool {
        self.origins.values().all(|(_, d)| d.pending.is_empty())
    }

    pub fn finish(
        &mut self,
        row: &crate::activity::OrderRow,
        written: bool,
        matches: impl FnOnce(&Output) -> bool,
    ) {
        let (key, fields, ..) = row;
        let Some((output, delivery)) = self.origins.get_mut(key) else {
            return;
        };
        if !matches(output) {
            return;
        }
        delivery.finish(fields.5, written);
        if written && fields.5 >= fields.2 {
            self.origins.remove(key);
        }
    }
}

impl Resident {
    pub fn register_audit(&mut self, key: Key, output: Output) {
        self.audit
            .origins
            .insert(key.clone(), (output, Delivery::default()));
        self.audit_terminal(&key);
    }

    pub(crate) fn audit_terminal(&mut self, key: &Key) {
        let Some((output, delivery)) = self.audit.origins.get_mut(key) else {
            return;
        };
        let Some(order) = self.session.get(key).filter(|o| o.terminal()) else {
            return;
        };
        let filled = order.effective();
        if delivery.claim(filled) {
            self.audit
                .ready
                .push((order.terminal_row(key, filled), output.clone()));
        }
    }
}

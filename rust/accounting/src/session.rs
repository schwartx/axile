//! 连接内的标准委托明细和执行归属。记账接受回报后才发布给读者。
use super::{
    activity::{Activity, Order, OrderRow, Recent},
    assets::Basis,
    resident::{invalid, Key, LedgerResult, Resident},
};

use crate::activity::Shared;
use std::collections::{BTreeMap, HashMap, HashSet};

// 方向、类型、数量、价格、状态、累计成交、均价、创建及更新时间。
pub type Fields = (String, String, f64, f64, String, f64, f64, String, String);

pub type FillKey = (String, String, String, String);
pub type Fill = (String, String, f64, f64, f64);

struct Report {
    order: Shared<Order>,
    missing: bool,
    changed: u64,
}

pub struct Ownership {
    pub seq: u64,
    pub leg: u64,
    pub handle: u64,
    pub saved: Option<u64>,
    pub parent: Option<String>,
}

#[derive(Default)]
pub struct Execution {
    pub id: Option<String>,
    pub(crate) driver: Option<crate::engine::Driver>,
    pub interruption: Option<String>,
    // 迟到回报沿用原执行腿及逻辑委托身份。
    pub owned: HashMap<Key, Ownership>,
    pub symbols: HashMap<String, crate::execution::SymbolExecution>,
    pub cancelling: HashMap<Key, f64>,
    pub sending: HashMap<String, usize>,
    pub unclaimed: HashSet<Key>,
    pub(crate) terminal_deliveries: HashMap<Key, crate::channels::Delivery>,
}

impl Execution {
    pub fn finish_terminal(
        &mut self,
        key: Key,
        execution: Option<String>,
        filled: f64,
        written: bool,
    ) {
        if self.id == execution {
            if let Some(delivery) = self.terminal_deliveries.get_mut(&key) {
                delivery.finish(filled, written);
                if delivery.is_empty() {
                    self.terminal_deliveries.remove(&key);
                }
            }
        }
    }

    pub fn external(&mut self, key: Key) -> bool {
        if self.id.is_none()
            || self.interruption.is_some()
            || self.owned.contains_key(&key)
            || self.cancelling.contains_key(&key)
        {
            return false;
        }
        if self.sending.contains_key(&key.0) {
            self.unclaimed.insert(key);
            return false;
        }
        self.interruption = Some(format!(
            "检测到本轮之外的委托或成交 {} {}，停止调仓",
            key.0, key.1
        ));
        true
    }
}

pub struct OrderMetadata {
    pub execution_id: Option<String>,
    pub intent_id: Option<String>,
    pub parent_order_id: Option<String>,
    pub position_side: Option<String>,
    // 绑定层保存事件上下文快照。账本只使用上面的归属字段。
    pub context: crate::channels::Payload,
}

#[derive(Default)]
pub struct Session {
    pub execution: Execution,
    reports: HashMap<Key, Report>,
    exchange_orders: HashMap<Key, String>,
    terminal: BTreeMap<u64, Key>,
    pub version: u64,
    pub baseline: u64,
    pub invalidated: u64,
    pub complete: bool,
    pub error: Option<String>,
    pub activity: Activity,
    pub metadata: Recent<Key, OrderMetadata>,
    pub basis: Option<Basis>,
    pub sampled: String,
}

impl Session {
    pub fn claim_terminal(
        &mut self,
        report: &OrderRow,
    ) -> Option<(Option<String>, Option<&OrderMetadata>, OrderRow)> {
        if !crate::activity::terminal(&report.1 .4) {
            return None;
        }
        let key = report.0.clone();
        let terminal = match self.get(&key) {
            Some(o) if o.terminal() => o.terminal_row(&key, o.effective()),
            Some(_) => return None,
            None => report.clone(),
        };
        let run = &mut self.execution;
        let metadata = self.metadata.get(&key);
        // 用户流可早于发送回执。先入账，待委托与执行意图关联后再领取这次终态。
        if run.driver.is_some()
            && metadata.is_none()
            && (run.sending.contains_key(&key.0) || run.owned.contains_key(&key))
        {
            return None;
        }
        run.terminal_deliveries
            .entry(key)
            .or_default()
            .claim(terminal.1 .5)
            .then(|| (run.id.clone(), metadata, terminal))
    }

    pub fn new(version: u64, error: Option<String>) -> Self {
        Self {
            version,
            baseline: version,
            invalidated: version,
            error,
            ..Self::default()
        }
    }

    pub fn reference(&self, key: &Key) -> Option<Shared<Order>> {
        self.reports.get(key).map(|r| r.order.clone())
    }
    pub fn get(&self, key: &Key) -> Option<std::sync::RwLockReadGuard<'_, Order>> {
        self.reports.get(key).map(|r| r.order.read())
    }

    pub fn missing(&self, key: &Key) -> bool {
        self.reports.get(key).is_some_and(|r| r.missing)
    }

    pub fn is_terminal(&self, key: &Key) -> bool {
        self.reports
            .get(key)
            .is_some_and(|r| r.order.read().terminal())
    }

    pub fn known_symbols(&self) -> LedgerResult<Vec<String>> {
        let symbols: std::collections::BTreeSet<_> = self
            .reports
            .iter()
            .filter(|(_, r)| !r.order.read().terminal())
            .map(|(key, _)| key.0.clone())
            .collect();
        if self.reports.len() > 8192 || symbols.len() > 4096 {
            return Err(invalid("replay_interest_budget"));
        }
        Ok(symbols.into_iter().collect())
    }

    pub fn idle(&self) -> bool {
        self.complete && !self.has_outstanding()
    }

    pub(crate) fn has_outstanding(&self) -> bool {
        self.reports.len() != self.terminal.len()
    }

    pub fn has_active(&self, symbol: &str) -> bool {
        self.reports
            .iter()
            .any(|(key, r)| key.0 == symbol && !r.order.read().terminal())
    }

    pub(crate) fn cancellation_basis(&self) -> HashMap<Key, f64> {
        self.reports
            .iter()
            .filter_map(|(key, report)| {
                let order = report.order.read();
                (!order.terminal()).then(|| (key.clone(), order.effective()))
            })
            .collect()
    }

    pub fn active(&self, symbol: Option<&str>, include_missing: bool) -> Vec<OrderRow> {
        let mut rows: Vec<_> = self
            .reports
            .iter()
            .filter(|(k, r)| {
                !r.order.read().terminal()
                    && (include_missing || !r.missing)
                    && symbol.is_none_or(|s| k.0 == s)
            })
            .collect();
        rows.sort_unstable_by_key(|(_, r)| r.changed);
        rows.into_iter()
            .map(|(k, r)| {
                let mut row = r.order.read().row(k);
                if r.missing {
                    row.1 .4 = crate::activity::UNKNOWN.into();
                }
                row
            })
            .collect()
    }

    pub fn resolved(&self) -> Vec<OrderRow> {
        self.terminal
            .values()
            .skip(self.terminal.len().saturating_sub(512))
            .map(|k| self.reports[k].order.read().row(k))
            .collect()
    }

    pub fn invalidate(&mut self, message: String) {
        self.version += 1;
        self.invalidated = self.version;
        self.complete = false;
        self.error = Some(message);
    }
}

impl Resident {
    pub fn client_order_id(
        &mut self,
        symbol: String,
        client: String,
        exchange: String,
    ) -> LedgerResult<String> {
        if exchange.is_empty() {
            return Ok(client);
        }
        let old = (symbol.clone(), exchange);
        if let Some(id) = self.session.exchange_orders.get(&old) {
            if !client.is_empty() && client != *id {
                self.invalidate_orders("交易所委托编号关联到多个客户端编号".into());
                return Err(crate::resident::runtime("交易所委托身份有歧义"));
            }
            return Ok(id.clone());
        }
        if client.is_empty() {
            return Ok(old.1);
        }
        if client != old.1 {
            let key = (symbol, client.clone());
            self.account.bind_alias(&old, &key)?;
            if let Some(pending) = self.recovery.pending.get_mut(&key.0) {
                if let Some(minimum) = pending.orders.remove(&old) {
                    pending.orders.insert(key.clone(), minimum);
                }
            }
            self.session.activity.orders.remove(&old);
            if let Some(report) = self.session.reports.remove(&old) {
                self.session.terminal.remove(&report.changed);
                self.publish(key.clone(), self.session.sampled.clone());
                self.queue_terminal(&key);
            }
            let run = &mut self.session.execution;
            if let Some(phase) = run.owned.remove(&old) {
                run.owned.entry(key.clone()).or_insert(phase);
            }
            if run.unclaimed.remove(&old) && !run.owned.contains_key(&key) {
                run.unclaimed.insert(key.clone());
            }
            if let Some(qty) = run.cancelling.remove(&old) {
                run.cancelling.entry(key).or_insert(qty);
            }
        }
        self.session.exchange_orders.insert(old, client.clone());
        Ok(client)
    }

    fn publish(&mut self, key: Key, sampled: String) {
        let order = self.account.orders[&key].clone();
        let terminal = order.read().terminal();
        let session = &mut self.session;
        session.version += 1;
        session.sampled = sampled;
        session.activity.observe(key.clone(), order.clone());
        let changed = session.version;
        let old = session.reports.insert(
            key.clone(),
            Report {
                order,
                missing: false,
                changed,
            },
        );
        if let Some(old) = old {
            session.terminal.remove(&old.changed);
        }
        if terminal {
            session.terminal.insert(changed, key);
            self.trim_terminal();
        }
    }

    pub(crate) fn trim_terminal(&mut self) {
        let session = &mut self.session;
        while session.terminal.len() > 4096 {
            let Some(version) = session.terminal.iter().find_map(|(version, key)| {
                (!session.execution.owned.contains_key(key)
                    && !session.execution.cancelling.contains_key(key)
                    && !self
                        .recovery
                        .pending
                        .get(&key.0)
                        .is_some_and(|p| p.orders.contains_key(key)))
                .then_some(*version)
            }) else {
                break;
            };
            let removed = session.terminal.remove(&version).unwrap();
            session.reports.remove(&removed);
            self.account.forget_order(&removed);
        }
    }

    pub fn accepts(&self, key: &Key, filled: f64, watermark: Option<u64>) -> bool {
        self.session.reports.get(key).is_none_or(|r| {
            let order = r.order.read();
            filled >= order.fields.5
                && watermark.is_none_or(|w| {
                    filled > order.fields.5 || (r.changed <= w && !order.terminal())
                })
        })
    }

    pub fn finish_sync(
        &mut self,
        keys: HashSet<Key>,
        watermark: u64,
        drop_missing: bool,
        symbol: Option<&str>,
    ) {
        let session = &mut self.session;
        session.version += 1;
        let version = session.version;
        session.reports.retain(|key, r| {
            if r.order.read().terminal()
                || r.changed > watermark
                || keys.contains(key)
                || symbol.is_some_and(|s| key.0 != s)
            {
                return true;
            }
            // 集合中消失不能作为释放平仓冻结的证据。
            if drop_missing
                && !session.execution.owned.contains_key(key)
                && r.order.read().frozen() == 0.
                && !r.order.read().submitted
            {
                self.account.forget_order(key);
                return false;
            }
            r.missing = true;
            r.changed = version;
            true
        });
        if symbol.is_none() {
            session.baseline = session.version;
            if watermark >= session.invalidated {
                session.complete = true;
                session.error = None;
            }
        }
    }
}

impl Resident {
    // 执行引擎自行下发成交查询命令，单独核对时随查询结果交付一次补查指令。
    pub fn confirm_order(
        &mut self,
        key: Key,
        row: Option<OrderRow>,
        watermark: u64,
        sampled: String,
        project: bool,
    ) -> LedgerResult<(bool, Option<OrderRow>, bool)> {
        let accepted = if let Some(row) = row {
            if row.0 != key {
                return Err(invalid("柜台回报与查询委托身份不一致"));
            }
            self.accept_report(row, None, true, false, Some(watermark), sampled)?
        } else {
            self.queue_terminal(&key);
            false
        };
        let query_trades = self.session.execution.driver.is_none()
            && !self.session.execution.cancelling.contains_key(&key)
            && self.session.get(&key).is_some_and(|order| {
                order.terminal() && order.gap() == Some(crate::reports::Gap::Trades)
            });
        let terminal = if project {
            self.terminal_order(key)?
        } else {
            None
        };
        Ok((accepted, terminal, query_trades))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn accept_report(
        &mut self,
        (key, fields, info, raw): OrderRow,
        closing: Option<bool>,
        queried: bool,
        submitted: bool,
        watermark: Option<u64>,
        sampled: String,
    ) -> LedgerResult<bool> {
        if watermark.is_some_and(|w| w < self.session.baseline.max(self.session.invalidated)) {
            return Ok(false);
        }
        if !self.accepts(&key, fields.5, watermark) {
            self.queue_terminal(&key);
            return Ok(false);
        }
        let previous = self.session.get(&key);
        let increased = fields.5 > previous.as_ref().map_or(0., |r| r.fields.5);
        let order = Order::merge(previous.as_deref(), fields, info, raw);
        let closing = closing.or_else(|| {
            matches!(
                order.info.offset.as_str(),
                "CLOSE" | "CLOSETODAY" | "CLOSEYESTERDAY"
            )
            .then_some(order.fields.0 == crate::activity::SELL)
        });
        let changed = match previous.as_deref() {
            Some(old) => !order.same(old),
            None => true,
        };
        let known = previous.is_some();
        drop(previous);
        let terminal = order.terminal();
        let revision = self.account.revision;
        let associate = order.info.ctp_key.is_some();
        if (submitted && order.fields.4 == crate::activity::SUBMITTED)
            || order.fields.4 == crate::activity::UNKNOWN
        {
            if known {
                if !submitted && increased && !self.session.is_terminal(&key) {
                    self.account.invalidate();
                }
                return Ok(false);
            }
            if !self.account.observe_submission(
                &key,
                order,
                submitted,
                closing.map(crate::resident::sign),
            ) {
                return Ok(false);
            }
        } else if !self.account.apply_report(
            &key,
            order,
            closing.map(crate::resident::sign),
            queried,
        ) {
            return Ok(false);
        }
        if !submitted
            && revision != self.account.revision
            && (!terminal || (increased && !(queried && self.account.order_ready(&key))))
        {
            self.session.execution.external(key.clone());
        }
        if changed || self.session.missing(&key) {
            self.publish(key.clone(), sampled);
        }
        if associate {
            let order = self.account.orders[&key].read();
            self.channels.associate_order(&order.info, &key.1)?;
        }
        if terminal {
            self.queue_terminal(&key);
        }
        Ok(true)
    }
}

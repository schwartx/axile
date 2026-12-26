//! 连接内的标准委托明细和执行归属。记账接受回报后才发布给读者。
use super::{
    activity::{Activity, Order, OrderRow, Recent},
    assets::Basis,
    resident::{Key, LedgerResult, Resident},
};

use crate::activity::{OrderInfo, Shared};
use chrono::{DateTime, FixedOffset};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

// 方向、类型、数量、价格、状态、累计成交、均价、创建及更新时间。
pub type Fields = (String, String, f64, f64, String, f64, f64, String, String);
pub type FillKey = (String, String, String, String);
pub type Fill = (String, String, f64, f64, f64);

// 合并回报前先核实原始身份，避免沿用旧值后误认同一笔改单。只比较柜台提供的更新时间。
fn limit_update(
    old: &Order,
    fields: &Fields,
    info: &OrderInfo,
) -> Option<(Ordering, DateTime<FixedOffset>)> {
    let prior = &old.info;
    if !old.reported
        || old.fields.1 != crate::activity::LIMIT_ORDER
        || fields.1 != old.fields.1
        || fields.0 != old.fields.0
        || info.client_order_id.trim().is_empty()
        || info.client_order_id != prior.client_order_id
        || info.exchange_order_id != prior.exchange_order_id
        || info.account_id != prior.account_id
        || info.exchange_id != prior.exchange_id
        || info.trading_day != prior.trading_day
        || info.offset != prior.offset
        || info.position_side != prior.position_side
        || info.native_symbol != prior.native_symbol
        || info.native_identity != prior.native_identity
        || info.exchange_time.as_ref() != Some(&fields.8)
        || prior.exchange_time.as_ref() != Some(&old.fields.8)
    {
        return None;
    }
    let before = DateTime::parse_from_rfc3339(&old.fields.8).ok()?;
    let after = DateTime::parse_from_rfc3339(&fields.8).ok()?;
    (before.timestamp() > 0 && after.timestamp() > 0).then(|| (after.cmp(&before), after))
}

struct Report {
    order: Shared<Order>,
    missing: bool,
    changed: u64,
}

pub struct Ownership {
    pub seq: u64,
    pub leg: u64,
    pub handle: u64,
    pub parent: Option<String>,
}

pub enum Interruption {
    Disconnected,
    ExternalOrder(Key),
    SendUnknown(Key),
}

impl Interruption {
    pub fn trigger(&self) -> &'static str {
        match self {
            Self::Disconnected => "disconnect",
            Self::ExternalOrder(_) => "external_order",
            Self::SendUnknown(_) => "send_unknown",
        }
    }

    pub fn reason(&self) -> String {
        match self {
            Self::Disconnected => "账户连接中断".into(),
            Self::ExternalOrder((symbol, id)) => {
                format!("检测到本轮之外的委托或成交 {symbol} {id}，停止调仓")
            }
            Self::SendUnknown((symbol, id)) => {
                format!("发送结果未知，{symbol} 委托 {id} 归属待确认，已停止发单，请核对委托和成交")
            }
        }
    }
}

// 仅在本次执行中保存未入账的改量证据。发生冲突后，迟到的旧回报不能解除冲突。
pub(crate) enum BlockedResize {
    Pending(f64, f64, DateTime<FixedOffset>),
    Conflict,
}

#[derive(Default)]
pub struct Execution {
    pub(crate) blocked_resizes: HashMap<Key, BlockedResize>,
    pub id: Option<String>,
    pub(crate) command_owner: Option<u64>,
    pub interruption: Option<Interruption>,
    // 迟到回报沿用原执行腿及逻辑委托身份。
    pub owned: HashMap<Key, Ownership>,
    pub(crate) reservations: HashMap<String, crate::execution::Reservation>,
    pub cancelling: HashMap<Key, f64>,
    pub unclaimed: HashSet<Key>,
    pub(crate) unknown_without_id: HashSet<String>,
}

impl Execution {
    pub(crate) fn finish_send(&mut self, symbol: &str) {
        self.reservations.remove(symbol);
        if let Some(key) = self.unclaimed.iter().find(|k| k.0 == symbol).cloned() {
            self.external(key);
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
        // 未拿到同步回执前，无法区分本笔早到的回报和同品种的外部委托。
        if self
            .reservations
            .get(&key.0)
            .is_some_and(|r| r.state != crate::execution::SendState::Reserved)
        {
            self.unclaimed.insert(key);
            return false;
        }
        self.interruption = Some(if self.unknown_without_id.contains(&key.0) {
            Interruption::SendUnknown(key)
        } else {
            Interruption::ExternalOrder(key)
        });
        true
    }
}

pub struct OrderMetadata {
    /// 原始提交的执行腿。历史导入和外部委托没有此身份。
    pub leg: Option<std::num::NonZeroU64>,
    pub execution_id: Option<String>,
    pub intent_id: Option<String>,
    pub parent_order_id: Option<String>,
    pub position_side: Option<String>,
    pub context: (String, String),
}

pub(crate) struct PendingFill {
    pub key: FillKey,
    pub terms: crate::resident::TradeTerms,
    pub trace: Option<std::num::NonZeroU128>,
}

#[derive(Default)]
pub struct Session {
    pub execution: Execution,
    reports: HashMap<Key, Report>,
    exchange_orders: HashMap<Key, String>,
    // 合约、交易日、交易所、柜台委托号共同定位本地委托。
    pub(crate) order_ids: HashMap<(String, String, String, String), String>,
    pub(crate) identity_conflict: bool,
    pub(crate) retry_pending: bool,
    pub(crate) pending_fills: Vec<PendingFill>,
    pub(crate) resolved_traces: Vec<(std::num::NonZeroU128, u64)>,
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

    pub fn active_keys(&self) -> impl Iterator<Item = &Key> {
        self.reports
            .iter()
            .filter(|(_, r)| !r.missing && !r.order.read().terminal())
            .map(|(key, _)| key)
    }

    pub fn idle(&self) -> bool {
        self.complete && !self.has_outstanding()
    }

    pub fn has_outstanding(&self) -> bool {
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
    // 先登记整批别名，只有柜台号的早到回报也能与本批后续委托关联。
    pub fn resolve_order_ids(
        &mut self,
        rows: Vec<(String, String, String)>,
    ) -> LedgerResult<Vec<String>> {
        for (symbol, client, exchange) in &rows {
            if !client.is_empty() && !exchange.is_empty() {
                self.bind_order_id(symbol.clone(), client.clone(), exchange.clone())?;
            }
        }
        Ok(rows
            .into_iter()
            .map(|(symbol, client, exchange)| {
                if !client.is_empty() {
                    return client;
                }
                let key = (symbol, exchange);
                self.session
                    .exchange_orders
                    .get(&key)
                    .cloned()
                    .unwrap_or(key.1)
            })
            .collect())
    }

    fn bind_order_id(
        &mut self,
        symbol: String,
        client: String,
        exchange: String,
    ) -> LedgerResult<()> {
        let old = (symbol.clone(), exchange);
        if let Some(id) = self.session.exchange_orders.get(&old) {
            if client != *id {
                self.invalidate_orders("交易所委托编号关联到多个客户端编号".into());
                return Err(crate::resident::runtime("交易所委托身份有歧义"));
            }
            return Ok(());
        }
        if client != old.1 {
            let key = (symbol, client.clone());
            self.account.bind_alias(&old, &key)?;
            self.session.activity.orders.remove(&old);
            if let Some(report) = self.session.reports.remove(&old) {
                self.session.terminal.remove(&report.changed);
                self.publish(key.clone(), self.session.sampled.clone());
            }
            let run = &mut self.session.execution;
            if let Some(reservation) = run.reservations.get_mut(&key.0) {
                for (id, _) in &mut reservation.early_traces {
                    if *id == old.1 {
                        id.clone_from(&client);
                    }
                }
            }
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
        for ((s, _, _, exchange), id) in &mut self.session.order_ids {
            if s == &old.0 && exchange == &old.1 && id == exchange {
                id.clone_from(&client);
            }
        }
        self.session.exchange_orders.insert(old, client);
        Ok(())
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
                    && !session.execution.cancelling.contains_key(key))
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
    ) -> Vec<Key> {
        let mut missing = Vec::new();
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
            if !r.missing {
                missing.push(key.clone());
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
        missing
    }
}

impl Resident {
    // 收尾后的独立挂单仍可在柜台改量。只认本合约、本委托保存的原始归属，
    // 不用旧记录的编号推断，也不允许本轮占用或替单链据此改变可报数量。
    fn can_amend_order(&self, key: &Key, old: &Order) -> bool {
        let run = &self.session.execution;
        if run.owned.contains_key(key) || run.reservations.contains_key(&key.0) {
            return false;
        }
        if !old.submitted {
            return self.order_execution(key).is_none() && self.order_leg(key).is_none();
        }
        run.id.is_none() && self.original_metadata(key).is_some()
    }

    fn original_metadata(&self, key: &Key) -> Option<&OrderMetadata> {
        self.session.metadata.get(key).filter(|m| {
            !self.session.execution.cancelling.contains_key(key)
                && !self.session.identity_conflict
                && m.parent_order_id.is_none()
                && m.execution_id
                    .as_ref()
                    .is_some_and(|id| !id.trim().is_empty())
                && m.intent_id.as_ref().is_some_and(|id| !id.trim().is_empty())
        })
    }

    fn owns_unfilled(&self, key: &Key, old: &Order) -> bool {
        let run = &self.session.execution;
        let (Some(owner), Some(meta)) = (run.owned.get(key), self.original_metadata(key)) else {
            return false;
        };
        old.submitted
            && old.fields.4 == crate::activity::PENDING
            && old.fields.5 == 0.
            && old.fields.6 == 0.
            && old.fills.is_empty()
            && old.replaced == 0.
            && !self.blocked()
            && !run.reservations.contains_key(&key.0)
            && owner.parent.is_none()
            && meta.leg.is_some_and(|leg| leg.get() == owner.leg)
            && meta.execution_id == run.id
    }

    // 活动改量必须先阻断新单。只凭同价同量、时间更晚的零成交终态核销，不恢复账户可用性。
    fn verify_withdrawal(
        &self,
        key: &Key,
        old: &Order,
        fields: &Fields,
        info: &OrderInfo,
    ) -> Result<(), BlockedResize> {
        use crate::activity::{CANCELED, EXPIRED, PENDING};
        use BlockedResize::{Conflict, Pending};
        if fields.5 != 0. || fields.6 != 0. || !self.owns_unfilled(key, old) {
            return Err(Conflict);
        }
        let Some((Ordering::Greater, updated)) = limit_update(old, fields, info) else {
            return Err(Conflict);
        };
        let (volume, price) = (fields.2, fields.3);
        match self.session.execution.blocked_resizes.get(key) {
            None if fields.4 == PENDING => Err(Pending(volume, price, updated)),
            Some(Pending(v, p, at)) if *v == volume && *p == price => match fields.4.as_str() {
                PENDING => Err(Pending(volume, price, updated.max(*at))),
                CANCELED | EXPIRED if self.account.invalid && updated > *at => Ok(()),
                _ => Err(Conflict),
            },
            _ => Err(Conflict),
        }
    }

    pub fn accept_report(
        &mut self,
        row: OrderRow,
        closing: Option<bool>,
        submitted: bool,
        watermark: Option<u64>,
        sampled: String,
    ) -> LedgerResult<bool> {
        let accepted = self.merge_report(row, closing, submitted, watermark, sampled)?;
        if accepted {
            self.settle_trades();
        }
        Ok(accepted)
    }

    pub(crate) fn merge_report(
        &mut self,
        (key, fields, info): OrderRow,
        closing: Option<bool>,
        submitted: bool,
        watermark: Option<u64>,
        sampled: String,
    ) -> LedgerResult<bool> {
        let queried = watermark.is_some();
        if watermark.is_some_and(|w| w < self.session.baseline.max(self.session.invalidated)) {
            return Ok(false);
        }
        if !self.accepts(&key, fields.5, watermark) {
            return Ok(false);
        }
        let previous = self.session.get(&key);
        let increased = fields.5 > previous.as_ref().map_or(0., |r| r.fields.5);
        let resized = previous.as_ref().is_some_and(|old| {
            old.reported && !crate::execution::same_fill(old.fields.2, fields.2)
        });
        let mut amended = false;
        let mut blocked_resize = None;
        if let Some(old) = previous.as_deref().filter(|_| !submitted) {
            if self.can_amend_order(&key, old) {
                match limit_update(old, &fields, &info) {
                    Some((Ordering::Less, _)) if !increased => return Ok(false),
                    Some((Ordering::Greater, _)) => amended = resized && !old.terminal(),
                    _ => {}
                }
            } else if resized && self.session.execution.owned.contains_key(&key) {
                match self.verify_withdrawal(&key, old, &fields, &info) {
                    Ok(()) => amended = true,
                    Err(state) => blocked_resize = Some(state),
                }
            }
        }
        let order = Order::merge(previous.as_deref(), fields, info);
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
        let binding = self.session.order_binding(&key, &order.info)?;
        if let Some(state) = blocked_resize {
            self.session
                .execution
                .blocked_resizes
                .insert(key.clone(), state);
        }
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
            amended,
        ) {
            if resized {
                self.session.invalidate("委托数量变化尚未核清".into());
            }
            return Ok(false);
        }
        self.session.bind(binding, &key.1);
        if !submitted
            && revision != self.account.revision
            && (!terminal || (increased && !(queried && self.account.order_ready(&key))))
        {
            self.session.execution.external(key.clone());
        }
        if changed || self.session.missing(&key) {
            self.publish(key, sampled);
        }
        Ok(true)
    }
}

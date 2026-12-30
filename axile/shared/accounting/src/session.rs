//! 连接内的标准委托明细和执行归属。记账接受回报后才发布给读者。
use super::{
    activity::{Activity, Order, OrderRow, Recent},
    assets::Basis,
    resident::{Key, LedgerResult, Resident},
};

use crate::activity::{OrderInfo, Shared, Update};
use crate::order_state::{FinishReason, OrderState};
use chrono::{DateTime, FixedOffset};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

pub type FillKey = (String, String, String, String);
pub type Fill = (String, String, f64, f64, f64);

// 合并回报前先核实原始身份，避免沿用旧值后误认同一笔改单。只比较柜台提供的更新时间。
fn limit_update(old: &Order, info: &OrderInfo) -> Option<(Ordering, DateTime<FixedOffset>)> {
    let prior = &old.info;
    if old.state == OrderState::Unobserved
        || prior.order_type != crate::activity::LIMIT_ORDER
        || !info.same_client_order(prior)
        || info.exchange_order_id != prior.exchange_order_id
        || info.offset != prior.offset
        || info.native_symbol != prior.native_symbol
        || info.native_identity != prior.native_identity
        || info.exchange_time.as_ref() != Some(&info.updated)
        || prior.exchange_time.as_ref() != Some(&prior.updated)
    {
        return None;
    }
    let before = prior.exchange_time()?;
    let after = info.exchange_time()?;
    Some((after.cmp(&before), after))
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
    pub(crate) exchange_orders: HashMap<Key, String>,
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

    // 新逐笔也会推进活跃委托的可见成交量。终态已锁定，不改变其归档顺序。
    pub(crate) fn record_fill(&mut self, key: &Key) {
        if let Some(report) = self
            .reports
            .get_mut(key)
            .filter(|r| !r.order.read().terminal())
        {
            self.version += 1;
            report.changed = self.version;
        }
    }

    pub(crate) fn query(&self, key: &Key, watermark: u64) -> Update {
        Update::Query {
            stale: self.reports.get(key).is_some_and(|r| r.changed > watermark),
        }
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
                    row.status = crate::activity::UNKNOWN.into();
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
    // 柜台有时只回传交易所编号。带交易日和交易所的编号由 order_binding 单独限定作用域。
    pub(crate) fn resolve_order_key(&self, row: &mut OrderRow) {
        let (key, info) = (&mut row.key, &row.info);
        if info.trading_day.is_empty()
            && info.exchange_id.is_empty()
            && key.1 == info.exchange_order_id
            && info.client_order_id.is_empty()
        {
            if let Some(client) = self.session.exchange_orders.get(key) {
                key.1.clone_from(client);
            }
        }
    }

    fn bind_order_id(&mut self, key: &Key, exchange: &str) -> LedgerResult<()> {
        let client = &key.1;
        let old = (key.0.clone(), exchange.to_owned());
        if let Some(id) = self.session.exchange_orders.get(&old) {
            if client != id {
                self.invalidate_orders("交易所委托编号关联到多个客户端编号".into());
                return Err(crate::resident::runtime("交易所委托身份有歧义"));
            }
            return Ok(());
        }
        if client != &old.1 {
            if self.account.orders.get(&old).is_some_and(|o| {
                let o = o.read();
                o.submitted || !o.info.client_order_id.is_empty()
            }) {
                self.invalidate_orders("交易所委托编号与已有客户端编号冲突".into());
                return Err(crate::resident::runtime("交易所委托身份有歧义"));
            }
            self.account.bind_alias(&old, key)?;
            self.session.activity.orders.remove(&old);
            if let Some(report) = self.session.reports.remove(&old) {
                self.session.terminal.remove(&report.changed);
                self.publish(key.clone(), self.session.sampled.clone());
            }
            let run = &mut self.session.execution;
            if let Some(reservation) = run.reservations.get_mut(&key.0) {
                for (id, _) in &mut reservation.early_traces {
                    if *id == old.1 {
                        id.clone_from(client);
                    }
                }
            }
            if run.unclaimed.remove(&old) && !run.owned.contains_key(key) {
                run.unclaimed.insert(key.clone());
            }
            if let Some(qty) = run.cancelling.remove(&old) {
                run.cancelling.entry(key.clone()).or_insert(qty);
            }
        }
        self.session.exchange_orders.insert(old, client.clone());
        self.session.retry_pending = true;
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

    pub(crate) fn finish_sync(
        &mut self,
        keys: HashMap<Key, Update>,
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
                || keys.contains_key(key)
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
            && old.state == OrderState::Working(0.)
            && old.info.avg_price == 0.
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
        next: &OrderInfo,
        state: OrderState,
    ) -> Result<(), BlockedResize> {
        use BlockedResize::{Conflict, Pending};
        use OrderState::{Finished, Working};
        if state.reported() != 0. || next.avg_price != 0. || !self.owns_unfilled(key, old) {
            return Err(Conflict);
        }
        let Some((Ordering::Greater, updated)) = limit_update(old, next) else {
            return Err(Conflict);
        };
        let (volume, price) = (next.volume, next.price);
        match self.session.execution.blocked_resizes.get(key) {
            None if state == Working(0.) => Err(Pending(volume, price, updated)),
            Some(Pending(v, p, at)) if *v == volume && *p == price => match state {
                Working(0.) => Err(Pending(volume, price, updated.max(*at))),
                Finished(FinishReason::Canceled | FinishReason::Expired, _)
                    if self.account.invalid && updated > *at =>
                {
                    Ok(())
                }
                _ => Err(Conflict),
            },
            _ => Err(Conflict),
        }
    }

    pub fn accept_report(
        &mut self,
        mut row: OrderRow,
        watermark: Option<u64>,
        sampled: String,
    ) -> LedgerResult<bool> {
        if watermark.is_some_and(|w| w < self.session.baseline.max(self.session.invalidated)) {
            return Ok(false);
        }
        self.resolve_order_key(&mut row);
        let source = watermark.map_or(Update::Report, |w| self.session.query(&row.key, w));
        let accepted = self.merge_report(row, source, sampled)?;
        self.settle_trades();
        Ok(accepted)
    }

    pub(crate) fn merge_report(
        &mut self,
        row: OrderRow,
        source: Update,
        sampled: String,
    ) -> LedgerResult<bool> {
        let Ok(state) = row.state() else {
            self.invalidate_orders("委托状态或数量无效".into());
            return Ok(false);
        };
        self.observe(row.key, row.info, state, source, sampled)
    }

    pub(crate) fn observe(
        &mut self,
        key: Key,
        next: OrderInfo,
        state: OrderState,
        source: Update,
        sampled: String,
    ) -> LedgerResult<bool> {
        if next.trading_day.is_empty()
            && next.exchange_id.is_empty()
            && !next.exchange_order_id.is_empty()
            && key.1 == next.client_order_id
        {
            self.bind_order_id(&key, &next.exchange_order_id)?;
        }
        let entity = self.account.entity(&key);
        let mut order = entity.write();
        let increased = state.reported() > order.state.reported();
        let resized = order.state != OrderState::Unobserved
            && !crate::execution::same_fill(order.info.volume, next.volume);
        let submitted = matches!(source, Update::Submission { .. });
        let query = matches!(source, Update::Query { .. });
        let update = match source {
            Update::Submission { .. } => source,
            Update::Query { stale: true } if !increased => return Ok(false),
            Update::Query { stale: true } => source,
            _ if self.can_amend_order(&key, &order) => match limit_update(&order, &next) {
                Some((Ordering::Less, _)) if !increased => return Ok(false),
                Some((Ordering::Greater, _)) if resized && !order.terminal() => Update::Amendment,
                _ => source,
            },
            _ if resized && self.session.execution.owned.contains_key(&key) => {
                match self.verify_withdrawal(&key, &order, &next, state) {
                    Ok(()) => Update::Amendment,
                    Err(blocked) => {
                        self.session
                            .execution
                            .blocked_resizes
                            .insert(key.clone(), blocked);
                        source
                    }
                }
            }
            _ => source,
        };
        let binding = self.session.order_binding(&key, &next)?;
        let before = order.frozen();
        let prior = (order.state, order.info.volume, order.submitted, order.close);
        let changed = match order.observe(next, state, update) {
            Ok(changed) => changed,
            Err(conflict) => {
                let message = if resized {
                    "委托数量变化尚未核清".into()
                } else {
                    format!("委托 {} {} 回报冲突：{conflict:?}", key.0, key.1)
                };
                self.invalidate_orders(message.clone());
                // 推送返回错误会使宿主断线，并跳过同帧真实成交的发布。
                return if submitted {
                    Err(crate::resident::invalid(message))
                } else {
                    Ok(false)
                };
            }
        };
        let changed_exposure =
            prior != (order.state, order.info.volume, order.submitted, order.close);
        let side = order.close;
        let delta = order.frozen() - before;
        let terminal = order.terminal();
        drop(order);
        self.session.bind(binding, &key.1);
        if changed_exposure {
            self.account.revision += 1;
            if let Some(sign) = side {
                self.account
                    .adjust_frozen(&key.0, sign, delta, query && prior.3.is_none());
            }
            if !submitted
                && (!terminal || (increased && !(query && self.account.order_ready(&key))))
            {
                self.session.execution.external(key.clone());
            }
        }
        let publish =
            changed || self.session.missing(&key) || !self.session.reports.contains_key(&key);
        if publish {
            self.publish(key, sampled);
        }
        Ok(publish)
    }
}

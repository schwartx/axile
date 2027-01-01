//! 账户持有条件单。行情回调只判断触发、撤回本地授权，持久化和报撤单在工作线程执行。
mod coordination;
mod dispatch;
mod model;
mod worker;
use super::{
    broker::{SendFailure, SendResult},
    pb,
    price::PriceData,
    Account, Error, Result, Topic,
};
use axile_accounting::resident::Resident;
use axile_storage::conditional as store;
pub(in crate::runtime) use model::ExitRules;
pub use model::{Basis, Kind, Plan, Rule};
use model::{Group, Origin, State, EPS};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, MutexGuard,
    },
};
use store::{Allocation, Allocations};
use tokio::sync::Notify;

use super::resident::Permit;

#[derive(Default)]
pub(super) struct Book {
    groups: BTreeMap<String, Group>,
    running: HashMap<String, String>,
    allocations: Allocations,
    sending: HashSet<String>,
    prices: HashMap<String, VecDeque<worker::Observation>>,
    price_generation: u64,
    // 与账户回报共用游标。主单仍在成交时，只在账本发生变化后重算保护价。
    observed: Option<(u64, u64, bool)>,
    unsaved: Vec<Group>,
    // 当前连接还未核清的合约。查询失败可重试，不写进保护组的永久阻断原因。
    recovering: BTreeMap<String, String>,
    repaired: Option<worker::Recovery>,
    waits: HashMap<String, (i64, String)>,
    status: String,
    revision: u64,
    updated: i64,
    reason: String,
}

#[derive(serde::Serialize)]
struct Detail<'a> {
    #[serde(flatten)]
    group: &'a Group,
    #[serde(flatten)]
    allocation: &'a Allocation,
    state: &'static str,
    reason: String,
    remaining: f64,
    pending: f64,
    source: &'a str,
    latest: Option<f64>,
}

impl Book {
    pub(super) fn blocks_orders(&self, symbol: &str, now: i64) -> bool {
        self.recovering.contains_key(symbol)
            || self
                .groups
                .values()
                .chain(&self.unsaved)
                .any(|g| g.symbol == symbol && g.blocks_orders(now))
    }

    // 待处理的行情和已到点的定时条件都由保护任务按顺序裁定。
    // 尚未授权的主单只能跳过自身排队的行情，不能跳过撤余单或退出时间。
    fn require_decided(&self, symbol: &str, attached: Option<&str>, now: i64) -> Result<()> {
        if self.unsaved.iter().any(|g| g.symbol == symbol)
            || self.groups.values().any(|g| {
                g.symbol == symbol
                    && ((Some(g.id.as_str()) != attached && self.prices.contains_key(&g.id))
                        || g.deadline().is_some_and(|t| t <= now))
            })
        {
            return Err(Error::unavailable("同合约保护决策尚未核清"));
        }
        Ok(())
    }

    fn begin_recovery(&mut self) {
        self.repaired = None;
        self.recovering = self
            .groups
            .values()
            .map(|g| (g.symbol.clone(), "等待核对关联委托和成交".into()))
            .collect();
    }

    fn restore(path: &str, id: i64) -> Result<Self> {
        let (groups, allocations) = store::load_active(path, id)?;
        let mut b = Self {
            status: "recovering".into(),
            allocations,
            ..Default::default()
        };
        // 只有最后一次发送可能尚未取得柜台编号。
        let restore_group = |data: &str| -> Result<Group> {
            let g: Group = serde_json::from_str(data)?;
            for (i, e) in g.exits.iter().enumerate() {
                if (!e.terminal && (e.not_sent || e.order_id.is_none() && i + 1 != g.exits.len()))
                    || (e.terminal
                        && !e.not_sent
                        && e.order_id.as_deref().is_none_or(str::is_empty))
                {
                    return Err(Error::unavailable("保护退出记录与委托终态不一致，禁止恢复"));
                }
            }
            Ok(g)
        };
        for (data, staged) in groups {
            let g = restore_group(&data)?;
            b.allocation(&g.side())?;
            // 暂存决策需走正式提交，连同策略撤权时间一起落库。
            if let Some(data) = staged {
                let next = restore_group(&data)?;
                if next.id != g.id || next.revision != g.revision || next.side() != g.side() {
                    return Err(Error::unavailable("保护决策与原组不一致，禁止恢复"));
                }
                b.unsaved.push(next);
            }
            b.updated = b.updated.max(g.events.last().map_or(0, |e| e.at));
            b.groups.insert(g.id.clone(), g);
        }
        Ok(b)
    }
    // 摘要、订阅详情和插件查询共享同一份解释，不把瞬时行情和等待原因写进交易状态。
    fn describe<'a>(
        &'a self,
        g: &'a Group,
        (latest, warning): (Option<f64>, Option<String>),
    ) -> Result<Detail<'a>> {
        let recovery = self.recovering.get(&g.symbol);
        let pending = g.pending();
        let state = if g.blocked() || recovery.is_some() {
            "blocked"
        } else if g.winner.is_some() {
            if pending <= EPS {
                "triggered"
            } else {
                "exiting"
            }
        } else if g.opened <= EPS {
            "pending"
        } else {
            "active"
        };
        let reason = (!g.reason.is_empty())
            .then_some(g.reason.as_str())
            .or_else(|| recovery.map(String::as_str))
            .or_else(|| g.pending_reason())
            .or_else(|| self.waits.get(&g.id).map(|(_, reason)| reason.as_str()))
            .or(warning.as_deref())
            .unwrap_or_default()
            .to_owned();
        Ok(Detail {
            group: g,
            allocation: self.allocation(&g.side())?,
            state,
            reason,
            remaining: g.remaining(),
            pending,
            source: &g.execution,
            latest,
        })
    }

    fn view(
        &self,
        frame: &mut pb::AccountUpdate,
        detail: bool,
        prices: impl Fn(&Group) -> (Option<f64>, Option<String>),
    ) -> Result<()> {
        let mut s = pb::ConditionalSummary {
            state: self.status.clone(),
            revision: self.revision,
            updated_ms: self.updated,
            reason: self.reason.clone(),
            ..Default::default()
        };
        let mut assigned = HashMap::new();
        if detail {
            for g in self.groups.values() {
                *assigned.entry(g.side()).or_insert(0.) += g.allocated();
            }
        }
        for g in self.groups.values() {
            s.groups += 1;
            let row = self.describe(g, prices(g))?;
            if !row.reason.is_empty() && s.state == "running" {
                s.state = "degraded".into();
                s.reason.clone_from(&row.reason);
            }
            for o in g.orders.iter().filter(|o| o.state.active()) {
                s.active += 1;
                if row.state == "blocked" || o.state == State::Blocked {
                    if s.state == "running" {
                        s.state = "degraded".into();
                        s.reason = "存在无效保护价，请核对子单".into();
                    }
                    s.blocked += 1;
                    continue;
                }
                match o.state {
                    State::Waiting => s.waiting += 1,
                    State::Monitoring => s.monitoring += 1,
                    State::Triggered => s.triggered += 1,
                    State::Partial if row.pending <= EPS => s.triggered += 1,
                    _ => s.executing += 1,
                }
            }
            if detail {
                let mut row: pb::ConditionalGroup =
                    serde_json::from_value(serde_json::to_value(row)?)?;
                row.assigned = assigned.get(&g.side()).copied();
                frame.conditional_groups.push(row);
            }
        }
        frame.conditional_summary = Some(s);
        Ok(())
    }
    fn changed(&mut self, a: &Account) {
        self.revision += 1;
        self.updated = a.clock.ms();
        a.notify(Topic::ConditionalSummary);
        a.notify(Topic::ConditionalDetail);
    }
}

// 只有写入方排队等待 SQLite。行情回调和账户快照只拿 book，永远不拿 writer。
type Locked<'a> = MutexGuard<'a, Book>;
struct Writer<'a> {
    account: &'a Account,
    _serial: MutexGuard<'a, ()>,
}

impl<'a> Writer<'a> {
    fn book(&self) -> Locked<'a> {
        self.account.conditional.book.lock().unwrap()
    }

    fn commit(&self, b: Locked<'a>, g: Group) -> Result<Locked<'a>> {
        if g.revision > 0 && b.groups.get(&g.id) == Some(&g) {
            return Ok(b);
        }
        self.commit_changes(b, vec![g], Allocations::new())
    }

    fn commit_changes(
        &self,
        b: Locked<'a>,
        groups: Vec<Group>,
        mut changes: Allocations,
    ) -> Result<Locked<'a>> {
        changes.retain(|key, side| b.allocations.get(key) != Some(side));
        if groups.is_empty() && changes.is_empty() {
            return Ok(b);
        }
        if groups
            .iter()
            .any(|g| b.unsaved.iter().any(|pending| pending.id == g.id))
        {
            return Err(Error::unavailable("触发记录等待落库，暂停变更"));
        }
        self.write_groups(b, Some(groups), changes)
    }

    fn flush_decisions(&self, mut b: Locked<'a>) -> Result<Locked<'a>> {
        while !b.unsaved.is_empty() {
            b = self.write_groups(b, None, Allocations::new())?;
        }
        Ok(b)
    }

    // 普通变更由调用方传入。待提交决策留在原队列中，写库期间继续阻止同合约下单。
    fn write_groups(
        &self,
        mut b: Locked<'a>,
        updates: Option<Vec<Group>>,
        mut changes: Allocations,
    ) -> Result<Locked<'a>> {
        let a = self.account;
        let groups = updates.as_deref().unwrap_or(&b.unsaved);
        let mut rows = Vec::with_capacity(groups.len());
        let now_us = a.clock.time_us();
        let now = now_us.div_euclid(1000);
        for g in groups {
            let old = b.groups.get(&g.id);
            let revoke = old.is_some_and(|previous| previous.blocks_orders(now))
                != g.blocks_orders(now)
                || g.taken() && !old.is_some_and(Group::taken);
            rows.push(store::Record {
                id: g.id.clone(),
                revision: g.revision + 1,
                active: g.active(),
                symbol: g.symbol.clone(),
                execution: g.execution.clone(),
                revoke_us: revoke.then_some(now_us),
                document: serde_json::to_string(g)?,
            });
        }
        // 版本切换中沿用原有的逐组行情队列。成功以新版本回放，失败仍以旧版本回放。
        for row in &rows {
            if b.groups.contains_key(&row.id) {
                b.prices.entry(row.id.to_owned()).or_default();
            }
        }
        drop(b);
        let committed = store::commit(&a.path, a.account_id, &rows, &mut changes);
        let mut b = self.book();
        for row in &rows {
            if b.prices.get(&row.id).is_some_and(VecDeque::is_empty) {
                b.prices.remove(&row.id);
            }
        }
        if let Err(e) = committed {
            if updates.is_none() {
                let now = a.clock.ms();
                for g in b.unsaved.iter().filter(|g| g.blocks_orders(now)) {
                    a.residents
                        .invalidate_contract(&g.symbol, a.clock.time_us());
                }
                // 复用原版本的文档，只序列化写库期间追加的决定。
                let mut staged = Vec::new();
                for (i, g) in b.unsaved.iter().enumerate().filter(|(_, g)| g.active()) {
                    let doc = match rows.get_mut(i) {
                        Some(row) => std::mem::take(&mut row.document),
                        None => serde_json::to_string(g)?,
                    };
                    staged.push((g.id.clone(), g.revision, doc));
                }
                drop(b);
                let _ = store::stage(&a.path, a.account_id, &staged);
            }
            return Err(e.into());
        }
        // 只取走已提交的前缀。后到的决定保持原顺序，下一批再提交。
        let groups = updates.unwrap_or_else(|| b.unsaved.drain(..rows.len()).collect());
        b.allocations.extend(changes);
        // 先撤回整批授权，再回放提交期间积压的行情。
        for row in &rows {
            if let Some(cutoff) = row.revoke_us {
                a.residents.invalidate_contract(&row.symbol, cutoff);
            }
        }
        let mut added = false;
        let mut retired = false;
        for (mut g, row) in groups.into_iter().zip(rows) {
            g.revision = row.revision;
            if row.active {
                if g.blocked() || !g.clear_id.is_empty() || (g.entry_done && g.winner.is_none()) {
                    b.waits.remove(&g.id);
                }
                // 主单和每一笔退出共用回执屏障。同步推送先入账，回执交接后再核对。
                if b.groups
                    .get(&g.id)
                    .map_or(!g.entry_done, |old| g.exits.len() > old.exits.len())
                {
                    b.sending.insert(g.id.clone());
                }
                b.resume_prices(a, &g);
                added |= b.groups.insert(row.id, g).is_none();
            } else {
                b.groups.remove(&g.id);
                b.prices.remove(&g.id);
                retired = true;
                b.waits.remove(&g.id);
            }
        }
        // 和落库归档一致，按整批提交后的活动组释放最后一份底仓与恢复标记。
        if retired {
            let Book {
                groups,
                allocations,
                recovering,
                ..
            } = &mut *b;
            let live: HashSet<_> = groups.values().map(|g| (&g.symbol, g.long)).collect();
            allocations.retain(|(s, long), _| live.contains(&(s, *long)));
            recovering.retain(|s, _| live.contains(&(s, true)) || live.contains(&(s, false)));
        }
        if added || retired {
            a.conditional
                .active
                .store(!b.groups.is_empty(), Ordering::Release);
            a.residents.refresh();
        }
        b.changed(a);
        Ok(b)
    }
}

pub fn offline(path: &str, id: i64, detail: bool) -> Result<pb::AccountUpdate> {
    let mut book = Book::restore(path, id)?;
    book.status = "offline".into();
    let mut view = pb::AccountUpdate {
        account_id: id,
        reset: true,
        ..Default::default()
    };
    book.view(&mut view, detail, |_| (None, None))?;
    Ok(view)
}

pub struct Engine {
    pub(super) book: Mutex<Book>,
    writer: Mutex<()>,
    active: AtomicBool,
    pub(super) wake: std::sync::Arc<Notify>,
}
impl Engine {
    pub(super) fn load(path: &str, id: i64) -> Result<Self> {
        let mut book = Book::restore(path, id)?;
        let runs = book
            .groups
            .values()
            .filter(|g| !g.clear_id.is_empty())
            .map(|g| g.clear_id.as_str())
            .collect();
        let fills = store::closing_fills(path, id, &runs)?;
        for g in book.groups.values_mut().filter(|g| !g.clear_id.is_empty()) {
            g.restored_clear = fills
                .get(&(g.clear_id.clone(), g.symbol.clone(), g.long))
                .copied();
        }
        book.begin_recovery();
        Ok(Self {
            active: AtomicBool::new(!book.groups.is_empty()),
            book: Mutex::new(book),
            writer: Mutex::new(()),
            wake: Default::default(),
        })
    }
    pub(super) fn has_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
    pub(super) fn symbols(&self) -> Vec<String> {
        // 订阅汇总在账户层统一排序去重。
        self.book
            .lock()
            .unwrap()
            .groups
            .values()
            .map(|g| g.symbol.clone())
            .collect()
    }
}

impl Book {
    fn claim_exits(&self, account_key: &str, ledger: &mut Resident, symbol: &str) -> Result<()> {
        let mut exits = Vec::new();
        for g in self.groups.values().filter(|g| g.symbol == symbol) {
            for exit in g.live_exits() {
                let unknown = || Error::unavailable("保护退出委托归属尚未核清");
                if g.winner.is_none() || g.bound_key != account_key {
                    return Err(unknown());
                }
                let key = (g.symbol.clone(), exit.order_id.clone().ok_or_else(unknown)?);
                exits.push((key, exit.id.as_str(), g.long, exit.quantity));
            }
        }
        ledger.restore_exits(symbol, exits)?;
        Ok(())
    }
}

impl Account {
    fn protection_writer(&self) -> Writer<'_> {
        Writer {
            account: self,
            _serial: self.conditional.writer.lock().unwrap(),
        }
    }

    pub(super) fn conditional_clear(&self, execution: &str) -> Result<()> {
        let writer = self.protection_writer();
        let b = writer.flush_decisions(writer.book())?;
        let now = self.clock.ms();
        let mut changes: Vec<_> = b.groups.values().cloned().collect();
        for g in &mut changes {
            g.begin_clear(now, execution);
        }
        drop(writer.commit_changes(b, changes, Allocations::new())?);
        self.conditional.wake.notify_one();
        Ok(())
    }
    // 只在有读者时读取订阅缓存。在取得保护锁之前检查连接，不能持锁调用柜台。
    fn protection_prices(&self) -> impl Fn(&Group) -> (Option<f64>, Option<String>) + '_ {
        let now = self.clock.time_us();
        let broker = self
            .conditional
            .has_active()
            .then(|| self.broker().ok())
            .flatten()
            .filter(|b| b.state().is_ok_and(|s| s.market_available()));
        let v = super::price::validation::Validation::push(self, now);
        move |g| {
            let price = || -> Result<Option<f64>> {
                if !self.symbol_open(&g.symbol)? {
                    return Ok(None);
                }
                let b = broker
                    .as_ref()
                    .ok_or_else(|| Error::unavailable("行情订阅中断"))?;
                let q = b
                    .host
                    .quotes
                    .last_event(&g.symbol)
                    .ok_or_else(|| Error::unavailable("等待有效行情"))?;
                let price = g.checked_price(&q, &v)?;
                if q.timestamp > g.price_since
                    || (q.timestamp == g.price_since && g.parent.is_empty())
                {
                    Ok(Some(price))
                } else if g.opened > EPS {
                    Err(Error::unavailable("等待成交后的有效行情"))
                } else {
                    Ok(None)
                }
            };
            let latest = price();
            let warning = g.overdue_exit(now / 1000).map(|e| {
                format!(
                    "退出委托 {} 已等待 {} 秒，仍在核对",
                    e.order_id.as_deref().unwrap_or(&e.id),
                    (now / 1000 - e.created_ms) / 1000
                )
            });
            match latest {
                Ok(value) => (value, warning),
                Err(e) => (None, warning.or(Some(e.message))),
            }
        }
    }

    pub(super) fn conditional_view(
        &self,
        frame: &mut pb::AccountUpdate,
        detail: bool,
    ) -> Result<()> {
        let prices = self.protection_prices();
        self.conditional
            .book
            .lock()
            .unwrap()
            .view(frame, detail, prices)
    }

    pub fn conditional_detail(&self, id: &str) -> Result<Option<serde_json::Value>> {
        {
            let prices = self.protection_prices();
            let b = self.conditional.book.lock().unwrap();
            if let Some(g) = b.groups.get(id) {
                return Ok(Some(serde_json::to_value(b.describe(g, prices(g))?)?));
            }
        }
        store::archived(&self.path, self.account_id, id)?
            .as_deref()
            .map(|s| serde_json::from_str(s).map_err(Into::into))
            .transpose()
    }
    fn update_group<T>(
        &self,
        id: &str,
        f: impl FnOnce(&Book, &mut Group) -> Result<T>,
    ) -> Result<T> {
        let writer = self.protection_writer();
        let b = writer.book();
        let mut g = b
            .groups
            .get(id)
            .cloned()
            .ok_or_else(|| Error::missing("条件单组不存在或已结束"))?;
        let output = f(&b, &mut g)?;
        drop(writer.commit(b, g)?);
        Ok(output)
    }
    pub(super) fn protect_position(
        &self,
        owner: &str,
        permit: &Permit,
        symbol: &str,
        long: bool,
        quantity: f64,
        average: f64,
        tick: f64,
        (plan, lots): (Plan, ExitRules),
    ) -> Result<()> {
        self.current()?;
        if !self.ready()? {
            return Err(Error::unavailable("账户尚未就绪"));
        }
        let g = plan.prepare(
            Origin {
                now: self.clock.ms(),
                market: self.market_schedule,
                symbol,
                long,
                tick,
                execution: owner,
                bound_key: &self.key,
                quantity,
                position_price: Some(average),
            },
            lots,
            self.order_cap(symbol)?,
        )?;
        self.register_group(permit, g)
    }

    fn register_group(&self, permit: &Permit, mut group: Group) -> Result<()> {
        let algorithms = (self.strategy.algorithms)();
        let model = self.broker()?.state()?.parameter_model;
        for rule in group.orders.iter().filter(|o| o.kind != Kind::CancelEntry) {
            super::execution::reduction::prepare(
                self,
                &*algorithms,
                &group.symbol,
                rule.config(),
                &model,
            )?;
        }
        let writer = self.protection_writer();
        let b = writer.book();
        permit.check(&group.symbol, false)?;
        let allocation = b.assign(self, &mut group)?;
        let changes = [(group.side(), allocation)].into();
        drop(writer.commit_changes(b, vec![group], changes)?);
        self.conditional.wake.notify_one();
        Ok(())
    }

    pub(super) fn cancel_protection(&self, owner: &str, permit: &Permit, id: &str) -> Result<()> {
        self.current()?;
        self.update_group(id, |b, g| {
            permit.check(&g.symbol, false)?;
            let now = self.clock.ms();
            b.require_decided(&g.symbol, None, now)?;
            if g.execution != owner || b.recovering.contains_key(&g.symbol) || !g.releasable() {
                return Err(Error::invalid("仅来源实例可撤销未触发且主单已核清的保护"));
            }
            g.finish(now, State::Cancelled, "来源实例撤销保护");
            Ok(())
        })?;
        self.conditional.wake.notify_one();
        Ok(())
    }
    pub(super) fn attach(
        &self,
        (plan, lots): (Plan, ExitRules),
        owner: &str,
        permit: &Permit,
        symbol: &str,
        tick: f64,
        sub: &axile_accounting::engine::Submission,
    ) -> Result<String> {
        if sub.offset != "open" || sub.parent.is_some() {
            return Err(Error::invalid("只有新开仓主单可关联条件单"));
        }
        let g = plan.prepare(
            Origin {
                now: self.clock.ms(),
                market: self.market_schedule,
                symbol,
                long: sub.buy,
                tick,
                execution: owner,
                bound_key: &self.key,
                quantity: sub.quantity,
                position_price: None,
            },
            lots,
            self.order_cap(symbol)?,
        )?;
        let id = g.id.clone();
        self.register_group(permit, g)?;
        Ok(id)
    }

    pub(super) fn authorize_strategy_order(
        &self,
        permit: &Permit,
        symbol: &str,
        attached: Option<&str>,
        id: &str,
        order: &axile_accounting::engine::Submission,
        begin: impl FnOnce(&mut Resident) -> Result<()>,
    ) -> Result<()> {
        let writer = self.protection_writer();
        permit.check(symbol, false)?;
        let check = |b: &Book, now: i64| {
            b.require_decided(symbol, attached, now)?;
            if b.blocks_orders(symbol, now) {
                return Err(Error::unavailable("条件单接管中，禁止继续报单"));
            }
            Ok(())
        };
        let mut b = writer.book();
        if order.offset != "open" && b.allocations.contains_key(&(symbol.to_owned(), !order.buy)) {
            return Err(Error::unavailable(
                "该方向已有条件单保护，请先确认保护组归属",
            ));
        }
        if let Some(key) = attached {
            check(&b, self.clock.ms())?;
            let mut g = b
                .groups
                .get(key)
                .cloned()
                .ok_or_else(|| Error::unavailable("主单保护已失效"))?;
            g.parent = id.into();
            g.log(self.clock.ms(), format!("主单发送授权 {id}"));
            b = writer.commit(b, g)?;
        }
        // 等待落库或账本期间可能已触发，临发时重新检查。
        let mut ledger = self.ledger.lock();
        check(&b, self.clock.ms())?;
        begin(&mut ledger)
    }
    pub(in crate::runtime) fn protection_receipt(
        &self,
        id: &str,
        result: &SendResult,
    ) -> Result<()> {
        let writer = self.protection_writer();
        let mut b = writer.book();
        // 回执移交给同一个写入方。落库期间的行情和此前等待回执的行情共用一条队列。
        b.sending.remove(id);
        b.observed = None;
        let mut g = b
            .groups
            .get(id)
            .cloned()
            .ok_or_else(|| Error::missing("保护组已失效"))?;
        let now = self.clock.ms();
        if g.entry_done {
            match result {
                Ok(order) => g.record_exit_id(order, now)?,
                Err((kind, e)) => g.fail_exit(now, *kind, &e.message),
            }
        } else {
            match result {
                Ok(order) => {
                    g.parent = order.clone();
                    g.log(now, format!("主单回执 {order}"))
                }
                Err((SendFailure::Unknown, e)) => {
                    g.unknown_send = true;
                    g.log(now, format!("主单结果未知，禁止重发 · {}", e.message));
                }
                Err((_, e)) => {
                    // 账本已确认未发送或明确拒绝，没有待查主单。
                    g.entry_done = true;
                    g.finish(now, State::Invalidated, &e.message);
                }
            }
        }
        let saved = writer.commit(b, g).map(drop);
        self.conditional.wake.notify_one();
        saved
    }
}

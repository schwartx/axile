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
use coordination::Allocations;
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
use tokio::sync::Notify;

// 单轮执行被接管后永久失效。常驻实例复用归属编号，每次命令只认当前回调的授权。
#[derive(Clone, Copy)]
pub(super) enum Source<'a> {
    Execution(&'a str),
    Resident(&'a str, &'a super::resident::Permit),
}

impl<'a> Source<'a> {
    fn id(self) -> &'a str {
        match self {
            Self::Execution(id) | Self::Resident(id, _) => id,
        }
    }

    fn check(self, symbol: &str) -> Result<()> {
        match self {
            Self::Execution(_) => Ok(()),
            Self::Resident(_, permit) => permit.check(symbol, false),
        }
    }
}

#[derive(serde::Deserialize)]
pub(super) struct PositionPlan {
    symbol: String,
    long: bool,
    quantity: f64,
    average: f64,
    plan: Plan,
}

#[derive(Default)]
pub(super) struct Book {
    groups: BTreeMap<String, Group>,
    allocations: Allocations,
    sending: HashSet<String>,
    prices: HashMap<String, VecDeque<worker::Observation>>,
    price_generation: u64,
    unsaved: Vec<Group>,
    // 当前连接还未核清的合约。查询失败可重试，不写进保护组的永久阻断原因。
    recovering: BTreeMap<String, String>,
    latest: HashMap<String, f64>,
    waits: HashMap<String, String>,
    warnings: HashMap<String, String>,
    status: String,
    revision: u64,
    updated: i64,
    reason: String,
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

    fn can_publish_base(&self, symbol: &str, taken: &store::Takeovers, now: i64) -> bool {
        !taken.symbols.contains(symbol)
            && self.require_decided(symbol, None).is_ok()
            && !self.blocks_orders(symbol, now)
    }

    // 仅本次尚未授权的主单可跳过自身的排队行情，不能跳过其他组的保护。
    fn require_decided(&self, symbol: &str, attached: Option<&str>) -> Result<()> {
        if self.unsaved.iter().any(|g| g.symbol == symbol)
            || self.groups.values().any(|g| {
                g.symbol == symbol
                    && Some(g.id.as_str()) != attached
                    && self.prices.contains_key(&g.id)
            })
        {
            return Err(Error::unavailable("同合约保护决策尚未核清"));
        }
        Ok(())
    }

    fn begin_recovery(&mut self) {
        self.recovering = self
            .groups
            .values()
            .filter(|g| !g.imported)
            .map(|g| (g.symbol.clone(), "等待核对关联委托和成交".into()))
            .collect();
    }

    fn restore(path: &str, id: i64) -> Result<Self> {
        // 0060 旧文档的减仓量只归属创建保护组的那轮执行。
        #[derive(serde::Deserialize)]
        struct SavedAllocation {
            floor: f64,
            #[serde(default)]
            floor_credits: BTreeMap<String, f64>,
            floor_reduced: Option<f64>,
        }

        let mut b = Self {
            status: "recovering".into(),
            ..Default::default()
        };
        for data in store::load_active(path, id)? {
            // 直接从 JSON 读取两份类型。启用 arbitrary_precision 时不能用
            // serde 的 flatten 缓冲区反序列化保护组内的小数。
            let mut g: Group = serde_json::from_str(&data)?;
            // 旧记录只在归属编号中标记了常驻来源。
            g.resident |= g.execution.starts_with("resident-");
            if !g.imported {
                let mut saved: SavedAllocation = serde_json::from_str(&data)?;
                let side = b.allocations.entry(g.side()).or_default();
                // 老版本同向组可能记录不同的底仓，按最保守的值恢复。
                side.floor = side.floor.max(saved.floor);
                if let Some(closed) = saved.floor_reduced {
                    saved.floor_credits.insert(g.execution.clone(), closed);
                }
                for (run, closed) in saved.floor_credits {
                    let credited = side.credited.entry(run).or_default();
                    *credited = credited.max(closed);
                }
            }
            if g.price_since == 0 {
                g.price_since = g
                    .fills
                    .iter()
                    .filter(|f| f.opening)
                    .filter_map(|f| model::fill_ms(&f.time))
                    .max()
                    .or_else(|| g.events.first().map(|e| e.at))
                    .unwrap_or(0);
            }
            // 旧版将部分退出记录为永久阻断。只迁移这个已知可通过整户清仓核清的原因。
            if g.reason == "退出委托未全部成交，剩余保护待核对" {
                g.exit_issue = Some(std::mem::take(&mut g.reason));
            }
            b.updated = b.updated.max(g.events.last().map_or(0, |e| e.at));
            b.groups.insert(g.id.clone(), g);
        }
        Ok(b)
    }
    fn view(&self, frame: &mut pb::AccountUpdate, detail: bool) -> Result<()> {
        let mut s = pb::ConditionalSummary {
            state: self.status.clone(),
            revision: self.revision,
            updated_ms: self.updated,
            reason: self.reason.clone(),
            ..Default::default()
        };
        let mut assigned = HashMap::new();
        if detail {
            for g in self.groups.values().filter(|g| !g.imported) {
                *assigned.entry(g.side()).or_insert(0.) += g.allocated();
            }
        }
        for g in self.groups.values() {
            s.groups += 1;
            let recovery = self.recovering.get(&g.symbol);
            let blocked = g.blocked() || recovery.is_some();
            let warn = recovery
                .or_else(|| self.waits.get(&g.id))
                .or_else(|| self.warnings.get(&g.id));
            if blocked && s.state == "running" {
                s.state = "degraded".into();
                s.reason = recovery
                    .map(String::as_str)
                    .or_else(|| g.pending_reason())
                    .unwrap_or(&g.reason)
                    .to_string();
            }
            if let Some(reason) = warn {
                if s.state == "running" {
                    s.state = "degraded".into()
                }
                if s.reason.is_empty() {
                    s.reason = reason.clone()
                }
            }
            for o in g.orders.iter().filter(|o| o.state.active()) {
                s.active += 1;
                if blocked || o.state == State::Blocked {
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
                    State::Partial if g.pending <= EPS => s.triggered += 1,
                    _ => s.executing += 1,
                }
            }
            if detail {
                let mut row: pb::ConditionalGroup =
                    serde_json::from_value(serde_json::to_value(g)?)?;
                row.latest = self.latest.get(&g.id).copied();
                row.assigned = assigned.get(&g.side()).copied();
                if g.winner.is_some() && g.pending <= EPS && !blocked {
                    row.state = "triggered".into();
                }
                if blocked && row.state != "closed" {
                    row.state = "blocked".into();
                }
                if row.reason.is_empty() {
                    row.reason = g
                        .pending_reason()
                        .map(String::from)
                        .or_else(|| warn.cloned())
                        .unwrap_or_default()
                }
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
    serial: MutexGuard<'a, ()>,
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
        mut groups: Vec<Group>,
        changes: Allocations,
    ) -> Result<Locked<'a>> {
        let a = self.account;
        // 仅持久化时投影到底层组记录。同向组共享一次版本校验和事务。
        if !changes.is_empty() {
            let mut updates = groups
                .into_iter()
                .map(|g| (g.id.clone(), g))
                .collect::<BTreeMap<_, _>>();
            for g in b.groups.values().filter(|g| !g.imported) {
                let key = g.side();
                let Some(next) = changes.get(&key) else {
                    continue;
                };
                if b.allocations.get(&key) == Some(next) {
                    continue;
                }
                updates
                    .entry(g.id.clone())
                    .or_insert_with(|| g.clone())
                    .log(
                        a.clock.ms(),
                        format!("核对同向保护后保留底仓 {}", next.floor),
                    );
            }
            groups = updates.into_values().collect();
        }
        if groups
            .iter()
            .any(|g| b.unsaved.iter().any(|pending| pending.id == g.id))
        {
            return Err(Error::unavailable("触发记录等待落库，暂停变更"));
        }
        self.write_groups(b, groups, changes)
    }

    fn flush_decisions(&self, mut b: Locked<'a>) -> Result<Locked<'a>> {
        let a = self.account;
        while !b.unsaved.is_empty() {
            // 锁外提交期间，其他组仍可锁定触发。只确认这一批，不覆盖后来的决定。
            let pending = b.unsaved.clone();
            let n = pending.len();
            b = match self.write_groups(b, pending, Allocations::new()) {
                Ok(mut b) => {
                    b.unsaved.drain(..n);
                    b
                }
                Err(e) => {
                    let b = self.book();
                    let now = a.clock.ms();
                    a.residents.invalidate_decisions(
                        |symbol| {
                            b.unsaved
                                .iter()
                                .any(|g| g.symbol == symbol && g.blocks_orders(now))
                        },
                        Some(a.clock.time_us()),
                    );
                    let rows = b
                        .unsaved
                        .iter()
                        .filter(|g| g.active())
                        .map(|g| {
                            Ok((
                                g.id.clone(),
                                g.revision,
                                serde_json::to_string(&b.snapshot(g, None)?)?,
                            ))
                        })
                        .collect::<Result<Vec<_>>>()?;
                    drop(b);
                    let _ = store::stage(&a.path, a.account_id, &rows);
                    return Err(e);
                }
            };
        }
        Ok(b)
    }

    fn write_groups(
        &self,
        mut b: Locked<'a>,
        mut groups: Vec<Group>,
        changes: Allocations,
    ) -> Result<Locked<'a>> {
        let a = self.account;
        let mut rows = Vec::with_capacity(groups.len());
        let mut takeovers = Vec::new();
        let now_us = a.clock.time_us();
        let now = now_us.div_euclid(1000);
        for g in &mut groups {
            let old = b.groups.get(&g.id);
            let revoke = old.is_some_and(|previous| previous.blocks_orders(now))
                != g.blocks_orders(now)
                || g.taken() && !old.is_some_and(Group::taken);
            g.revision += 1;
            let taken = g.took_over();
            if taken && old.is_none_or(|prior| !prior.took_over() || prior.takeovers != g.takeovers)
            {
                takeovers.push(&*g);
            }
            rows.push(store::Record {
                id: &g.id,
                revision: g.revision,
                active: g.active(),
                symbol: &g.symbol,
                execution: &g.execution,
                taken,
                revoke_us: revoke.then_some(now_us),
                document: serde_json::to_string(&b.snapshot(g, Some(&changes))?)?,
            });
        }
        // 版本切换中沿用原有的逐组行情队列。成功以新版本回放，失败仍以旧版本回放。
        for row in &rows {
            if b.groups.contains_key(row.id) {
                b.prices.entry(row.id.to_owned()).or_default();
            }
        }
        drop(b);
        let committed = store::commit(&a.path, a.account_id, &rows);
        if committed.is_ok() && !takeovers.is_empty() {
            a.record_takeovers(takeovers);
        }
        let mut b = self.book();
        for row in &rows {
            if b.prices.get(row.id).is_some_and(VecDeque::is_empty) {
                b.prices.remove(row.id);
            }
        }
        committed?;
        b.allocations.extend(changes);
        // 与授权、恢复共用条件单锁。落库和内存使用同一批撤权决定。
        for row in rows {
            if let Some(cutoff) = row.revoke_us {
                a.residents
                    .invalidate_decisions(|symbol| symbol == row.symbol, Some(cutoff));
            }
        }
        for g in groups {
            if g.active() {
                if g.blocked() || !g.clear_id.is_empty() || (g.entry_done && g.winner.is_none()) {
                    b.waits.remove(&g.id);
                }
                b.groups.insert(g.id.clone(), g);
            } else {
                b.groups.remove(&g.id);
                b.prices.remove(&g.id);
                if g.resident {
                    a.residents.refresh();
                }
                if b.recovering.contains_key(&g.symbol)
                    && !b
                        .groups
                        .values()
                        .any(|other| !other.imported && other.symbol == g.symbol)
                {
                    b.recovering.remove(&g.symbol);
                    a.residents.refresh();
                }
                b.release_allocation(&g);
                b.latest.remove(&g.id);
                b.warnings.remove(&g.id);
                b.waits.remove(&g.id);
            }
        }
        let active = !b.groups.is_empty();
        if a.conditional.active.swap(active, Ordering::AcqRel) != active {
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
    book.view(&mut view, detail)?;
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
            .filter(|g| !g.imported && !g.clear_id.is_empty())
            .map(|g| g.clear_id.as_str())
            .collect();
        let fills = store::closing_fills(path, id, &runs, true)?;
        for g in book
            .groups
            .values_mut()
            .filter(|g| !g.imported && !g.clear_id.is_empty())
        {
            g.restored_clear = fills
                .get(&(g.clear_id.clone(), g.symbol.clone(), g.long))
                .copied();
        }
        // 发送授权先落盘，若成交先于底仓更新落盘，只补上两者之间的差额。
        let runs = book
            .allocations
            .values()
            .flat_map(|side| side.credited.keys().map(String::as_str))
            .collect();
        let fills = store::closing_fills(path, id, &runs, false)?;
        for ((symbol, long), side) in &mut book.allocations {
            side.credit(|run| {
                fills
                    .get(&(run.into(), symbol.clone(), *long))
                    .copied()
                    .unwrap_or_default()
            });
        }
        book.begin_recovery();
        Ok(Self {
            active: AtomicBool::new(!book.groups.is_empty()),
            book: Mutex::new(book),
            writer: Mutex::new(()),
            wake: Default::default(),
        })
    }
    pub(super) fn view(&self, frame: &mut pb::AccountUpdate, detail: bool) -> Result<()> {
        self.book.lock().unwrap().view(frame, detail)
    }
    pub(super) fn has_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
    pub(super) fn resident_symbols(&self) -> HashSet<String> {
        self.book
            .lock()
            .unwrap()
            .groups
            .values()
            .filter(|g| !g.imported && g.resident)
            .map(|g| g.symbol.clone())
            .collect()
    }

    pub(super) fn symbols(&self) -> Vec<String> {
        let b = self.book.lock().unwrap();
        let mut keys = b
            .groups
            .values()
            .filter(|g| !g.imported)
            .map(|g| g.symbol.clone())
            .collect::<Vec<_>>();
        keys.sort();
        keys.dedup();
        keys
    }
}

impl Account {
    fn protection_writer(&self) -> Writer<'_> {
        Writer {
            account: self,
            serial: self.conditional.writer.lock().unwrap(),
        }
    }

    // 只保留已确认归属的具体退出委托。整户清仓取得全部旧单，普通调仓不接管保护退出。
    pub(super) fn preserve_portfolio_orders(&self, owners: &[String], clear: bool) -> Result<()> {
        let b = self.conditional.book.lock().unwrap();
        let mut exits = Vec::new();
        if !clear {
            for g in b.groups.values().filter(|g| !g.imported) {
                for exit in g.exits.iter().filter(|e| !e.terminal) {
                    let unknown = || Error::unavailable("保护退出委托归属尚未核清，禁止扫描旧单");
                    if g.winner.is_none()
                        || g.bound_key != self.key
                        || b.recovering.contains_key(&g.symbol)
                    {
                        return Err(unknown());
                    }
                    let key = (g.symbol.clone(), exit.order_id.clone().ok_or_else(unknown)?);
                    exits.push((key, exit.id.as_str(), g.long, exit.quantity));
                }
            }
        }
        let mut ledger = self.ledger.lock();
        ledger.preserve_exits(exits)?;
        ledger.preserve_managed(owners);
        Ok(())
    }

    pub(super) fn can_reclaim_protection(&self, symbol: &str, owner: &str) -> bool {
        self.conditional
            .book
            .lock()
            .unwrap()
            .can_reclaim(symbol, owner, &self.key, self.clock.ms())
    }

    pub(super) fn release_base_protection(
        &self,
        symbol: &str,
        owner: &str,
        base: f64,
        run: &str,
    ) -> Result<bool> {
        let broker = self.require_ready()?;
        let writer = self.protection_writer();
        let b = writer.flush_decisions(writer.book())?;
        if self.with_takeovers(run, |t| t.symbols.contains(symbol))? {
            return Ok(false);
        }
        let changes = {
            let ledger = self.ledger.lock();
            if broker.check_portfolio_orders(Some(symbol)).is_err() {
                return Ok(false);
            }
            b.release_increment(
                &ledger,
                symbol,
                owner,
                base,
                &self.key,
                run,
                self.clock.ms(),
            )
        };
        let Some(changes) = changes else {
            return Ok(false);
        };
        if !changes.is_empty() {
            drop(writer.commit_changes(b, changes, Allocations::new())?);
            self.conditional.wake.notify_one();
        }
        Ok(true)
    }

    pub(super) fn conditional_clear(&self, execution: &str) -> Result<()> {
        let writer = self.protection_writer();
        let b = writer.flush_decisions(writer.book())?;
        let mut changes = vec![];
        for mut g in b.groups.values().cloned() {
            if g.imported || g.clear_id == execution {
                continue;
            }
            g.begin_clear(self.clock.ms(), execution);
            changes.push(g);
        }
        if !changes.is_empty() {
            drop(writer.commit_changes(b, changes, Allocations::new())?);
        }
        Ok(())
    }
    pub fn conditional_detail(&self, id: &str) -> Result<Option<serde_json::Value>> {
        {
            let b = self.conditional.book.lock().unwrap();
            if let Some(g) = b.groups.get(id) {
                let mut detail = if g.imported {
                    serde_json::to_value(g)?
                } else {
                    serde_json::to_value(b.snapshot(g, None)?)?
                };
                let recovery = b.recovering.get(&g.symbol);
                if g.blocked() || recovery.is_some() {
                    detail["state"] = "blocked".into();
                }
                if g.reason.is_empty() {
                    if let Some(reason) = recovery
                        .map(String::as_str)
                        .or_else(|| g.pending_reason())
                        .or_else(|| b.waits.get(id).map(String::as_str))
                    {
                        detail["reason"] = reason.into();
                    }
                }
                return Ok(Some(detail));
            }
        }
        store::detail(&self.path, self.account_id, id)?
            .as_deref()
            .map(|s| serde_json::from_str(s).map_err(Into::into))
            .transpose()
    }
    fn update_group<T>(&self, id: &str, f: impl FnOnce(&mut Group) -> Result<T>) -> Result<T> {
        let writer = self.protection_writer();
        let b = writer.book();
        let mut g = b
            .groups
            .get(id)
            .cloned()
            .ok_or_else(|| Error::missing("条件单组不存在或已结束"))?;
        let output = f(&mut g)?;
        drop(writer.commit(b, g)?);
        Ok(output)
    }
    fn exit_cap(&self, symbol: &str) -> Result<Option<u64>> {
        super::execution::pricing::order_cap(
            &self.config.lock().unwrap()["trade_rules"][symbol]["max_single_order_size"],
        )
    }
    fn instrument_exit_rules(&self, symbol: &str) -> Result<ExitRules> {
        use super::execution::pricing;
        if self.instrument_kind() == "futures" {
            let mut lots = ExitRules {
                step: 1.,
                minimum: 1.,
                maximum: None,
                trade_n: 0,
                split: false,
            };
            if self.uses_catalog() {
                let row = self
                    .broker()?
                    .specs(&[symbol.to_owned()])?
                    .remove(symbol)
                    .ok_or_else(|| Error::invalid("缺少合约规格"))?;
                let config = self.config.lock().unwrap();
                lots.split = pricing::close_policy(&config)?
                    .resolve(symbol, &row.exchange)
                    .split;
                let (min, max) = row.bounds(false, false);
                lots.minimum = min.unwrap_or(1) as f64;
                lots.maximum = max.map(|v| v as f64);
            }
            return Ok(lots);
        }
        let header = self
            .ledger
            .assets(Some(symbol), self.execution_frame().execution_id.as_deref())?
            .0;
        pricing::Pricing::new(
            self,
            &header,
            std::iter::once((symbol, 0.)),
            &Default::default(),
        )?
        .exit_rules(symbol)
    }
    // 账户内插件可保护已确认的持仓。数量必须由来源显式分配，不自动认领同合约底仓。
    pub(super) fn protect_position(
        &self,
        source: Source<'_>,
        symbol: &str,
        long: bool,
        quantity: f64,
        average: f64,
        tick: f64,
        plan: Plan,
    ) -> Result<()> {
        let request = PositionPlan {
            symbol: symbol.to_owned(),
            long,
            quantity,
            average,
            plan,
        };
        self.protect_batch(source, None, vec![(request, tick)])
    }

    pub(super) fn protect_strategy(
        &self,
        run: &str,
        portfolio: i64,
        requests: Vec<PositionPlan>,
    ) -> Result<()> {
        if !self.risk.executing(run) || self.execution_frame().execution_id.as_deref() != Some(run)
        {
            return Err(Error::invalid("只能在本次正式执行中提交组合保护"));
        }
        let symbols = requests
            .iter()
            .map(|r| r.symbol.as_str())
            .collect::<HashSet<_>>();
        let quotes = self.broker()?.quotes(
            &symbols.into_iter().collect::<Vec<_>>(),
            super::broker::QuoteUse::Snapshot,
        )?;
        let mut input = Vec::new();
        for r in requests {
            let tick = quotes
                .get(&r.symbol)
                .and_then(|q| q.price_tick)
                .ok_or_else(|| Error::invalid("缺少组合保护最小价位"))?;
            input.push((r, tick));
        }
        self.protect_batch(Source::Execution(run), Some(portfolio), input)
    }

    fn protect_batch(
        &self,
        owner: Source<'_>,
        portfolio: Option<i64>,
        requests: Vec<(PositionPlan, f64)>,
    ) -> Result<()> {
        self.current()?;
        let label = portfolio.map(|id| format!("组合 {id}"));
        let source = label.as_deref().unwrap_or(owner.id());
        let mut groups = Vec::with_capacity(requests.len());
        for (r, tick) in requests {
            if source.trim().is_empty()
                || !super::orders::valid_symbol(&r.symbol)
                || r.symbol.is_empty()
                || !self.ready()?
            {
                return Err(Error::invalid("条件单来源、合约或账户状态无效"));
            }
            let lots = self.instrument_exit_rules(&r.symbol)?;
            lots.check(&r.plan, r.quantity, self.exit_cap(&r.symbol)?)?;
            let mut g = r.plan.prepare(Origin {
                now: self.clock.ms(),
                market: self.market_schedule,
                symbol: &r.symbol,
                long: r.long,
                tick,
                execution: owner.id(),
                resident: matches!(owner, Source::Resident(..)),
                source,
                bound_key: &self.key,
                quantity: r.quantity,
                position_price: Some(r.average),
            })?;
            g.lots = Some(lots);
            groups.push(g);
        }
        let writer = self.protection_writer();
        let b = writer.book();
        for g in &groups {
            owner.check(&g.symbol)?;
        }
        let changes = b.assign_groups(self, &mut groups)?;
        drop(writer.commit_changes(b, groups, changes)?);
        self.conditional.wake.notify_one();
        Ok(())
    }
    pub(super) fn cancel_protection(&self, source: Source<'_>, id: &str) -> Result<()> {
        self.current()?;
        let writer = self.protection_writer();
        let b = writer.book();
        let mut g = b
            .groups
            .get(id)
            .cloned()
            .ok_or_else(|| Error::missing("条件单组不存在或已结束"))?;
        source.check(&g.symbol)?;
        b.require_decided(&g.symbol, None)?;
        if g.execution != source.id()
            || b.recovering.contains_key(&g.symbol)
            || g.winner.is_some()
            || !g.reconciled()
            || !g.clear_id.is_empty()
        {
            return Err(Error::invalid("仅来源实例可撤销未触发且主单已核清的保护"));
        }
        g.finish(self.clock.ms(), State::Cancelled, "来源实例撤销保护");
        drop(writer.commit(b, g)?);
        self.conditional.wake.notify_one();
        Ok(())
    }
    pub(super) fn attach(
        &self,
        plan: Plan,
        owner: Source<'_>,
        source: &str,
        symbol: &str,
        tick: f64,
        sub: &axile_accounting::engine::Submission,
    ) -> Result<String> {
        if sub.offset != "open" || sub.parent.is_some() {
            return Err(Error::invalid("只有新开仓主单可关联条件单"));
        }
        let lots = self.instrument_exit_rules(symbol)?;
        lots.check(&plan, sub.quantity, self.exit_cap(symbol)?)?;
        let mut g = plan.prepare(Origin {
            now: self.clock.ms(),
            market: self.market_schedule,
            symbol,
            long: sub.buy,
            tick,
            execution: owner.id(),
            resident: matches!(owner, Source::Resident(..)),
            source,
            bound_key: &self.key,
            quantity: sub.quantity,
            position_price: None,
        })?;
        g.lots = Some(lots);
        let id = g.id.clone();
        let writer = self.protection_writer();
        let b = writer.book();
        owner.check(symbol)?;
        let changes = b.assign_groups(self, std::slice::from_mut(&mut g))?;
        let mut b = writer.commit_changes(b, vec![g], changes)?;
        b.sending.insert(id.clone());
        self.conditional.wake.notify_one();
        Ok(id)
    }
    fn with_takeovers<T>(
        &self,
        run: &str,
        f: impl FnOnce(&mut store::Takeovers) -> T,
    ) -> Result<T> {
        let mut current = self.execution.lock().unwrap();
        let active = current
            .as_mut()
            .filter(|e| e.progress.execution_id.as_deref() == Some(run))
            .ok_or_else(|| Error::busy("执行已切换"))?;
        Ok(f(&mut active.takeovers))
    }

    // 普通执行的编号是新分配的。仅补发在计划开始前读取同链历史，和组提交串行，查询期间不锁行情。
    pub(super) fn inherit_takeovers(&self, run: &str) -> Result<()> {
        let _writer = self.protection_writer();
        let history = store::supplement_takeovers(&self.path, self.account_id, run)?;
        self.with_takeovers(run, |taken| {
            taken.executions.extend(history.executions);
            taken.symbols.extend(history.symbols);
        })
    }

    // 调用方已提交这一批保护组。原执行、显式接管和补发步骤共用同一份判定，归档不能解禁。
    fn record_takeovers(&self, groups: Vec<&Group>) {
        let mut current = self.execution.lock().unwrap();
        let Some(active) = current
            .as_mut()
            .filter(|e| e.progress.kind != "clear_positions")
        else {
            return;
        };
        let Some(run) = active.progress.execution_id.as_ref() else {
            return;
        };
        let taken = &mut active.takeovers;
        let mut added = Vec::new();
        for g in groups {
            if !taken.symbols.contains(&g.symbol)
                && (taken.executions.contains(&g.execution)
                    || g.takeovers.iter().any(|run| taken.executions.contains(run)))
            {
                taken.symbols.insert(g.symbol.clone());
                added.push(g.symbol.as_str());
            }
        }
        if !added.is_empty() {
            let run = run.clone();
            drop(current);
            self.preempt_execution(&run, &added);
        }
    }

    // 每批定量或底仓交接只在边界刷新一次。临发授权始终读取本轮最新集合。
    pub(super) fn protection_takeovers(&self, run: &str) -> Result<HashSet<String>> {
        let writer = self.protection_writer();
        let _book = writer.flush_decisions(writer.book())?;
        self.with_takeovers(run, |taken| taken.symbols.clone())
    }

    // 底仓发布与保护组落库串行。行情只拿 book，不能把行情锁带进执行结果事务。
    pub(super) fn guard_base_publication(
        &self,
        run: &str,
        bases: &mut Vec<serde_json::Value>,
    ) -> Result<MutexGuard<'_, ()>> {
        let writer = self.protection_writer();
        let b = writer.flush_decisions(writer.book())?;
        let now = self.clock.ms();
        self.with_takeovers(run, |taken| {
            bases.retain(|base| {
                base["symbol"]
                    .as_str()
                    .is_some_and(|s| b.can_publish_base(s, taken, now))
            });
        })?;
        Ok(writer.serial)
    }

    pub(super) fn authorize_parent<G>(
        &self,
        source: Source<'_>,
        symbol: &str,
        clear: bool,
        attached: Option<&str>,
        id: &str,
        order: &axile_accounting::engine::Submission,
        lock_driver: impl FnOnce() -> G,
        begin: impl FnOnce(G, &mut Resident) -> Result<()>,
    ) -> Result<()> {
        // 保护写入完成后才能拿 Driver，随后在同一份账本上核对份额并登记发送。
        let register = |reduction: Option<(&Book, &coordination::Side)>| {
            let driver = lock_driver();
            let mut ledger = self.ledger.lock();
            if let Some((groups, key)) = reduction {
                groups.check_reduction(&ledger, key, order, &self.key, self.clock.shanghai())?;
            }
            begin(driver, &mut ledger)
        };
        if clear {
            return register(None);
        }
        let writer = self.protection_writer();
        if let Source::Execution(run) = source {
            if self.with_takeovers(run, |t| t.symbols.contains(symbol))? {
                return Err(Error::unavailable("原任务已被条件单接管"));
            }
        }
        let check = |b: &Book| {
            b.require_decided(symbol, attached)?;
            if b.blocks_orders(symbol, self.clock.ms()) {
                return Err(Error::unavailable("条件单接管中，禁止继续报单"));
            }
            Ok(())
        };
        let mut b = writer.book();
        check(&b)?;
        let reduction = (order.offset != "open")
            .then(|| (symbol.to_owned(), !order.buy))
            .filter(|key| b.allocations.contains_key(key));
        if let Some(key) = &reduction {
            let Source::Execution(run) = source else {
                return Err(Error::unavailable(
                    "该方向已有条件单保护，请先确认保护组归属",
                ));
            };
            if !b.allocations[key].credited.contains_key(run) {
                let side = b.authorize_reduction(&self.ledger.lock(), key, run)?;
                b = writer.commit_changes(b, vec![], [(key.clone(), side)].into())?;
                check(&b)?;
            }
        }
        if let Some(key) = attached {
            let mut g = b
                .groups
                .get(key)
                .cloned()
                .ok_or_else(|| Error::unavailable("主单保护已失效"))?;
            g.parent = id.into();
            g.log(self.clock.ms(), format!("主单发送授权 {id}"));
            b = writer.commit(b, g)?;
            // 授权落库期间其他组可能触发。最后一次检查与账本登记仍不可分割。
            check(&b)?;
        }
        // 触发决策和本地发送登记互斥。登记后释放锁，柜台调用及回报不持锁。
        register(reduction.as_ref().map(|key| (&*b, key)))
    }
    pub(super) fn parent_receipt(&self, id: &str, result: &SendResult) -> Result<()> {
        let saved = self.update_group(id, |g| {
            match result {
                Ok(order) => {
                    g.parent = order.clone();
                    g.log(self.clock.ms(), format!("主单回执 {order}"))
                }
                Err((SendFailure::Unknown, e)) => {
                    g.unknown_send = true;
                    g.log(
                        self.clock.ms(),
                        format!("主单结果未知，禁止重发 · {}", e.message),
                    );
                }
                Err((_, e)) => {
                    // 账本已确认未发送或明确拒绝，没有待查主单。
                    g.entry_done = true;
                    g.finish(self.clock.ms(), State::Invalidated, &e.message);
                }
            }
            Ok(())
        });
        self.conditional.book.lock().unwrap().sending.remove(id);
        self.conditional.wake.notify_one();
        saved
    }
}

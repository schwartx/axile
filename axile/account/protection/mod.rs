//! 账户持有保护份额和已提交意图。主单、减仓和清仓共用一份成交归属。
mod allocation;
mod facts;
mod group;
mod intents;
use super::conditional::{Basis, ExitIntent, Kind, Plan, State, EPS};
use super::execution::pricing::CloseRules;
use super::{pb, price::PriceData, Account, AccountEvent, Error, Result, Topic};
use axile_accounting::resident::Resident;
use axile_storage::conditional as store;
use group::Group;

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard,
    },
};
use tokio::sync::Notify;

use super::plugins::Permit;

const RETRY_MS: i64 = 5_000;

pub(super) enum Protection<'a> {
    Entry(&'a str, &'a axile_accounting::engine::Submission),
    Position(bool, f64, f64),
}

#[derive(Default)]
pub(super) struct Book {
    groups: BTreeMap<String, Group>,
    running: HashMap<String, String>,
    sending: HashSet<String>,
    prices: HashMap<String, VecDeque<facts::Observation>>,
    price_generation: u64,
    // 与账户回报共用游标。主单仍在成交时，只在账本发生变化后重算保护价。
    observed: Option<(u64, u64, bool)>,
    unsaved: Vec<Group>,
    // 当前连接还未核清的合约。查询失败可重试，不写进保护组的永久阻断原因。
    recovering: BTreeMap<String, std::result::Result<(u8, bool), String>>,
    waits: HashMap<String, (i64, String)>,
    status: String,
    revision: u64,
    updated: i64,
    reason: String,
}

impl Book {
    fn begin_recovery(&mut self) {
        self.recovering = self
            .groups
            .values()
            .map(|g| (g.symbol.clone(), Err("等待核对关联委托和成交".into())))
            .collect();
    }

    fn load(path: &str, id: i64, recover: bool) -> Result<Self> {
        let groups = store::load_active(path, id, recover)?;
        let mut b = Self {
            status: if recover { "recovering" } else { "offline" }.into(),
            ..Default::default()
        };
        for store::Active {
            record,
            staged,
            legacy_state,
            exits,
        } in groups
        {
            let decode = |data: &str| -> Result<Group> {
                let g: Group = serde_json::from_str(data).map_err(|e| {
                    Error::unavailable(format!("保护组 {} 无法读取 · {e}", record.id))
                })?;
                if g.id != record.id
                    || g.revision != record.revision
                    || g.execution != record.execution
                    || g.symbol != record.symbol
                {
                    return Err(Error::unavailable(format!(
                        "保护组 {} 与存储记录不一致",
                        record.id
                    )));
                }
                Ok(g)
            };
            let mut g = decode(&record.document)?;
            if recover {
                let mut next = g.clone();
                next.restore_intent()?;
                if let Some(doc) = staged.as_deref() {
                    let mut pending = decode(doc)?;
                    pending.restore_intent()?;
                    next.check_successor(&pending)?;
                    next = pending;
                }
                // 旧版可能为另一笔委托登记了撤单等待，只有本组主单影响本组份额。
                next.uncertain_cancel = next
                    .uncertain_cancel
                    .filter(|id| id == &next.parent && !next.entry_done);
                let blocked = exits
                    .last()
                    .filter(|r| r["state"] == "blocked")
                    .and_then(|r| r["created_ms"].as_i64());
                next.restore_exits(exits, legacy_state.as_deref())?;
                if !next.entry_done && next.parent.is_empty() {
                    next.restore_receipt(path, id)?;
                }
                if let Some(at) = blocked {
                    b.waits
                        .insert(g.id.clone(), (at + RETRY_MS, "等待重试退出".into()));
                }
                if next != g || staged.is_some() {
                    b.unsaved.push(next);
                }
            } else {
                g.restore_intent()?;
            }
            b.updated = b.updated.max(g.events.last().map_or(0, |e| e.at));
            b.groups.insert(g.id.clone(), g);
        }
        Ok(b)
    }
    // 摘要、订阅详情和插件查询共享同一份解释，不把瞬时行情和等待原因写进交易状态。
    fn status(&self, g: &Group, warning: Option<String>) -> (&'static str, String) {
        let recovery = self.recovering.get(&g.symbol);
        let state = if g.blocked() || recovery.is_some() {
            "blocked"
        } else if !g.reserved.is_empty() {
            "exiting"
        } else if g.rules.intent.is_some() {
            "triggered"
        } else if g.opened <= EPS {
            "pending"
        } else {
            "active"
        };
        let reason = (!g.reason.is_empty())
            .then_some(g.reason.as_str())
            .or_else(|| recovery.and_then(|s| s.as_ref().err()).map(String::as_str))
            .or_else(|| g.pending_reason())
            .or_else(|| self.waits.get(&g.id).map(|(_, reason)| reason.as_str()))
            .or(warning.as_deref())
            .unwrap_or_default()
            .to_owned();
        (state, reason)
    }

    // 只有详情需要数量和逐笔。执行进度由实际未核销份额和已平量决定。
    fn document(
        g: &Group,
        latest: Option<f64>,
        (state, reason): (&str, String),
    ) -> Result<serde_json::Value> {
        let mut doc = serde_json::to_value(g)?;
        doc["winner"] = g.rules.winner().into();
        doc["state"] = state.into();
        doc["reason"] = reason.into();
        doc["source"] = g.execution.as_str().into();
        doc["remaining"] = g.remaining().into();
        doc["pending"] = g.pending().into();
        doc["latest"] = latest.into();
        if let Some(i) = g
            .rules
            .winner()
            .filter(|&i| g.rules.orders[i].state == State::Triggered)
        {
            if g.closed > EPS {
                doc["orders"][i]["state"] = "partial".into();
            } else if !g.reserved.is_empty() {
                doc["orders"][i]["state"] = "executing".into();
            }
        }
        Ok(doc)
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
            let (latest, warning) = prices(g);
            let (state, reason) = self.status(g, warning);
            if !reason.is_empty() && s.state == "running" {
                s.state = "degraded".into();
                s.reason.clone_from(&reason);
            }
            for o in g.rules.orders.iter().filter(|o| o.state.active()) {
                s.active += 1;
                if state == "blocked" || o.state == State::Blocked {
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
                    State::Triggered if state == "exiting" => s.executing += 1,
                    _ => s.triggered += 1,
                }
            }
            if detail {
                let mut row: pb::ConditionalGroup =
                    serde_json::from_value(Self::document(g, latest, (state, reason))?)?;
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
        self.account.protection.book.lock().unwrap()
    }

    fn commit_changes(&self, b: Locked<'a>, mut groups: Vec<Group>) -> Result<Locked<'a>> {
        groups.retain(|g| b.groups.get(&g.id) != Some(g));
        if groups.is_empty() {
            return Ok(b);
        }
        if groups
            .iter()
            .any(|g| b.unsaved.iter().any(|pending| pending.id == g.id))
        {
            return Err(Error::unavailable("触发记录等待落库，暂停变更"));
        }
        self.write_groups(b, Some(groups))
    }

    fn flush_decisions(&self, mut b: Locked<'a>) -> Result<Locked<'a>> {
        while !b.unsaved.is_empty() {
            b = self.write_groups(b, None)?;
        }
        Ok(b)
    }

    // 普通变更由调用方传入。写库期间保留待提交决策，防止同组变更越过触发。
    fn write_groups(&self, mut b: Locked<'a>, updates: Option<Vec<Group>>) -> Result<Locked<'a>> {
        let a = self.account;
        let groups = updates.as_deref().unwrap_or(&b.unsaved);
        let mut rows = Vec::with_capacity(groups.len());
        for g in groups {
            rows.push(store::Record {
                id: g.id.clone(),
                revision: g.revision + 1,
                active: g.active(),
                symbol: g.symbol.clone(),
                execution: g.execution.clone(),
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
        let committed = store::commit(&a.path, a.account_id, &rows);
        let mut b = self.book();
        for row in &rows {
            if b.prices.get(&row.id).is_some_and(VecDeque::is_empty) {
                b.prices.remove(&row.id);
            }
        }
        if let Err(e) = committed {
            if updates.is_none() {
                let staged = b
                    .unsaved
                    .iter()
                    .filter(|g| g.active())
                    .map(|g| Ok((g.id.clone(), g.revision, serde_json::to_string(g)?)))
                    .collect::<Result<Vec<_>>>()?;
                drop(b);
                let _ = store::stage(&a.path, a.account_id, &staged);
            }
            return Err(e.into());
        }
        // 只取走已提交的前缀。后到的决定保持原顺序，下一批再提交。
        let groups = updates.unwrap_or_else(|| b.unsaved.drain(..rows.len()).collect());
        let mut added = false;
        let mut retired = false;
        for (mut g, row) in groups.into_iter().zip(rows) {
            g.revision = row.revision;
            if row.active {
                if g.blocked()
                    || !g.clear_id.is_empty()
                    || (g.entry_done && g.rules.intent.is_none())
                {
                    b.waits.remove(&g.id);
                }
                // 主单和每一笔退出共用回执屏障。同步推送先入账，回执交接后再核对。
                if !g.entry_done && !b.groups.contains_key(&g.id) {
                    b.sending.insert(g.id.clone());
                }
                added |= b.groups.insert(row.id, g).is_none();
            } else {
                b.groups.remove(&g.id);
                b.prices.remove(&g.id);
                retired = true;
                b.waits.remove(&g.id);
            }
        }
        if retired {
            let b = &mut *b;
            b.recovering
                .retain(|s, _| b.groups.values().any(|g| g.symbol == *s));
        }
        if added || retired {
            a.protection
                .active
                .store(!b.groups.is_empty(), Ordering::Release);
            a.emit(AccountEvent::PluginRefresh);
        }
        b.changed(a);
        Ok(b)
    }
}

pub fn offline(path: &str, id: i64, detail: bool) -> Result<pb::AccountUpdate> {
    let book = Book::load(path, id, false)?;
    let mut view = pb::AccountUpdate {
        account_id: id,
        reset: true,
        ..Default::default()
    };
    book.view(&mut view, detail, |_| (None, None))?;
    Ok(view)
}

pub struct Protections {
    pub(super) book: Mutex<Book>,
    writer: Mutex<()>,
    active: AtomicBool,
    pub(super) wake: std::sync::Arc<Notify>,
}
impl Protections {
    pub(super) fn load(path: &str, id: i64) -> Result<Self> {
        let mut book = Book::load(path, id, true)?;
        let runs = book
            .groups
            .values()
            .chain(&book.unsaved)
            .filter(|g| !g.clear_id.is_empty())
            .map(|g| g.clear_id.as_str())
            .collect();
        let fills = store::closing_fills(path, id, &runs)?;
        for g in book
            .groups
            .values_mut()
            .chain(&mut book.unsaved)
            .filter(|g| !g.clear_id.is_empty())
        {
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

impl Group {
    // 上次进程可能在账户登记之后、保护组确认之前停止。只允许接续这一笔。
    fn restore_exits(&mut self, rows: Vec<serde_json::Value>, legacy: Option<&str>) -> Result<()> {
        let conflict =
            |key: &str| Error::unavailable(format!("保护组 {} 的退出委托 {key} 无法核清", self.id));
        let count = rows.len() as u64;
        if count < self.exit_seq
            || count - self.exit_seq > 1
            || (legacy.is_some_and(|s| s != "pending") && rows.is_empty())
            || (count > 0 && !self.entry_done)
        {
            return Err(conflict("序号或历史状态"));
        }
        let mut reserved: HashSet<_> = self.reserved.keys().map(String::as_str).collect();
        for (i, r) in rows.iter().enumerate() {
            let key = r["id"].as_str().unwrap_or_default();
            let intent = self.rules.intent.as_ref().ok_or_else(|| conflict(key))?;
            let request = &r["request"];
            if key != format!("{}:{}", intent.rule_id, i + 1)
                || r["symbol"] != self.symbol
                || request["conditional_group"] != self.id
                || request
                    .get("conditional_intent")
                    .is_some_and(|v| *v != intent.id)
                || request["side"] != if self.long { "sell_close" } else { "buy_close" }
                || !matches!(
                    r["state"].as_str(),
                    Some("sending" | "unknown" | "working" | "terminal" | "rejected" | "blocked")
                )
            {
                return Err(conflict(key));
            }
            if (i as u64) < self.exit_seq {
                let id = r["order_id"].as_str().unwrap_or_default();
                if reserved.remove(id) {
                    let share = &self.reserved[id];
                    if id.is_empty()
                        || r["offset"] != share.offset
                        || r["quantity"]
                            .as_f64()
                            .is_none_or(|qty| qty + EPS < share.quantity)
                        || matches!(r["state"].as_str(), Some("blocked" | "rejected"))
                    {
                        return Err(conflict(key));
                    }
                } else if matches!(r["state"].as_str(), Some("sending" | "unknown"))
                    && self.reason.is_empty()
                {
                    return Err(conflict(key));
                }
            }
        }
        if let Some(id) = reserved.into_iter().next() {
            return Err(conflict(id));
        }
        if count > self.exit_seq {
            self.apply_receipt(rows.into_iter().last().unwrap())?;
        }
        Ok(())
    }

    // 委托号、拒单和发送结果只读账户记录。每次最多一笔回执尚未计入份额。
    fn restore_receipt(&mut self, path: &str, account: i64) -> Result<bool> {
        let entry = !self.entry_done && self.parent.is_empty();
        let (owner, key) = if entry {
            (self.execution.clone(), self.entry_key.clone())
        } else if let Some(key) = self.exit_key() {
            (format!("exit:{}", self.id), key)
        } else {
            return Ok(false);
        };
        let Some(row) = axile_storage::resident::order(path, account, &owner, &key)? else {
            if entry && !key.is_empty() {
                return Err(Error::unavailable("缺少主单发送依据"));
            }
            return Ok(false);
        };
        self.apply_receipt(row)?;
        Ok(true)
    }

    fn apply_receipt(&mut self, row: serde_json::Value) -> Result<()> {
        let now = row["created_ms"]
            .as_i64()
            .ok_or_else(|| Error::invalid("缺少委托时间"))?;
        let rejected = row["state"] == "rejected";
        let why = row["reason"].as_str().unwrap_or_default();
        self.awaiting_fills |= row["state"] == "unknown" || row["state"] == "sending";
        if !self.entry_done && self.parent.is_empty() {
            if rejected {
                self.entry_done = true;
                self.finish(now, State::Invalidated, why);
            } else {
                self.parent = row["order_id"].as_str().unwrap_or_default().to_owned();
                self.log(now, format!("主单回执 {}", self.parent));
            }
        } else {
            self.exit_seq += 1;
            if rejected {
                self.exit_issue = Some(format!("退出未成功，保留剩余风险 · {why}"));
            } else if row["state"] == "blocked" {
                self.log(now, why);
            } else {
                let Some(id) = row["order_id"].as_str().filter(|s| !s.is_empty()) else {
                    self.block(now, "退出委托回执未知，禁止重发");
                    return Ok(());
                };
                if self.split && row["offset"].as_str().is_none_or(str::is_empty) {
                    return Err(Error::unavailable("退出今昨仓未核清"));
                }
                self.reserved
                    .insert(id.to_owned(), serde_json::from_value(row)?);
            }
        }
        Ok(())
    }
}

impl Account {
    fn protection_writer(&self) -> Writer<'_> {
        Writer {
            account: self,
            _serial: self.protection.writer.lock().unwrap(),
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
        drop(writer.commit_changes(b, changes)?);
        self.wake_conditional();
        Ok(())
    }
    // 只在有读者时读取订阅缓存。在取得保护锁之前检查连接，不能持锁调用柜台。
    fn protection_prices(&self) -> impl Fn(&Group) -> (Option<f64>, Option<String>) + '_ {
        let now = self.clock.time_us();
        let broker = self
            .protection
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
            let warning = g.reserved.iter().find_map(|(id, share)| {
                let seconds = (now / 1000 - share.created_ms) / 1000;
                (seconds >= 30).then(|| format!("退出委托 {id} 已等待 {seconds} 秒，仍在核对"))
            });
            match price() {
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
        self.protection
            .book
            .lock()
            .unwrap()
            .view(frame, detail, prices)
    }

    pub fn conditional_detail(&self, id: &str) -> Result<Option<serde_json::Value>> {
        {
            let prices = self.protection_prices();
            let b = self.protection.book.lock().unwrap();
            if let Some(g) = b.groups.get(id) {
                let (latest, warning) = prices(g);
                let mut doc = Book::document(g, latest, b.status(g, warning))?;
                let count = g.exit_seq;
                drop(b);
                doc["exits"] =
                    serde_json::from_str(&store::exits(&self.path, self.account_id, id, count)?)?;
                return Ok(Some(doc));
            }
        }
        store::archived(&self.path, self.account_id, id)?
            .as_deref()
            .map(|s| serde_json::from_str(s).map_err(Into::into))
            .transpose()
    }
    fn update_group(
        &self,
        id: &str,
        f: impl FnOnce(&Book, &mut Group) -> Result<()>,
    ) -> Result<()> {
        let writer = self.protection_writer();
        let b = writer.book();
        let mut g = b
            .groups
            .get(id)
            .cloned()
            .ok_or_else(|| Error::missing("条件单组不存在或已结束"))?;
        f(&b, &mut g)?;
        writer.commit_changes(b, vec![g]).map(drop)
    }
    pub(super) fn protect(
        &self,
        owner: &str,
        permit: &Permit,
        symbol: &str,
        (plan, rules): (Plan, CloseRules),
        source: Protection<'_>,
    ) -> Result<String> {
        let mut group = plan.prepare(self, owner, symbol, rules.tick, rules, source)?;
        let id = group.id.clone();
        let algorithms = super::execution::native::Plans::default();
        let model = self.broker()?.state()?.parameter_model;
        for rule in group
            .rules
            .orders
            .iter()
            .filter(|o| o.kind != Kind::CancelEntry)
        {
            super::execution::reduction::prepare(
                self,
                &algorithms,
                &group.symbol,
                rule.config(),
                &model,
            )?;
        }
        let writer = self.protection_writer();
        let (b, ledger) = writer.current(writer.book())?;
        permit.check(&group.symbol, false)?;
        b.assign(&ledger, self.clock.shanghai(), &mut group)?;
        drop(ledger);
        drop(writer.commit_changes(b, vec![group])?);
        self.wake_conditional();
        Ok(id)
    }

    pub(super) fn cancel_protection(&self, owner: &str, permit: &Permit, id: &str) -> Result<()> {
        self.current()?;
        self.update_group(id, |b, g| {
            permit.check(&g.symbol, false)?;
            let now = self.clock.ms();
            if b.prices.contains_key(&g.id) || g.deadline().is_some_and(|t| t <= now) {
                return Err(Error::unavailable("保护决策尚未核清"));
            }
            if g.execution != owner || b.recovering.contains_key(&g.symbol) || !g.releasable() {
                return Err(Error::invalid("仅来源实例可撤销未触发且主单已核清的保护"));
            }
            g.finish(now, State::Cancelled, "来源实例撤销保护");
            Ok(())
        })?;
        self.wake_conditional();
        Ok(())
    }
    pub(super) fn authorize_strategy_order(
        &self,
        permit: &Permit,
        symbol: &str,
        attached: Option<&str>,
        order: &axile_accounting::engine::Submission,
        begin: impl FnOnce(&mut Resident) -> Result<()>,
    ) -> Result<()> {
        let writer = self.protection_writer();
        permit.check(symbol, false)?;
        let b = writer.book();
        if b.recovering.contains_key(symbol) {
            return Err(Error::unavailable("保护份额尚未恢复"));
        }
        if let Some(id) = attached {
            if !b.sending.contains(id)
                || b.groups.get(id).is_none_or(|g| {
                    g.rules.intent.is_some()
                        || g.rules.cancel.is_some()
                        || g.deadline().is_some_and(|t| t <= self.clock.ms())
                })
            {
                return Err(Error::unavailable("主单保护已失效"));
            }
        }
        if order.offset == "open" || b.groups.is_empty() {
            return begin(&mut self.ledger.lock());
        }
        let (b, mut ledger) = writer.current(b)?;
        b.check_unprotected(&ledger, symbol, self.clock.shanghai(), order)?;
        begin(&mut ledger)
    }
    // 持有账户委托写锁时已无发送线程。遗留的交接只能按原请求号补读，不能再报单。
    pub(in crate::runtime) fn recover_protection_receipts(&self) -> Result<()> {
        let ids = self.protection.book.lock().unwrap().sending.clone();
        for id in ids {
            self.protection_receipt(&id, None)?;
        }
        Ok(())
    }
    pub(in crate::runtime) fn protection_receipt(
        &self,
        id: &str,
        row: Option<serde_json::Value>,
    ) -> Result<()> {
        let writer = self.protection_writer();
        let b = writer.book();
        if !b.sending.contains(id) {
            return Err(Error::unavailable("保护组没有待交接的回执"));
        }
        let mut g = b
            .groups
            .get(id)
            .cloned()
            .ok_or_else(|| Error::missing("保护组已失效"))?;
        drop(b);
        let retry = row.as_ref().is_some_and(|r| r["state"] == "blocked");
        if let Some(receipt) = row {
            g.apply_receipt(receipt)?;
        } else if !g.restore_receipt(&self.path, self.account_id)? {
            return Err(Error::unavailable("缺少账户委托回执，禁止重报"));
        }
        let mut b = writer.book();
        b.sending.remove(id);
        if retry {
            b.waits.insert(
                id.into(),
                (self.clock.ms() + RETRY_MS, "等待重试退出".into()),
            );
        }
        b.observed = None;
        b.unsaved.push(g);
        let saved = writer.current(b).map(drop);
        self.wake_conditional();
        saved
    }
}

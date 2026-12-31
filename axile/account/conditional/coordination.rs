//! 保护组决定何时退出。账户按委托归属协调撤单，按合约串行核实平仓额度。
use super::*;

#[derive(Debug, PartialEq)]
pub(super) enum Action {
    Cancel(String),
    Wait(String),
    Exit,
}

#[derive(Default)]
pub(super) struct Coverage {
    assigned: f64,
    floor: f64,
    in_flight: f64,
}

impl Coverage {
    fn include(&mut self, g: &Group) {
        self.assigned += g.opened - g.closed;
        self.floor = self.floor.max(g.floor);
        self.in_flight += g.pending;
    }

    pub fn shortfall(&self, held: f64) -> Option<String> {
        if held + EPS >= self.assigned + self.floor {
            return None;
        }
        Some(format!(
            "同向持仓 {held}，保护量 {}，保护缺口 {}，保留底仓 {}，请核对减仓归属",
            self.assigned,
            (self.assigned - held).max(0.),
            self.floor
        ))
    }

    pub fn capacity(&self, g: &Group, held: f64, free: f64) -> Result<f64> {
        if let Some(reason) = self.shortfall(held) {
            return Err(Error::unavailable(reason));
        }
        // free 已扣柜台冻结。在途平仓由 route 串行，不能再扣一次冻结量。
        let qty = (g.remaining - g.pending).min(free);
        if qty <= EPS {
            return Err(Error::unavailable("本组无剩余可平量"));
        }
        Ok(qty)
    }
}

impl Book {
    // 主单回执可能早于下一轮保护任务。分配时使用与持仓同一份账本中的逐笔成交，
    // 避免把上一组刚成交的部分重复记作底仓，或再次分给新组。
    pub(super) fn allocation(
        &self,
        account: &Account,
        symbol: &str,
        long: bool,
    ) -> Result<(f64, f64, f64)> {
        let ledger = account.ledger.lock();
        let (_, l, s, fl, fs) = ledger.position_quantities(symbol)?;
        let (held, free) = if long { (l, fl) } else { (s, fs) };
        let mut assigned = 0.;
        let mut floor: f64 = 0.;
        for prior in self
            .groups
            .values()
            .filter(|s| s.symbol == symbol && s.long == long)
        {
            let mut g = prior.clone();
            if !g.entry_done && !g.parent.is_empty() {
                g.reconcile(&ledger, account.clock.ms());
            }
            if g.blocked()
                || g.taken()
                || self.sending.contains(&g.id)
                || g.bound_key != account.key
            {
                return Err(Error::unavailable(
                    "同向保护正在退出或持仓未核清，暂不可分配",
                ));
            }
            assigned += g.opened - g.closed;
            floor = floor.max(g.floor);
        }
        if floor + assigned > held + EPS {
            return Err(Error::unavailable("保护组与持仓尚未核清"));
        }
        Ok((held, free, assigned))
    }
    pub(super) fn coverage(&self, g: &Group) -> Coverage {
        let mut c = Coverage::default();
        for s in self
            .groups
            .values()
            .filter(|s| s.symbol == g.symbol && s.long == g.long)
        {
            c.include(s);
        }
        c
    }

    // 只有柜台分方向、主单已核对、双方限价不会相交时，才允许另一组未触发的开仓继续挂单。
    pub(super) fn independent(
        &self,
        g: &Group,
        row: &axile_accounting::activity::OrderRow,
        price: f64,
        split: bool,
    ) -> bool {
        use axile_accounting::activity::{BUY, LIMIT_ORDER, SELL};
        let info = &row.info;
        if !split
            || info.order_type != LIMIT_ORDER
            || !model::aligned(info.price, g.tick)
            || !model::aligned(price, g.tick)
        {
            return false;
        }
        let passive = if g.long {
            info.direction == BUY && info.price < price - EPS
        } else {
            info.direction == SELL && info.price > price + EPS
        };
        passive
            && self.groups.values().any(|s| {
                s.id != g.id
                    && s.symbol == g.symbol
                    && s.long == g.long
                    && s.parent == row.key.1
                    && s.bound_key == g.bound_key
                    && !s.entry_done
                    && !s.blocked()
                    && !s.taken()
                    && !self.sending.contains(&s.id)
                    && (row.filled - s.opened).abs() <= EPS
            })
    }

    pub(super) fn route<'a>(
        &self,
        g: &Group,
        mut pending: impl Iterator<Item = (&'a str, Option<&'a str>)>,
        current: Option<&str>,
        independent: &[&str],
    ) -> Action {
        // 撤本组主单不会多占可平量。不能先等待另一组退出或撤单。
        if !g.entry_done {
            return if pending.any(|(id, _)| id == g.parent) {
                Action::Cancel(g.parent.clone())
            } else {
                Action::Wait(format!("等待主单 {} 终态及逐笔成交", g.parent))
            };
        }
        for other in self.groups.values().filter(|s| s.symbol == g.symbol) {
            if let Some(e) = other.exits.iter().find(|e| !e.terminal) {
                return Action::Wait(format!(
                    "等待组 {} 的退出委托 {} 核清，在途 {}",
                    other.id,
                    e.order_id.as_ref().unwrap_or(&e.id),
                    other.pending
                ));
            }
        }
        if let Some((id, owner)) = pending.find(|(id, _)| !independent.contains(id)) {
            if let Some(other) = self.groups.values().find(|s| {
                s.symbol == g.symbol
                    && (s.parent == id
                        || s.exits.iter().any(|e| e.order_id.as_deref() == Some(id))
                        || (s.id != g.id && s.cancel_sent.contains(id)))
            }) {
                return Action::Wait(format!(
                    "等待组 {} 的冲突委托 {id} 核清，待平 {}",
                    other.id, g.remaining
                ));
            }
            if owner.is_some() && (owner == current || owner == Some(&g.execution)) {
                return Action::Cancel(id.into());
            }
            return Action::Wait(format!(
                "外部委托 {id} 归属未核清，禁止跨组撤平，待平 {}",
                g.remaining
            ));
        }
        // 柜台已移出在途列表，但上一组可能还未拿到撤单终态和撤中成交。
        if let Some(other) = self.groups.values().find(|s| {
            s.symbol == g.symbol
                && s.id != g.id
                && ((!s.entry_done && !independent.contains(&s.parent.as_str()))
                    || s.uncertain_cancel.is_some()
                    || s.unknown_send
                    || s.awaiting_fills)
        }) {
            return Action::Wait(format!(
                "等待组 {} 核对委托及成交，待平 {}",
                other.id, g.remaining
            ));
        }
        Action::Exit
    }
}

// 组合在调仓前分配保护。相同方向的多组共享底仓，逐笔减仓只抵扣一次。
// 不用持仓差推断成交，其他来源的减仓仍按缺口处理。
fn reconcile_floor(
    groups: &[&Group],
    held: f64,
    now: i64,
    closed: impl Fn(&str) -> f64,
) -> Vec<Group> {
    let mut coverage = Coverage::default();
    let mut reductions = HashMap::new();
    for g in groups {
        coverage.include(g);
        if let Some(credited) = g.floor_reduced.filter(|_| g.floor > EPS) {
            reductions
                .entry(&g.execution)
                .or_insert_with(|| (closed(&g.execution) - credited).max(0.));
        }
    }
    let reduction: f64 = reductions.values().sum();
    coverage.floor = (coverage.floor - reduction).max(0.);
    let shortage = coverage.shortfall(held + coverage.in_flight);
    if reduction <= EPS && shortage.is_none() {
        return Vec::new();
    }
    let mut changes = Vec::new();
    for g in groups {
        let mut row = (*g).clone();
        if reduction > EPS && row.floor > EPS {
            row.floor = (row.floor - reduction).max(0.);
            if let Some(credited) = &mut row.floor_reduced {
                *credited += reductions.get(&row.execution).copied().unwrap_or_default();
            }
            row.log(now, format!("核实本轮减仓后保留底仓 {}", row.floor));
            row.shortfall = None;
        }
        if let Some(reason) = &shortage {
            if row.shortfall.as_ref() != Some(reason) {
                row.shortfall = Some(reason.clone());
                row.log(now, reason);
            }
        }
        if &row != *g {
            changes.push(row);
        }
    }
    changes
}

impl Account {
    pub(super) fn check_coverage(&self, now: i64) -> Result<()> {
        let mut b = self.conditional.book.lock().unwrap();
        let mut sides = HashMap::new();
        for group in b.groups.values().filter(|g| !g.imported) {
            sides
                .entry((&group.symbol, group.long))
                .or_insert_with(Vec::new)
                .push(group);
        }
        let mut changes = vec![];
        {
            let ledger = self.ledger.lock();
            for ((symbol, long), groups) in sides {
                if groups.iter().any(|g| !g.clear_id.is_empty()) {
                    continue;
                }
                let Ok((_, l, s, ..)) = ledger.position_quantities(symbol) else {
                    continue;
                };
                let held = if long { l } else { s };
                changes.extend(reconcile_floor(&groups, held, now, |run| {
                    ledger.execution_closed(run, symbol, long)
                }));
            }
        }
        if !changes.is_empty() {
            b.commit_groups(self, changes)?;
        }
        Ok(())
    }
}

// 证券解冻按每笔归属成交计算，跨周末和节假日只累计交易日。
impl Group {
    pub(super) fn sellable(&self, now: crate::runtime::clock::Local) -> Result<f64> {
        let wait = self
            .lots
            .as_ref()
            .ok_or_else(|| Error::unavailable("缺少退出交易规则"))?
            .trade_n;
        if wait == 0 || self.parent.is_empty() {
            return Ok(self.opened - self.closed);
        }
        let mut unlocked = 0.;
        for fill in self.fills.iter().filter(|f| f.opening) {
            let ms = model::fill_ms(&fill.time)
                .ok_or_else(|| Error::unavailable("买入成交日期未核清"))?;
            let mut date = crate::runtime::clock::local(ms * 1000).date_naive();
            for _ in 0..wait {
                date = axile_accounting::calendar::next_trading_day(date)
                    .ok_or_else(|| Error::unavailable("可卖日期超出交易日历"))?;
            }
            if date <= now.date_naive() {
                unlocked += fill.quantity;
            }
        }
        Ok((unlocked - self.closed).max(0.))
    }

    // 旧仓分配时记下今仓份额。跨交易日后它和此前的成交一起转为昨仓。
    pub(super) fn buckets(&self, day: &str) -> Result<(f64, f64)> {
        let mut today = if self.parent.is_empty() {
            let (date, n) = self
                .assigned_today
                .as_ref()
                .ok_or_else(|| Error::unavailable("旧保护未记录今昨仓归属"))?;
            if date == day {
                *n
            } else {
                0.
            }
        } else {
            0.
        };
        for f in &self.fills {
            if f.opening {
                let trade_day = f.trade_id.split('/').next().unwrap_or_default();
                let date = if trade_day.is_empty() {
                    let ms = model::fill_ms(&f.time)
                        .ok_or_else(|| Error::unavailable("成交交易日未核清"))?;
                    crate::runtime::schedule::trading_day(crate::runtime::clock::local(ms * 1000))?
                } else {
                    trade_day.replace('-', "")
                };
                if date == day {
                    today += f.quantity;
                }
            } else {
                let exit = self
                    .exits
                    .iter()
                    .find(|i| i.order_id.as_ref() == Some(&f.order_id))
                    .ok_or_else(|| Error::unavailable("退出归属未核清"))?;
                if exit.offset.is_empty() {
                    return Err(Error::unavailable("退出今昨仓未核清"));
                }
                if exit.offset == "close_today"
                    && crate::runtime::schedule::trading_day(crate::runtime::clock::local(
                        exit.created_ms * 1000,
                    ))? == day
                {
                    today -= f.quantity;
                }
            }
        }
        let yesterday = self.opened - self.closed - today;
        if today < 0. || yesterday < 0. {
            return Err(Error::unavailable("今昨仓归属异常"));
        }
        Ok((today, yesterday))
    }
}

impl Book {
    pub(super) fn allocate_split(&self, a: &Account, g: &Group) -> Result<(String, f64)> {
        let day = crate::runtime::schedule::trading_day(a.clock.shanghai())?;
        let book = a.ledger.lock();
        let (mut today, mut yesterday) = book
            .account
            .futures(&g.symbol, Some(g.long))
            .and_then(|p| p.available_split(g.long))
            .map_err(Error::unavailable)?;
        for prior in self
            .groups
            .values()
            .filter(|p| p.symbol == g.symbol && p.long == g.long)
        {
            let mut row = prior.clone();
            row.reconcile(&book, a.clock.ms());
            let (td, yd) = row.buckets(&day)?;
            today -= td;
            yesterday -= yd;
        }
        if today < 0. || yesterday < 0. || today + yesterday < g.opened {
            return Err(Error::invalid("无法确定可分配今昨仓"));
        }
        Ok((day, (g.opened - yesterday).max(0.)))
    }
}

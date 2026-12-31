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
    clearing: bool,
    in_flight: f64,
}

impl Coverage {
    fn include(&mut self, g: &Group) {
        self.assigned += g.opened - g.closed;
        self.floor = self.floor.max(g.floor);
        self.clearing |= !g.clear_id.is_empty();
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

    pub(super) fn route<'a>(
        &self,
        g: &Group,
        mut pending: impl Iterator<Item = (&'a str, Option<&'a str>)>,
        current: Option<&str>,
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
        if let Some((id, owner)) = pending.next() {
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
                && (!s.entry_done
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

impl Account {
    pub(super) fn check_coverage(&self, now: i64) -> Result<()> {
        let mut b = self.conditional.book.lock().unwrap();
        let mut totals = HashMap::new();
        for g in b.groups.values() {
            totals
                .entry((&g.symbol, g.long))
                .or_insert_with(Coverage::default)
                .include(g);
        }
        let mut shortages = HashMap::new();
        {
            let ledger = self.ledger.lock();
            for ((symbol, long), c) in totals {
                if c.clearing {
                    continue;
                }
                let Ok((_, l, s, ..)) = ledger.position_quantities(symbol) else {
                    continue;
                };
                let held = if long { l } else { s };
                // 持仓可能先于另一组逐笔更新。只锁定在途退出也无法解释的缺口。
                if held + c.in_flight + EPS < c.assigned + c.floor {
                    if let Some(reason) = c.shortfall(held) {
                        shortages.insert((symbol, long), reason);
                    }
                }
            }
        }
        let mut changes = vec![];
        if shortages.is_empty() {
            return Ok(());
        }
        for g in b.groups.values() {
            if let Some(reason) = shortages.get(&(&g.symbol, g.long)) {
                if g.shortfall.as_ref() == Some(reason) {
                    continue;
                }
                let mut row = g.clone();
                row.shortfall = Some(reason.clone());
                row.log(now, reason);
                changes.push(row);
            }
        }
        if !changes.is_empty() {
            b.commit_groups(self, changes)?;
        }
        Ok(())
    }
}

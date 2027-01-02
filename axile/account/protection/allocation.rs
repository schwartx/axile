//! 保护组只分配和核销自己的持仓份额。
use super::*;
use crate::runtime::clock::Local;

#[derive(Default)]
struct Coverage {
    assigned: f64,
    in_flight: f64,
}

impl Coverage {
    fn include(&mut self, g: &Group) {
        self.assigned += g.allocated();
        self.in_flight += g.pending();
    }

    fn shortfall(&self, held: f64) -> Option<String> {
        if held + EPS >= self.assigned {
            return None;
        }
        Some(format!(
            "同向持仓 {held}，保护量 {}，保护缺口 {}，请核对减仓归属",
            self.assigned,
            (self.assigned - held).max(0.),
        ))
    }

    // 同向的所有撤中成交先入账，再用同一份持仓和清仓成交核对归属。
    fn finish_clear(
        &self,
        groups: &[&Group],
        ledger: &Resident,
        held: Option<f64>,
        now: i64,
    ) -> Vec<Group> {
        let held = held.filter(|_| groups.iter().all(|g| g.settled() && !g.clear_id.is_empty()));
        let deficit = held.and_then(|n| self.shortfall(n));
        let isolated = groups.iter().filter(|g| g.allocated() > EPS).count() == 1;
        let mut updates = Vec::new();
        for &g in groups {
            let mut row = g.clone();
            if let (Some(qty), Some(reason)) = (held, &deficit) {
                if g.allocated() > EPS && g.shortfall.is_none() {
                    let attributed = isolated && row.credit_clear(ledger, qty, now);
                    if qty > EPS && !attributed {
                        row.shortfall = Some(reason.clone());
                        row.log(now, reason);
                    }
                }
            }
            row.confirm_clear(now, held);
            if row != *g {
                updates.push(row);
            }
        }
        updates
    }
}

pub(super) type Side = (String, bool);
impl Group {
    pub(super) fn side(&self) -> Side {
        (self.symbol.clone(), self.long)
    }

    pub(super) fn reduce_today(&mut self, day: String, quantity: f64) {
        let prior = self
            .reduced_today
            .as_ref()
            .filter(|(d, _)| *d == day)
            .map_or(0., |(_, n)| *n);
        self.reduced_today = Some((day, prior + quantity));
    }

    fn credit_clear(&mut self, ledger: &Resident, held: f64, now: i64) -> bool {
        let live = ledger.execution_closed(&self.clear_id, &self.symbol, self.long);
        let closed = self.restored_clear.unwrap_or(live);
        if live > EPS && (closed - live).abs() > EPS {
            return false;
        }
        if !closed.is_finite() || closed <= EPS || (self.allocated() - held - closed).abs() > EPS {
            return false;
        }
        // 唯一保护组独占同向持仓时，今昨剩余份额也必须与账本逐项相符。
        if self.split {
            let Ok((day, td, yd)) = split_position(
                ledger,
                &self.symbol,
                self.long,
                crate::runtime::clock::local(now * 1000),
            ) else {
                return false;
            };
            let Ok((today, yesterday)) = self.buckets(&day) else {
                return false;
            };
            if (td + yd - held).abs() > EPS || td > today + EPS || yd > yesterday + EPS {
                return false;
            }
            self.reduce_today(day, today - td);
        }
        self.cleared += closed;
        self.log(
            now,
            format!("清仓 {} 已平 {closed}，本组剩余 {held}", self.clear_id),
        );
        true
    }
}

// 账本已扣柜台冻结。按方向取同一时点的持仓与可平量。
fn position(ledger: &Resident, symbol: &str, long: bool) -> Option<(f64, f64)> {
    let (_, l, s, fl, fs) = ledger.reconciled_position(symbol)?;
    Some(if long { (l, fl) } else { (s, fs) })
}

fn split_position(
    ledger: &Resident,
    symbol: &str,
    long: bool,
    now: Local,
) -> Result<(String, f64, f64)> {
    let (td, yd) = ledger
        .account
        .futures(symbol, Some(long))
        .and_then(|p| p.available_split(long))
        .map_err(Error::unavailable)?;
    Ok((crate::runtime::schedule::trading_day(now)?, td, yd))
}

struct Available {
    free: f64,
    split: Option<(String, f64, f64)>,
}

impl Book {
    pub(super) fn assign(&self, ledger: &Resident, now: Local, g: &mut Group) -> Result<()> {
        if self.recovering.contains_key(&g.symbol) || self.groups.contains_key(&g.id) {
            return Err(Error::unavailable("同合约保护尚未核清或条件单编号已存在"));
        }
        // 新开仓只保护自身未来的成交，不占用已有仓位。
        if g.opened > EPS {
            let available = self.capacity(ledger, &g.side(), now, g.split, None)?;
            if g.opened > available.free + EPS {
                return Err(Error::invalid("数量超过尚未分配的可平量"));
            }
            if let Some((day, td, yd)) = available.split {
                let today = (g.opened - yd).max(0.);
                if today > td {
                    return Err(Error::invalid("未分配的今昨仓份额不足"));
                }
                g.assigned_today = Some((day, today));
            }
        }
        Ok(())
    }

    pub(super) fn check_unprotected(
        &self,
        ledger: &Resident,
        symbol: &str,
        now: Local,
        sub: &axile_accounting::engine::Submission,
    ) -> Result<()> {
        let Some(g) = self
            .groups
            .values()
            .find(|g| g.symbol == symbol && g.long != sub.buy)
        else {
            return Ok(());
        };
        let available = self.capacity(ledger, &g.side(), now, g.split, None)?;
        let free = match (available.split, sub.offset) {
            (None, _) => available.free,
            (Some((_, td, _)), "close_today") => td.min(available.free),
            (Some((_, _, yd)), "close_yesterday") => yd.min(available.free),
            _ => return Err(Error::unavailable("无法确认平今平昨份额")),
        };
        if sub.quantity > free + EPS {
            return Err(Error::unavailable("平仓数量超过未保护的可平量"));
        }
        Ok(())
    }

    // 分配保护和自主平仓只能使用未分配份额。退出时可用本组份额，仍受柜台冻结约束。
    fn capacity(
        &self,
        ledger: &Resident,
        (symbol, long): &Side,
        now: Local,
        split: bool,
        exit: Option<&str>,
    ) -> Result<Available> {
        let (held, mut free) = position(ledger, symbol, *long)
            .ok_or_else(|| Error::unavailable("保护组与持仓尚未核清"))?;
        let mut split = split
            .then(|| split_position(ledger, symbol, *long, now))
            .transpose()?;
        let mut coverage = Coverage::default();
        for g in self
            .groups
            .values()
            .filter(|g| &g.symbol == symbol && g.long == *long)
        {
            coverage.include(g);
            if exit.is_none()
                && (g.awaiting_fills || self.sending.contains(&g.id) || !g.reason.is_empty())
            {
                return Err(Error::unavailable("保护份额尚未核清"));
            }
            let own = exit == Some(g.id.as_str());
            if !own {
                free -= g.sellable(now)?;
            }
            if let Some((day, td, yd)) = &mut split {
                let (today, yesterday) = g.buckets(day)?;
                *td -= today;
                *yd -= yesterday;
            }
            // 柜台可平量已扣冻结，只扣除尚未挂出的份额。回报发生变化时等待核销。
            for (id, share) in &g.reserved {
                let key = (symbol.clone(), id.clone());
                if !ledger.session.present(&key).is_some_and(|row| {
                    !row.terminal() && row.aligned() && (row.frozen() - share.quantity).abs() <= EPS
                }) {
                    return Err(Error::unavailable("退出委托已变化，等待核对"));
                }
                if !own {
                    free += share.quantity;
                }
                if let Some((_, td, yd)) = &mut split {
                    if share.offset == "close_today" {
                        *td += share.quantity
                    } else {
                        *yd += share.quantity
                    }
                }
            }
        }
        if let Some(reason) = coverage.shortfall(held) {
            return Err(Error::unavailable(reason));
        }
        if split
            .as_ref()
            .is_some_and(|(_, td, yd)| *td < 0. || *yd < 0.)
        {
            return Err(Error::unavailable("今昨仓可平量与保护份额尚未核清"));
        }
        if exit.is_none() {
            free = free.min(held - coverage.assigned);
        }
        Ok(Available { free, split })
    }

    pub(super) fn exit_capacity(
        &self,
        ledger: &Resident,
        g: &Group,
        now: Local,
        today_first: Option<bool>,
    ) -> Result<(f64, axile_accounting::futures::CloseLeg)> {
        let capacity = self.capacity(ledger, &g.side(), now, today_first.is_some(), Some(&g.id))?;
        let (volume, offset) =
            if let (Some((day, ..)), Some(first)) = (&capacity.split, today_first) {
                axile_accounting::futures::close_legs(g.buckets(day)?, g.remaining(), first)
                    .into_iter()
                    .next()
                    .ok_or_else(|| Error::unavailable("没有可平数量"))?
            } else {
                (g.remaining(), "close")
            };
        if g.reserved.values().any(|s| s.offset != offset) {
            return Err(Error::unavailable("等待本组上一平仓腿核清"));
        }
        let pending = g.pending();
        let available = g.sellable(now)? - pending;
        if available <= EPS {
            return Err(Error::unavailable("本组买入股份尚未解冻，等待可卖日"));
        }
        let free = capacity.free.min(available);
        if (volume - pending).min(free) <= EPS {
            return Err(Error::unavailable("本组无剩余可平量"));
        }
        Ok((free, (volume - pending, offset)))
    }

    pub(super) fn check_coverage(
        &self,
        ledger: &Resident,
        now: i64,
        broker: &crate::runtime::broker::Broker,
    ) -> Vec<Group> {
        let mut sides = HashMap::<Side, (Coverage, Vec<&Group>)>::new();
        for g in self.groups.values() {
            let (coverage, groups) = sides.entry(g.side()).or_default();
            coverage.include(g);
            groups.push(g);
        }
        let mut updates = vec![];
        for (key, (coverage, groups)) in sides {
            let (symbol, long) = &key;
            // 同步成交可以先于回执和归属。等本次发送落账后再判定缺口。
            if self.recovering.contains_key(symbol)
                || ledger.awaiting_receipt(symbol)
                || groups.iter().any(|g| self.sending.contains(&g.id))
            {
                continue;
            }
            let clearing = groups.iter().any(|g| !g.clear_id.is_empty());
            let held = if clearing {
                broker
                    .settled_holdings(ledger, symbol)
                    .map(|(l, s)| if *long { l } else { s })
            } else {
                let Some((held, _)) = position(ledger, symbol, *long) else {
                    continue;
                };
                Some(held)
            };
            if clearing {
                updates.extend(coverage.finish_clear(&groups, ledger, held, now));
            } else if let Some(reason) =
                held.and_then(|n| coverage.shortfall(n + coverage.in_flight))
            {
                // 只记录已证实的缺口。后来加仓、其他批次减仓都不能证明旧缺口的归属。
                for g in groups.into_iter().filter(|g| g.shortfall.is_none()) {
                    let mut row = g.clone();
                    row.shortfall = Some(reason.clone());
                    row.log(now, &reason);
                    updates.push(row);
                }
            }
        }
        updates
    }
}

// 证券解冻按每笔归属成交计算，跨周末和节假日只累计交易日。
impl Group {
    fn sellable(&self, now: Local) -> Result<f64> {
        let wait = self.trade_n;
        if wait == 0 || self.parent.is_empty() {
            return Ok(self.allocated());
        }
        let mut unlocked = 0.;
        for fill in self.fills.iter().filter(|f| f.opening) {
            let ms = group::fill_ms(&fill.time)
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
        Ok((unlocked - self.closed - self.cleared).max(0.))
    }

    // 旧仓分配时记下今仓份额。跨交易日后它和此前的成交一起转为昨仓。
    fn buckets(&self, day: &str) -> Result<(f64, f64)> {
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
        for f in self.fills.iter() {
            if f.opening {
                let trade_day = f.trade_id.split('/').next().unwrap_or_default();
                let date = if trade_day.is_empty() {
                    let ms = group::fill_ms(&f.time)
                        .ok_or_else(|| Error::unavailable("成交交易日未核清"))?;
                    crate::runtime::schedule::trading_day(crate::runtime::clock::local(ms * 1000))?
                } else {
                    trade_day.replace('-', "")
                };
                if date == day {
                    today += f.quantity;
                }
            }
        }
        if let Some((date, cleared)) = &self.reduced_today {
            if date == day {
                today -= cleared;
            }
        }
        let yesterday = self.allocated() - today;
        if today < 0. || yesterday < 0. {
            return Err(Error::unavailable("今昨仓归属异常"));
        }
        Ok((today, yesterday))
    }
}

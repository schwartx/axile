//! 保护组决定何时退出。账户按委托归属协调撤单，按合约串行核实平仓额度。
use super::*;
use crate::runtime::clock::Local;

#[derive(Debug, PartialEq)]
pub(super) enum Action {
    Cancel { group: String, order: String },
    Exit,
}

#[derive(Default)]
struct Coverage {
    assigned: f64,
    floor: f64,
    in_flight: f64,
}

impl Coverage {
    fn include(&mut self, g: &Group) {
        self.assigned += g.allocated();
        self.in_flight += g.pending();
    }

    fn shortfall(&self, held: f64) -> Option<String> {
        if held + EPS >= self.assigned + self.floor {
            return None;
        }
        Some(format!(
            "同向持仓 {held}，保护量 {}，保护缺口 {}，保留底仓 {}，请核对减仓归属",
            self.assigned,
            (self.assigned + self.floor - held).max(0.),
            self.floor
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
        let deficit = held.filter(|n| *n > EPS).and_then(|n| self.shortfall(n));
        let isolated =
            self.floor <= EPS && groups.iter().filter(|g| g.allocated() > EPS).count() == 1;
        let mut updates = Vec::new();
        for &g in groups {
            let mut row = g.clone();
            if let (Some(qty), Some(reason)) = (held, &deficit) {
                if g.allocated() > EPS
                    && g.shortfall.is_none()
                    && !(isolated && row.credit_clear(ledger, qty, now))
                {
                    row.shortfall = Some(reason.clone());
                    row.log(now, reason);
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

// 同一账户、合约和方向只有一份底仓。
pub(super) type Side = (String, bool);
impl Group {
    pub(super) fn side(&self) -> Side {
        (self.symbol.clone(), self.long)
    }

    // 临发前可能已取得预登记编号。账本确认未发送后，该编号只作审计，不能再认领委托。
    fn exit_for(&self, order: &str) -> Option<&model::ExitReceipt> {
        self.exits
            .iter()
            .find(|e| !e.not_sent && e.order_id.as_deref() == Some(order))
    }

    fn cancel(&self, id: &str) -> Action {
        Action::Cancel {
            group: self.id.clone(),
            order: id.to_owned(),
        }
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
        if self.lots.split {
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
            let prior = self
                .cleared_today
                .as_ref()
                .filter(|(date, _)| *date == day)
                .map_or(0., |(_, n)| *n);
            self.cleared_today = Some((day, prior + today - td));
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
pub(super) fn position(ledger: &Resident, symbol: &str, long: bool) -> Option<(f64, f64)> {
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
    held: f64,
    free: f64,
    split: Option<(String, f64, f64)>,
}

impl Book {
    pub(super) fn allocation(&self, key: &Side) -> Result<&Allocation> {
        self.allocations
            .get(key)
            .ok_or_else(|| Error::unavailable("保护底仓尚未核清"))
    }

    // 每个请求只登记一组。附带保护的开仓尚未成交，不分配已有仓位。
    pub(super) fn assign(&self, a: &Account, g: &mut Group) -> Result<Allocation> {
        self.require_decided(&g.symbol, None, a.clock.ms())?;
        if self.recovering.contains_key(&g.symbol) {
            return Err(Error::unavailable("同合约保护尚未核清，暂不可分配"));
        }
        if self.groups.contains_key(&g.id) {
            return Err(Error::invalid("条件单编号已存在"));
        }
        let key = g.side();
        let mut side = self.allocations.get(&key).cloned().unwrap_or_default();
        let available = self.capacity(
            &a.ledger.lock(),
            g,
            a.clock.shanghai(),
            g.opened > EPS && g.lots.split,
            true,
            side.floor,
        )?;
        if g.opened > EPS {
            if g.opened > available.held.min(available.free) + EPS {
                return Err(Error::invalid("数量超过尚未分配的可平量"));
            }
            if let Some((day, td, yd)) = available.split {
                let today = (g.opened - yd).max(0.);
                if yd < 0. || today > td || g.opened - today > yd {
                    return Err(Error::invalid("未分配的今昨仓份额不足"));
                }
                g.assigned_today = Some((day, today));
            }
        }
        side.floor = (available.held - g.opened).max(0.);
        Ok(side)
    }

    fn capacity(
        &self,
        ledger: &Resident,
        subject: &Group,
        now: Local,
        split: bool,
        assign: bool,
        floor: f64,
    ) -> Result<Available> {
        let (symbol, long) = &subject.side();
        let (held, mut free) = position(ledger, symbol, *long)
            .ok_or_else(|| Error::unavailable("保护组与持仓尚未核清"))?;
        let mut split = split
            .then(|| split_position(ledger, symbol, *long, now))
            .transpose()?;
        let mut coverage = Coverage {
            floor,
            ..Default::default()
        };
        for prior in self
            .groups
            .values()
            .filter(|g| &g.symbol == symbol && g.long == *long)
        {
            let mut projected;
            let mut g = if prior.id == subject.id {
                subject
            } else {
                prior
            };
            if assign {
                // 主单回报可能先于保护任务到达，临发分配须计入这批成交。
                if !prior.entry_done && !prior.parent.is_empty() {
                    projected = prior.clone();
                    projected.reconcile(ledger, now.timestamp_millis());
                    g = &projected;
                }
                if g.blocked()
                    || g.taken()
                    || self.sending.contains(&g.id)
                    || g.bound_key != subject.bound_key
                {
                    return Err(Error::unavailable(
                        "同向保护正在退出或持仓未核清，暂不可分配",
                    ));
                }
                free -= g.sellable(now)?;
            }
            coverage.include(g);
            if let Some((day, td, yd)) = &mut split {
                let (today, yesterday) = g.buckets(day)?;
                *td -= today;
                *yd -= yesterday;
            }
        }
        if let Some(reason) = coverage.shortfall(held) {
            return Err(Error::unavailable(reason));
        }
        Ok(Available {
            held: held - coverage.assigned,
            free,
            split,
        })
    }

    // 一次核对同向全部保护份额和底仓。可平量已扣柜台冻结，不再重复扣在途。
    pub(super) fn exit_capacity(
        &self,
        ledger: &Resident,
        g: &Group,
        now: Local,
        today_first: Option<bool>,
    ) -> Result<(f64, axile_accounting::futures::CloseLeg)> {
        let key = g.side();
        let floor = self.allocation(&key)?.floor;
        let capacity = self.capacity(ledger, g, now, today_first.is_some(), false, floor)?;
        let prior = g.pending();
        let available = g.sellable(now)? - prior;
        if available <= EPS {
            return Err(Error::unavailable("本组买入股份尚未解冻，等待可卖日"));
        }
        let free = capacity.free.min(available);
        let total = g.remaining() - prior;
        if total.min(free) <= EPS {
            return Err(Error::unavailable("本组无剩余可平量"));
        }
        let (Some(first), Some((day, mut td, mut yd))) = (today_first, capacity.split) else {
            return Ok((free, (total, "close")));
        };
        // 同一腿只占用一种今昨仓。已冻结份额既不能再次授权，也不能当作其他组的缺口。
        let (volume, offset) =
            axile_accounting::futures::close_legs(g.buckets(&day)?, g.remaining(), first)
                .into_iter()
                .next()
                .ok_or_else(|| Error::unavailable("没有可平数量"))?;
        let frozen: f64 = g
            .live_exits()
            .filter(|e| e.offset == offset)
            .filter_map(|e| {
                ledger
                    .session
                    .present(&(g.symbol.clone(), e.order_id.clone()?))
            })
            .map(|row| row.frozen())
            .sum();
        if offset == "close_today" {
            td += frozen
        } else {
            yd += frozen
        }
        if td < 0. || yd < 0. || (prior - frozen).abs() > EPS || volume <= prior {
            return Err(Error::unavailable("今昨仓可平量与各组份额尚未核清"));
        }
        Ok((free, (volume - prior, offset)))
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
        if !split || info.order_type != LIMIT_ORDER || !model::aligned(info.price, g.tick) {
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

    pub(super) fn route(
        &self,
        g: &Group,
        ledger: &Resident,
        price: Option<f64>,
        split: bool,
    ) -> std::result::Result<Action, String> {
        let pending = ledger.pending(Some(&g.symbol));
        // 撤本组主单不会多占可平量。不能先等待另一组退出或撤单。
        if !g.entry_done {
            return if pending.iter().any(|row| row.key.1 == g.parent) {
                Ok(g.cancel(&g.parent))
            } else {
                Err(format!("等待主单 {} 终态及逐笔成交", g.parent))
            };
        }
        // 同策略的普通余单可以直接撤。涉及其他保护组的价格判断和退出使用同一笔有效对手价。
        let waiting_price = || {
            let side = if g.long { "买一" } else { "卖一" };
            format!("已触发，等待有效{side}和盘口，尚未报单")
        };
        for other in self.groups.values().filter(|s| s.symbol == g.symbol) {
            if let Some(e) = other.live_exits().next() {
                return Err(format!(
                    "等待组 {} 的退出委托 {} 核清，在途 {}",
                    other.id,
                    e.order_id.as_ref().unwrap_or(&e.id),
                    other.pending()
                ));
            }
        }
        if let Some(row) = pending
            .iter()
            .find(|row| price.is_none_or(|p| !self.independent(g, row, p, split)))
        {
            let id = row.key.1.as_str();
            let owner = ledger.order_execution(&row.key);
            let mut claims = self.groups.values().filter(|s| {
                s.symbol == g.symbol
                    && (s.parent == id
                        || s.exit_for(id).is_some()
                        || (s.id != g.id && s.uncertain_cancel.as_deref() == Some(id)))
            });
            if let Some(other) = claims.next() {
                // 由主单唯一归属组撤余量，
                // 撤中成交仍由该组收齐，不能把另一组也推进退出状态。
                if claims.next().is_none()
                    && other.parent == id
                    && !other.entry_done
                    && other.bound_key == g.bound_key
                    && owner.is_none_or(|run| run == other.execution)
                    && other.ready_to_act()
                    && !self.sending.contains(&other.id)
                {
                    if split && price.is_none() {
                        return Err(waiting_price());
                    }
                    return Ok(other.cancel(id));
                }
                return Err(format!(
                    "等待组 {} 的冲突委托 {id} 核清，待平 {}",
                    other.id,
                    g.remaining()
                ));
            }
            if owner.is_some_and(|run| run == g.execution) {
                return Ok(g.cancel(id));
            }
            return Err(format!(
                "外部委托 {id} 归属未核清，禁止跨组撤平，待平 {}",
                g.remaining()
            ));
        }
        // 柜台已移出在途列表，但上一组可能还未拿到撤单终态和撤中成交。
        if let Some(other) = self.groups.values().find(|s| {
            s.symbol == g.symbol
                && s.id != g.id
                && ((!s.entry_done && !pending.iter().any(|row| row.key.1 == s.parent))
                    || s.awaiting_report())
        }) {
            return Err(format!(
                "等待组 {} 核对委托及成交，待平 {}",
                other.id,
                g.remaining()
            ));
        }
        price.map(|_| Action::Exit).ok_or_else(waiting_price)
    }

    pub(super) fn check_coverage(
        &self,
        a: &Account,
        now: i64,
        broker: &crate::runtime::broker::Broker,
    ) -> Result<Vec<Group>> {
        let mut sides = HashMap::<Side, (Coverage, Vec<&Group>)>::new();
        for g in self.groups.values() {
            let (coverage, groups) = sides.entry(g.side()).or_default();
            coverage.include(g);
            groups.push(g);
        }
        let mut updates = vec![];
        {
            let ledger = a.ledger.lock();
            for (key, (mut coverage, groups)) in sides {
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
                        .settled_holdings(&ledger, symbol)
                        .map(|(l, s)| if *long { l } else { s })
                } else {
                    let Some((held, _)) = position(&ledger, symbol, *long) else {
                        continue;
                    };
                    Some(held)
                };
                coverage.floor = self.allocation(&key)?.floor;
                if clearing {
                    updates.extend(coverage.finish_clear(&groups, &ledger, held, now));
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
        }
        Ok(updates)
    }
}

// 证券解冻按每笔归属成交计算，跨周末和节假日只累计交易日。
impl Group {
    fn sellable(&self, now: Local) -> Result<f64> {
        let wait = self.lots.trade_n;
        if wait == 0 || self.parent.is_empty() {
            return Ok(self.allocated());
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
                    .exit_for(&f.order_id)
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
        if let Some((date, cleared)) = &self.cleared_today {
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

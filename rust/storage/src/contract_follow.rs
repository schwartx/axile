//! 调仓信号的线性合约模拟。只消费行情、账户快照和规则，不调用交易执行器。
use pyo3::{exceptions::PyValueError, prelude::*};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

type Map<T> = BTreeMap<String, T>;
type Depth = Vec<(f64, f64)>;
type Result<T> = std::result::Result<T, String>;

#[derive(Deserialize)]
struct Request {
    state: State,
    contracts: Map<Contract>,
    targets: Option<Map<f64>>,
    hedge: bool,
    #[serde(default)]
    report: Report,
}

#[derive(Deserialize, Serialize)]
struct State {
    wallet: f64,
    legs: Map<Leg>,
    #[serde(default)]
    consumed: Map<(i64, f64, f64)>,
    #[serde(default)]
    delivered: Vec<String>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Leg {
    symbol: String,
    sign: i8,
    qty: f64,
    basis: f64,
    mark: f64,
    #[serde(default)]
    today: f64,
    #[serde(default)]
    isolated: Option<f64>,
    #[serde(default)]
    pending: bool,
    #[serde(default)]
    time: i64,
    #[serde(default)]
    day: String,
}

#[derive(Deserialize)]
struct Tier {
    cap: f64,
    rate: f64,
    deduction: f64,
    leverage: f64,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Book {
    bids: Depth,
    asks: Depth,
    lower: f64,
    upper: f64,
}

#[derive(Deserialize)]
struct Event {
    time: i64,
    mark: f64,
    #[serde(default)]
    funding: f64,
    #[serde(default)]
    settlement: bool,
    #[serde(default)]
    delivery: bool,
    #[serde(default)]
    book: Book,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Contract {
    time: i64,
    mark: f64,
    unit: f64,
    step: f64,
    book: Book,
    #[serde(default)]
    day: String,
    #[serde(default)]
    events: Vec<Event>,
    #[serde(default)]
    isolated: bool,
    #[serde(default)]
    single_side_margin: bool,
    #[serde(default)]
    today_first: bool,
    long_ratio: f64,
    short_ratio: f64,
    #[serde(default)]
    long_per_lot: f64,
    #[serde(default)]
    short_per_lot: f64,
    #[serde(default)]
    tiers: Vec<Tier>,
    #[serde(default)]
    maintenance_factor: Option<f64>,
    open_ratio: f64,
    close_ratio: f64,
    close_today_ratio: f64,
    #[serde(default)]
    open_per_lot: f64,
    #[serde(default)]
    close_per_lot: f64,
    #[serde(default)]
    close_today_per_lot: f64,
    #[serde(default)]
    liquidation_fee: f64,
    #[serde(default)]
    min_qty: f64,
    #[serde(default)]
    max_qty: Option<f64>,
    #[serde(default)]
    min_value: f64,
    #[serde(default)]
    max_position: Option<f64>,
    #[serde(default)]
    tick: Option<f64>,
    #[serde(default)]
    closed: bool,
}

#[derive(Default, Deserialize, Serialize)]
struct Report {
    fee: f64,
    funding: f64,
    realized: f64,
    settlement: f64,
    liquidation_fee: f64,
    shortfall: f64,
    liquidated: bool,
    fills: Vec<Value>,
    issues: Vec<String>,
    events: Vec<Value>,
}

fn lots(value: f64, step: f64) -> f64 {
    let units = value / step;
    let count = if (units.round() - units).abs() < 1e-8 {
        units.round()
    } else {
        units.floor()
    };
    count * step
}

fn aligned(value: f64, step: f64) -> bool {
    ((value / step).round() - value / step).abs() < 1e-7
}

impl Book {
    fn validate(&self, tick: Option<f64>) -> bool {
        let valid = |levels: &Depth, direction: f64| {
            levels
                .iter()
                .all(|&(p, q)| p > 0. && q > 0. && tick.is_none_or(|t| aligned(p, t)))
                && levels
                    .windows(2)
                    .all(|a| direction * (a[1].0 - a[0].0) > 0.)
        };
        valid(&self.bids, -1.)
            && valid(&self.asks, 1.)
            && !matches!((self.bids.first(), self.asks.first()), (Some(b),Some(a)) if b.0>=a.0)
    }

    // 只吃看得见的对手盘。先试算，开仓通过资金检查后才消耗深度。
    fn sweep(&mut self, buy: bool, requested: f64, step: f64, commit: bool) -> (f64, f64) {
        let side = if buy { &mut self.asks } else { &mut self.bids };
        let mut filled = 0.;
        let mut amount = 0.;
        for (price, volume) in side {
            if *price < self.lower || (self.upper > 0. && *price > self.upper) {
                continue;
            }
            let q = lots(volume.min(requested - filled), step);
            if q <= 0. {
                continue;
            }
            amount += q * *price;
            filled += q;
            if commit {
                *volume -= q;
            }
            if filled >= requested {
                break;
            }
        }
        (filled, if filled > 0. { amount / filled } else { 0. })
    }
}

impl Contract {
    fn validate(&self, symbol: &str) -> Result<()> {
        if self.time <= 0
            || self.mark <= 0.
            || self.unit <= 0.
            || self.step <= 0.
            || self.tick.is_some_and(|v| v <= 0.)
            || self.max_qty.is_some_and(|v| v <= 0.)
            || self.max_position.is_some_and(|v| v <= 0.)
            || !self.book.validate(self.tick)
            || self.isolated && self.single_side_margin
        {
            return Err(format!("{symbol} 行情、合约规则或保证金模式无效"));
        }
        self.validate_rates(symbol)?;
        let mut last = 0;
        for e in &self.events {
            if e.time <= last || e.time > self.time || e.mark <= 0. || !e.book.validate(self.tick) {
                return Err(format!("{symbol} 事件价格、深度或顺序无效"));
            }
            last = e.time;
        }
        Ok(())
    }

    fn validate_rates(&self, symbol: &str) -> Result<()> {
        let fees = [
            self.long_ratio,
            self.short_ratio,
            self.long_per_lot,
            self.short_per_lot,
            self.open_ratio,
            self.close_ratio,
            self.close_today_ratio,
            self.open_per_lot,
            self.close_per_lot,
            self.close_today_per_lot,
            self.liquidation_fee,
            self.min_qty,
            self.min_value,
        ];
        if fees.iter().any(|v| *v < 0.)
            || self.long_ratio + self.long_per_lot <= 0.
            || self.short_ratio + self.short_per_lot <= 0.
            || self.maintenance_factor.is_some_and(|r| r <= 0. || r > 1.)
        {
            return Err(format!("{symbol} 保证金或费用参数无效"));
        }
        let mut floor = 0.;
        for t in &self.tiers {
            if t.cap <= floor
                || t.leverage < 1.
                || t.rate <= 0.
                || t.deduction < 0.
                || t.deduction > floor * t.rate + 1e-8
            {
                return Err(format!("{symbol} 维持保证金档位无效"));
            }
            floor = t.cap;
        }
        Ok(())
    }

    fn margin(&self, sign: i8, qty: f64, mark: f64) -> f64 {
        let (ratio, fixed) = if sign > 0 {
            (self.long_ratio, self.long_per_lot)
        } else {
            (self.short_ratio, self.short_per_lot)
        };
        qty * (mark * self.unit * ratio + fixed)
    }

    fn tier(&self, value: f64) -> Option<&Tier> {
        self.tiers
            .iter()
            .find(|tier| value <= tier.cap)
            .or(self.tiers.last())
    }

    fn maintenance(&self, leg: &Leg) -> f64 {
        let value = leg.qty * leg.mark * self.unit;
        match self.tier(value) {
            Some(tier) => value * tier.rate - tier.deduction,
            None => {
                self.margin(leg.sign, leg.qty, leg.mark) * self.maintenance_factor.unwrap_or(1.)
            }
        }
    }

    fn charge(&self, leg: &Leg, qty: f64, price: f64, open: bool) -> (f64, f64) {
        let unit = price * self.unit;
        if open {
            return (qty * (self.open_ratio * unit + self.open_per_lot), 0.);
        }
        let today = if self.today_first {
            qty.min(leg.today)
        } else {
            (qty - (leg.qty - leg.today)).max(0.)
        };
        let cost = today * (self.close_today_ratio * unit + self.close_today_per_lot)
            + (qty - today) * (self.close_ratio * unit + self.close_per_lot);
        (cost, today)
    }
}

impl Leg {
    fn close(&mut self, qty: f64, today: f64, net: f64, forced: bool) -> f64 {
        let before = self.qty;
        self.qty = (before - qty).max(0.);
        self.today = (self.today - today).clamp(0., self.qty);
        if let Some(balance) = &mut self.isolated {
            // 逐仓穿仓记为缺口，不能从其他仓位的保证金扣除。
            if forced && self.qty > 0. {
                *balance += net;
            } else {
                let released = *balance * (qty / before);
                *balance -= released;
                return (-released - net).max(0.);
            }
        }
        0.
    }

    fn pnl(&self, c: &Contract, mark: f64) -> f64 {
        (mark - self.basis) * self.sign as f64 * self.qty * c.unit
    }
}

#[derive(Default)]
struct Risk {
    available: f64,
    cross_equity: f64,
    cross_maintenance: f64,
    margin: f64,
    maintenance: f64,
    unrealized: f64,
}

impl Request {
    fn risk(&self) -> Risk {
        let mut risk = Risk {
            cross_equity: self.state.wallet,
            ..Risk::default()
        };
        let mut groups: Map<(f64, f64)> = Map::new();
        for leg in self.state.legs.values() {
            let c = &self.contracts[&leg.symbol];
            let pnl = leg.pnl(c, leg.mark);
            let mm = c.maintenance(leg);
            risk.unrealized += pnl;
            if let Some(balance) = leg.isolated {
                risk.cross_equity -= balance;
                risk.margin += balance;
                risk.maintenance += mm;
            } else {
                risk.cross_equity += pnl;
                let im = c.margin(leg.sign, leg.qty, leg.mark);
                let group = groups.entry(leg.symbol.clone()).or_default();
                if c.single_side_margin {
                    group.0 = group.0.max(im);
                    group.1 = group.1.max(mm);
                } else {
                    group.0 += im;
                    group.1 += mm;
                }
            }
        }
        risk.available = risk.cross_equity;
        for (im, mm) in groups.values() {
            risk.available -= im;
            risk.margin += im;
            risk.maintenance += mm;
            risk.cross_maintenance += mm;
        }
        risk
    }

    fn validate(&self) -> Result<()> {
        for (symbol, c) in &self.contracts {
            c.validate(symbol)?;
            if !self.hedge
                && self.state.legs.contains_key(&leg_key(symbol, 1))
                && self.state.legs.contains_key(&leg_key(symbol, -1))
            {
                return Err(format!("{symbol} 存在双向持仓，不能按单向模式计算"));
            }
        }
        for (key, leg) in &self.state.legs {
            let c = self
                .contracts
                .get(&leg.symbol)
                .ok_or_else(|| format!("缺少 {} 持仓行情", leg.symbol))?;
            if leg.time > c.time
                || leg.qty <= 0.
                || leg.today < 0.
                || leg.today > leg.qty + 1e-8
                || !aligned(leg.qty, c.step)
                || leg.basis <= 0.
                || leg.mark <= 0.
                || !matches!(leg.sign, 1 | -1)
                || leg.isolated.is_some() != c.isolated
                || key != &leg_key(&leg.symbol, leg.sign)
            {
                return Err(format!("{key} 持仓、行情时间或保证金模式与上次账本不一致"));
            }
            if !leg.day.is_empty()
                && c.day != leg.day
                && !c
                    .events
                    .iter()
                    .any(|e| e.time > leg.time && (e.settlement || e.delivery))
            {
                return Err(format!("{key} 跨交易日缺少结算事件"));
            }
        }
        Ok(())
    }

    fn advance(&mut self) {
        // 相同时间戳的再次跟随只能使用上轮剩余深度。
        for (name, (time, bought, sold)) in &self.state.consumed {
            if let Some(c) = self.contracts.get_mut(name).filter(|c| c.time == *time) {
                c.book.sweep(true, *bought, c.step, true);
                c.book.sweep(false, *sold, c.step, true);
            }
        }
        let mut timeline: BTreeMap<i64, Vec<(String, Event)>> = BTreeMap::new();
        let mut books = Map::new();
        for (symbol, c) in &mut self.contracts {
            books.insert(symbol.clone(), std::mem::take(&mut c.book));
            for event in std::mem::take(&mut c.events) {
                timeline
                    .entry(event.time)
                    .or_default()
                    .push((symbol.clone(), event));
            }
        }
        for (time, events) in timeline {
            let mut updated = Vec::new();
            for (symbol, event) in events {
                if !self
                    .state
                    .legs
                    .values()
                    .any(|leg| leg.symbol == symbol && leg.time < time)
                {
                    continue;
                }
                self.event(&symbol, &event);
                if event.delivery {
                    self.state.delivered.push(symbol.clone());
                }
                self.contracts.get_mut(&symbol).unwrap().book = event.book;
                updated.push(symbol);
            }
            // 同一时刻的所有合约先完成估值，避免按品种顺序误触全仓强平。
            if !updated.is_empty() {
                self.liquidate();
            }
            for symbol in updated {
                self.contracts.get_mut(&symbol).unwrap().book = Book::default();
            }
        }
        for (symbol, book) in books {
            self.contracts.get_mut(&symbol).unwrap().book = book;
        }
        for leg in self.state.legs.values_mut() {
            let c = &self.contracts[&leg.symbol];
            leg.mark = c.mark;
            leg.time = c.time;
            leg.day.clone_from(&c.day);
        }
        self.liquidate();
    }

    fn event(&mut self, symbol: &str, event: &Event) {
        let c = &self.contracts[symbol];
        let keys: Vec<_> = self
            .state
            .legs
            .iter()
            .filter(|(_, l)| l.symbol == symbol && l.time < event.time)
            .map(|(k, _)| k.clone())
            .collect();
        for key in keys {
            let available = if event.funding != 0. {
                self.risk().available.max(0.)
            } else {
                0.
            };
            let leg = self.state.legs.get_mut(&key).unwrap();
            leg.mark = event.mark;
            leg.time = event.time;
            let payment = leg.qty * leg.sign as f64 * event.mark * c.unit * event.funding;
            self.report.funding += payment;
            self.state.wallet -= payment;
            if let Some(balance) = &mut leg.isolated {
                *balance -= (payment - available).max(0.);
            }
            let mut variation = 0.;
            if event.settlement || event.delivery {
                variation = leg.pnl(c, event.mark);
                self.state.wallet += variation;
                self.report.settlement += variation;
                leg.basis = event.mark;
                leg.today = 0.;
                if let Some(balance) = &mut leg.isolated {
                    *balance += variation;
                }
            }
            if payment != 0. || event.settlement || event.delivery {
                self.report
                    .events
                    .push(json!({"key":key,"time":event.time,"mark":event.mark,
                    "funding":payment,"settlement":variation,"delivery":event.delivery}));
            }
            if event.delivery {
                let fee = leg.qty * (c.close_ratio * event.mark * c.unit + c.close_per_lot);
                self.state.wallet -= fee;
                self.report.fee += fee;
                self.state.legs.remove(&key);
            }
        }
    }

    fn liquidate(&mut self) {
        let risk = self.risk();
        if risk.cross_equity > risk.cross_maintenance
            && self.state.legs.values().all(|l| {
                !l.pending
                    && l.isolated.is_none_or(|v| {
                        let c = &self.contracts[&l.symbol];
                        v + l.pnl(c, l.mark) > c.maintenance(l)
                    })
            })
        {
            return;
        }
        let mut keys: Vec<_> = self.state.legs.keys().cloned().collect();
        let cost = |k: &String| {
            let leg = &self.state.legs[k];
            self.contracts[&leg.symbol].maintenance(leg)
        };
        keys.sort_by(|a, b| cost(b).total_cmp(&cost(a)));
        for key in keys {
            self.reduce_risk(&key);
        }
    }

    // 高档位先减至下一档，按实际成交和费用重算风险；无法成交则保留待平仓位。
    fn reduce_risk(&mut self, key: &str) {
        while let Some(leg) = self.state.legs.get(key) {
            let c = &self.contracts[&leg.symbol];
            let (balance, maintenance) = match leg.isolated {
                Some(value) => (value + leg.pnl(c, leg.mark), c.maintenance(leg)),
                None => {
                    let risk = self.risk();
                    (risk.cross_equity, risk.cross_maintenance)
                }
            };
            let unsafe_margin = if c.tiers.is_empty() {
                balance < maintenance - 1e-8
            } else {
                balance <= maintenance
            };
            if !leg.pending && !unsafe_margin {
                break;
            }
            self.report.liquidated = true;
            let qty = leg.qty;
            let unit = leg.mark * c.unit;
            let remaining = c
                .tiers
                .iter()
                .rev()
                .find(|t| t.cap < unit * qty - c.step * unit * 1e-7)
                .map_or(0., |t| lots(t.cap / unit, c.step));
            let mark = leg.mark;
            let time = leg.time;
            if !leg.pending {
                self.report
                    .events
                    .push(json!({"key":key,"time":time,"mark":mark,
                    "balance":balance,"maintenance":maintenance,"forced":true}));
            }
            self.execute(key, qty - remaining, false, true);
            let Some(after) = self.state.legs.get_mut(key) else {
                break;
            };
            after.pending = after.qty >= qty;
            if after.pending {
                break;
            }
        }
    }

    fn open_allowed(&self, leg: &Leg) -> bool {
        let c = &self.contracts[&leg.symbol];
        let gross: f64 = self
            .state
            .legs
            .values()
            .filter(|v| v.symbol == leg.symbol)
            .map(|v| v.qty)
            .sum();
        let value = gross * c.mark * c.unit;
        if c.max_position.is_some_and(|max| gross > max)
            || c.tier(value)
                .is_some_and(|tier| value > tier.cap || tier.leverage * c.long_ratio < 1. - 1e-10)
        {
            return false;
        }
        let risk = self.risk();
        let own = leg
            .isolated
            .is_none_or(|v| v + leg.pnl(c, leg.mark) > c.maintenance(leg));
        own && risk.available >= -1e-8 && risk.cross_equity + 1e-8 >= risk.cross_maintenance
    }

    fn execute(&mut self, key: &str, want: f64, open: bool, forced: bool) {
        let old = self.state.legs[key].clone();
        let c = self.contracts.get_mut(&old.symbol).unwrap();
        let buy = (old.sign > 0) == open;
        let size = lots(want.min(c.max_qty.unwrap_or(want)), c.step);
        let (qty, price) = c.book.sweep(buy, size, c.step, false);
        if qty <= 0. || (open && (qty < c.min_qty || qty * c.mark * c.unit < c.min_value)) {
            if !forced {
                self.report
                    .issues
                    .push(format!("{key} 对手盘不足或未达到最小委托"));
            }
            return;
        }
        let (fee, today) = c.charge(&old, qty, price, open);
        let penalty = if forced {
            qty * price * c.unit * c.liquidation_fee
        } else {
            0.
        };
        let wallet = self.state.wallet;
        let realized = if open {
            0.
        } else {
            (price - old.basis) * old.sign as f64 * qty * c.unit
        };
        let penalty = if forced && old.isolated.is_some_and(|v| v + realized - fee <= 0.) {
            0.
        } else {
            penalty
        };
        self.state.wallet += realized - fee - penalty;
        let mut next = old.clone();
        if open {
            next.qty += qty;
            if !c.day.is_empty() {
                next.today += qty;
            }
            next.basis = (old.basis * old.qty + price * qty) / next.qty;
            if let Some(balance) = &mut next.isolated {
                *balance += c.margin(old.sign, qty, price);
            }
        } else {
            let shortfall = next.close(qty, today, realized - fee - penalty, forced);
            self.report.shortfall += shortfall;
            self.state.wallet += shortfall;
        }
        if next.qty < c.step * 0.5 {
            self.state.legs.remove(key);
        } else {
            self.state.legs.insert(key.into(), next.clone());
        }
        if open && !self.open_allowed(&next) {
            self.state.legs.insert(key.into(), old);
            self.state.wallet = wallet;
            self.report
                .issues
                .push(format!("{key} 可用资金不足或超过持仓及杠杆限制"));
            return;
        }
        let c = self.contracts.get_mut(&old.symbol).unwrap();
        c.book.sweep(buy, size, c.step, true);
        if old.time == c.time {
            let entry = self.state.consumed.entry(old.symbol.clone()).or_default();
            if entry.0 != old.time {
                *entry = (old.time, 0., 0.);
            }
            if buy {
                entry.1 += qty;
            } else {
                entry.2 += qty;
            }
        }
        self.report.fee += fee;
        self.report.liquidation_fee += penalty;
        self.report.realized += realized;
        self.report.fills.push(
            json!({"key":key,"time":old.time,"open":open,"forced":forced,
            "quantity":qty,"price":price,"close_today":today,"fee":fee,"penalty":penalty,
            "pnl":realized,"slippage":(price-old.mark)*qty*c.unit*if buy {1.}else{-1.}}),
        );
        if qty + c.step * 1e-7 < want && !forced {
            self.report.issues.push(format!("{key} 未全部成交"));
        }
    }

    fn rebalance(&mut self, targets: Map<f64>) -> Result<()> {
        let mut desired = Map::new();
        for (symbol, target) in targets {
            let (name, side) = split_key(&symbol, target, self.hedge)?;
            if target == 0. {
                continue;
            }
            let c = self
                .contracts
                .get(name)
                .ok_or_else(|| format!("{name} 缺少合约资料"))?;
            let key = leg_key(name, side);
            if !aligned(target.abs(), c.step) {
                return Err(format!("{key} 目标不符合数量步长 {}", c.step));
            }
            desired.insert(key, (name.to_owned(), side, target.abs()));
        }
        let keys: Vec<_> = self.state.legs.keys().cloned().collect();
        for key in keys {
            let leg = &self.state.legs[&key];
            let reduction = leg.qty - desired.get(&key).map_or(0., |v| v.2);
            if reduction > self.contracts[&leg.symbol].step * 0.5 {
                self.execute(&key, reduction, false, false);
            }
        }
        self.liquidate();
        if self.report.liquidated {
            return Ok(());
        }
        for (key, (symbol, sign, qty)) in desired {
            let c = &self.contracts[&symbol];
            if c.closed
                || self.state.delivered.contains(&symbol)
                || (!self.hedge && self.state.legs.contains_key(&leg_key(&symbol, -sign)))
            {
                self.report
                    .issues
                    .push(format!("{key} 合约已关闭或反向仓位未平完"));
                continue;
            }
            let leg = self.state.legs.entry(key.clone()).or_insert_with(|| Leg {
                symbol,
                sign,
                qty: 0.,
                basis: c.mark,
                mark: c.mark,
                today: 0.,
                isolated: c.isolated.then_some(0.),
                pending: false,
                time: c.time,
                day: c.day.clone(),
            });
            let add = qty - leg.qty;
            if add > c.step * 0.5 {
                self.execute(&key, add, true, false);
            }
            if self.state.legs.get(&key).is_some_and(|leg| leg.qty == 0.) {
                self.state.legs.remove(&key);
            }
        }
        Ok(())
    }

    fn run(mut self) -> Result<Value> {
        for leg in self.state.legs.values_mut().filter(|l| l.time == 0) {
            let c = self
                .contracts
                .get(&leg.symbol)
                .ok_or_else(|| format!("缺少 {} 行情", leg.symbol))?;
            leg.time = c.time;
            leg.day.clone_from(&c.day);
            if c.isolated && leg.isolated.is_none() {
                leg.isolated = Some(c.margin(leg.sign, leg.qty, leg.basis));
            }
        }
        self.validate()?;
        self.advance();
        if let Some(targets) = self.targets.take() {
            if !self.report.liquidated {
                self.rebalance(targets)?;
            }
        }
        let risk = self.risk();
        let equity = self.state.wallet + risk.unrealized;
        if ![equity, risk.available, risk.margin, risk.maintenance]
            .iter()
            .all(|v| v.is_finite())
        {
            return Err("合约模拟金额超出范围".into());
        }
        if self.report.liquidated
            && risk.cross_equity < 0.
            && self.state.legs.values().all(|l| l.isolated.is_some())
        {
            self.report.shortfall -= risk.cross_equity;
        }
        let pending = self.state.legs.values().any(|l| l.pending);
        let status = if pending {
            "liquidating"
        } else if self.report.liquidated {
            "liquidated"
        } else if self.report.issues.is_empty() {
            "settled"
        } else if self.report.fills.is_empty() {
            "rejected"
        } else {
            "partial"
        };
        self.summary(risk, equity, status)
    }

    fn summary(&self, risk: Risk, equity: f64, status: &str) -> Result<Value> {
        let mut positions = Map::new();
        let mut details = Map::new();
        for (key, leg) in &self.state.legs {
            let c = &self.contracts[&leg.symbol];
            let value = leg.qty * leg.mark * c.unit;
            let pnl = leg.pnl(c, leg.mark);
            let maintenance = c.maintenance(leg);
            let margin = leg
                .isolated
                .unwrap_or_else(|| c.margin(leg.sign, leg.qty, leg.mark));
            details.insert(key.clone(), json!({
                "notional": value, "margin": margin, "maintenance": maintenance, "unrealized": pnl
            }));
            if self.hedge {
                positions.insert(key.clone(), leg.qty);
            } else {
                positions.insert(leg.symbol.clone(), leg.qty * leg.sign as f64);
            }
        }
        Ok(
            json!({"state":self.state,"legs":details,"positions":positions,"status":status,"report":self.report,
            "equity":equity,"cash":risk.available,"margin":risk.margin,"maintenance":risk.maintenance,
            "unrealized":risk.unrealized,"cross_equity":risk.cross_equity,"cross_maintenance":risk.cross_maintenance}),
        )
    }
}

fn leg_key(symbol: &str, sign: i8) -> String {
    format!("{symbol}:{}", if sign > 0 { "LONG" } else { "SHORT" })
}

fn split_key(symbol: &str, target: f64, hedge: bool) -> Result<(&str, i8)> {
    if hedge {
        if target >= 0. {
            if let Some(s) = symbol.strip_suffix(":LONG") {
                return Ok((s, 1));
            }
            if let Some(s) = symbol.strip_suffix(":SHORT") {
                return Ok((s, -1));
            }
        }
        return Err(format!(
            "{symbol} 双向目标须使用 :LONG 或 :SHORT 后缀和非负数量"
        ));
    }
    Ok((symbol, if target < 0. { -1 } else { 1 }))
}

#[pyfunction]
pub fn simulate_contracts(py: Python<'_>, request: &str) -> PyResult<Py<PyAny>> {
    let input: Request = serde_json::from_str(request)
        .map_err(|e| PyValueError::new_err(format!("合约模拟输入无效：{e}")))?;
    let result = py.detach(|| input.run()).map_err(PyValueError::new_err)?;
    crate::python::json_to_py(py, &result)
}

#[cfg(test)]
mod tests {
    use super::*;

    // 两次估值同一时间段，重复扣款会直接错报权益并可能触发强平。
    #[test]
    fn funding_is_applied_once_after_snapshot_restore() {
        let mut input = json!({
            "hedge": false, "state": {"wallet": 100, "legs": {"A:LONG": {
                "symbol": "A", "qty": 2, "sign": 1, "basis": 100, "mark": 100, "time": 1
            }}},
            "contracts": {"A": {
                "time": 3, "mark": 101, "book": {}, "unit": 1, "step": 1,
                "long_ratio": 0.1, "short_ratio": 0.1,
                "open_ratio": 0, "close_ratio": 0, "close_today_ratio": 0,
                "events": [{"time": 2, "mark": 100, "funding": 0.01}]
            }}
        });
        let first = serde_json::from_value::<Request>(input.clone())
            .unwrap()
            .run()
            .unwrap();
        input["state"] = first["state"].clone();
        let second = serde_json::from_value::<Request>(input)
            .unwrap()
            .run()
            .unwrap();
        assert_eq!(first["equity"], 100.);
        assert_eq!(second["equity"], first["equity"]);
        assert_eq!(second["report"]["funding"], 0.);
    }
}

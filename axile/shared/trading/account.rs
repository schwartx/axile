//! 调仓信号的线性合约模拟。只消费行情、账户快照和规则，不调用交易执行器。
use crate::market::{aligned, lots, Book};
use axile_accounting::{notional, Offset, Position};
#[path = "state.rs"]
mod state;
use state::{Leg, Simulation, State};
#[path = "follow.rs"]
mod follow;
pub use follow::Summary;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

type Map<T> = BTreeMap<String, T>;
// 合约包含多组费率和盘口，避免为 BTreeMap 的空槽也预留整份合约。
type Contracts = Map<Box<Contract>>;
type Result<T> = std::result::Result<T, String>;

#[derive(Deserialize)]
pub struct Request {
    state: State,
    contracts: Contracts,
    targets: Option<Map<f64>>,
    hedge: bool,
    #[serde(default)]
    report: Report,
}

#[derive(Deserialize)]
struct Tier {
    cap: f64,
    rate: f64,
    deduction: f64,
    leverage: f64,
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
pub(crate) struct Contract {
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
#[cfg_attr(feature = "python", derive(pyo3::IntoPyObjectRef))]
struct Report {
    fee: f64,
    funding: f64,
    realized: f64,
    settlement: f64,
    liquidation_fee: f64,
    shortfall: f64,
    liquidated: bool,
    fills: Vec<FillRecord>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    waiting_depth: bool,
    issues: Vec<String>,
    events: Vec<AccountEvent>,
}

#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "python", derive(pyo3::IntoPyObjectRef))]
struct FillRecord {
    key: String,
    time: i64,
    open: bool,
    forced: bool,
    quantity: f64,
    price: f64,
    close_today: f64,
    fee: f64,
    penalty: f64,
    pnl: f64,
    slippage: f64,
}

#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "python", derive(pyo3::IntoPyObjectRef))]
#[serde(untagged)]
enum AccountEvent {
    Settlement {
        key: String,
        time: i64,
        mark: f64,
        funding: f64,
        settlement: f64,
        delivery: bool,
    },
    Liquidation {
        key: String,
        time: i64,
        mark: f64,
        balance: f64,
        maintenance: f64,
        forced: bool,
    },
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
        let value = notional(leg.position.qty, leg.data.mark, self.unit);
        match self.tier(value) {
            Some(tier) => value * tier.rate - tier.deduction,
            None => {
                self.margin(leg.sign, leg.position.qty, leg.data.mark)
                    * self.maintenance_factor.unwrap_or(1.)
            }
        }
    }

    fn charge(&self, leg: &Leg, qty: f64, price: f64, open: bool) -> (f64, f64) {
        let unit = price * self.unit;
        if open {
            return (qty * (self.open_ratio * unit + self.open_per_lot), 0.);
        }
        let today = if self.today_first {
            qty.min(leg.position.today)
        } else {
            (qty - (leg.position.qty - leg.position.today)).max(0.)
        };
        let cost = today * (self.close_today_ratio * unit + self.close_today_per_lot)
            + (qty - today) * (self.close_ratio * unit + self.close_per_lot);
        (cost, today)
    }
}

fn release_margin(leg: &mut Leg, qty: f64, before: f64, net: f64, forced: bool) -> f64 {
    if let Some(balance) = &mut leg.data.isolated {
        // 逐仓穿仓记为缺口，不能从其他仓位的保证金扣除。
        if leg.position.qty == 0. {
            return (-*balance - net).max(0.);
        }
        // A loss exceeding the proportional release consumes this leg's remaining
        // collateral. Only final closure establishes an uncovered deficit.
        let released = if forced {
            0.
        } else {
            (*balance * (qty / before)).max(0.)
        };
        *balance += if forced { net } else { net.min(-released) };
    }
    0.
}

fn leg_pnl(leg: &Leg, c: &Contract) -> f64 {
    Position::from(leg.position)
        .unrealized(leg.sign, leg.data.mark, c.unit)
        .expect("模拟持仓已有成本")
}

#[derive(Default)]
struct Risk {
    equity: Option<f64>,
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
            cross_equity: self.state.ledger.balance,
            ..Risk::default()
        };
        let mut margins = Vec::with_capacity(self.state.ledger.legs.len());
        let valuation = self.state.ledger.mark(
            |leg| (leg.data.mark, self.contracts[&leg.symbol].unit),
            |leg, mark| {
                let c = &self.contracts[&leg.symbol];
                let mm = c.maintenance(leg);
                if let Some(balance) = leg.data.isolated {
                    risk.cross_equity -= balance;
                    risk.margin += balance;
                    risk.maintenance += mm;
                } else {
                    risk.cross_equity += mark.daily.expect("模拟持仓已有成本和行情");
                    let im = c.margin(leg.sign, leg.position.qty, leg.data.mark);
                    margins.push((leg.symbol.as_str(), im, mm, c.single_side_margin));
                }
            },
        );
        risk.equity = valuation.equity;
        risk.unrealized = valuation.unrealized.expect("模拟持仓已有成本和行情");
        // 维持按合约名汇总的浮点运算顺序，避免每次检查都构建一棵临时树。
        margins.sort_unstable_by_key(|m| m.0);
        risk.available = risk.cross_equity;
        for group in margins.chunk_by(|a, b| a.0 == b.0) {
            let (mut im, mut mm) = (0.0_f64, 0.0_f64);
            for &(_, initial, maintenance, single_side) in group {
                if single_side {
                    im = im.max(initial);
                    mm = mm.max(maintenance);
                } else {
                    im += initial;
                    mm += maintenance;
                }
            }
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
            c.book
                .checked_depth_key(c.time, self.state.consumed.get(symbol).map(|entry| entry.0))
                .map_err(|e| format!("{symbol} {e}"))?;
            if !self.hedge
                && self.state.index(&leg_key(symbol, 1)).is_ok()
                && self.state.index(&leg_key(symbol, -1)).is_ok()
            {
                return Err(format!("{symbol} 存在双向持仓，不能按单向模式计算"));
            }
        }
        for leg in &self.state.ledger.legs {
            let key = &leg.data.key;
            let c = self
                .contracts
                .get(&leg.symbol)
                .ok_or_else(|| format!("缺少 {} 持仓行情", leg.symbol))?;
            if leg.data.time > c.time
                || !aligned(leg.position.qty, c.step)
                || leg.data.mark <= 0.
                || leg.data.isolated.is_some() != c.isolated
            {
                return Err(format!("{key} 持仓、行情时间或保证金模式与上次账本不一致"));
            }
            if !leg.data.day.is_empty()
                && c.day != leg.data.day
                && !c
                    .events
                    .iter()
                    .any(|e| e.time > leg.data.time && (e.settlement || e.delivery))
            {
                return Err(format!("{key} 跨交易日缺少结算事件"));
            }
        }
        Ok(())
    }

    fn apply_consumed(state: &State, contracts: &mut Contracts) {
        // 同一盘口只使用上轮剩余深度，标记价和资金费仍按行情时间推进。
        for (name, (key, bought, sold)) in &state.consumed {
            if let Some(c) = contracts
                .get_mut(name)
                .filter(|c| c.book.depth_key(c.time) == *key)
            {
                for (buy, qty) in [(true, *bought), (false, *sold)] {
                    c.book.restore(buy, qty, c.step);
                }
            }
        }
    }

    fn advance(&mut self) -> Option<Risk> {
        Self::apply_consumed(&self.state, &mut self.contracts);
        if self.contracts.values().any(|c| !c.events.is_empty()) {
            self.replay_events();
        }
        for leg in &mut self.state.ledger.legs {
            let c = &self.contracts[&leg.symbol];
            leg.data.mark = c.mark;
            leg.data.time = c.time;
            leg.data.day.clone_from(&c.day);
        }
        self.liquidate()
    }

    fn replay_events(&mut self) {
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
        for events in timeline.into_values() {
            let mut updated = Vec::new();
            for (symbol, event) in events {
                if !self.event(&symbol, &event) {
                    continue;
                }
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
    }

    fn event(&mut self, symbol: &str, event: &Event) -> bool {
        let c = &self.contracts[symbol];
        let mut updated = false;
        // 保留原账本的 LONG、SHORT 处理顺序，不为单个事件扫描全部合约。
        for sign in [1, -1] {
            let key = leg_key(symbol, sign);
            let Ok(index) = self.state.index(&key) else {
                continue;
            };
            let leg = &self.state.ledger.legs[index];
            if leg.data.time >= event.time {
                continue;
            }
            updated = true;
            // 只有逐仓资金费需要比较账户可用资金与应付金额。
            let available = if event.funding != 0. && leg.data.isolated.is_some() {
                self.risk().available.max(0.)
            } else {
                0.
            };
            let leg = &mut self.state.ledger.legs[index];
            leg.data.mark = event.mark;
            leg.data.time = event.time;
            let payment = leg.position.qty * leg.sign as f64 * event.mark * c.unit * event.funding;
            self.report.funding += payment;
            self.state.ledger.balance -= payment;
            if let Some(balance) = &mut leg.data.isolated {
                *balance -= (payment - available).max(0.);
            }
            let mut variation = 0.;
            if event.settlement || event.delivery {
                variation = self.state.ledger.settle(index, event.mark, c.unit);
                let leg = &mut self.state.ledger.legs[index];
                self.report.settlement += variation;
                if let Some(balance) = &mut leg.data.isolated {
                    *balance += variation;
                }
            }
            if event.delivery {
                let leg = &self.state.ledger.legs[index];
                let fee =
                    leg.position.qty * (c.close_ratio * event.mark * c.unit + c.close_per_lot);
                self.state.ledger.balance -= fee;
                self.report.fee += fee;
                self.state.ledger.legs.remove(index);
            }
            if payment != 0. || event.settlement || event.delivery {
                self.report.events.push(AccountEvent::Settlement {
                    key,
                    time: event.time,
                    mark: event.mark,
                    funding: payment,
                    settlement: variation,
                    delivery: event.delivery,
                });
            }
        }
        updated
    }

    // 未触发强平时，最后一次风险检查可直接作为本轮估值。
    fn liquidate(&mut self) -> Option<Risk> {
        let risk = self.risk();
        if risk.cross_equity > risk.cross_maintenance
            && self.state.ledger.legs.iter().all(|l| {
                !l.data.pending
                    && l.data.isolated.is_none_or(|v| {
                        let c = &self.contracts[&l.symbol];
                        v + leg_pnl(l, c) > c.maintenance(l)
                    })
            })
        {
            return Some(risk);
        }
        let mut keys: Vec<_> = self
            .state
            .ledger
            .legs
            .iter()
            .map(|l| l.data.key.clone())
            .collect();
        let cost = |k: &String| {
            let leg = self.state.get(k).unwrap();
            self.contracts[&leg.symbol].maintenance(leg)
        };
        keys.sort_by(|a, b| cost(b).total_cmp(&cost(a)));
        for key in keys {
            self.reduce_risk(&key);
        }
        None
    }

    // 高档位先减至下一档，按实际成交和费用重算风险；无法成交则保留待平仓位。
    fn reduce_risk(&mut self, key: &str) {
        while let Ok(index) = self.state.index(key) {
            let leg = &self.state.ledger.legs[index];
            let c = &self.contracts[&leg.symbol];
            let (balance, maintenance) = match leg.data.isolated {
                Some(value) => (value + leg_pnl(leg, c), c.maintenance(leg)),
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
            if !leg.data.pending && !unsafe_margin {
                break;
            }
            self.report.liquidated = true;
            let qty = leg.position.qty;
            let unit = leg.data.mark * c.unit;
            let remaining = c
                .tiers
                .iter()
                .rev()
                .find(|t| t.cap < unit * qty - c.step * unit * 1e-7)
                .map_or(0., |t| lots(t.cap / unit, c.step));
            let mark = leg.data.mark;
            let time = leg.data.time;
            if !leg.data.pending {
                self.report.events.push(AccountEvent::Liquidation {
                    key: key.to_owned(),
                    time,
                    mark,
                    balance,
                    maintenance,
                    forced: true,
                });
            }
            self.execute(index, qty - remaining, false, true);
            let Ok(index) = self.state.index(key) else {
                break;
            };
            let after = &mut self.state.ledger.legs[index];
            // 盘口只够部分成交时，继续完成本档减仓，不能因风险暂时回落丢掉余量。
            after.data.pending = after.position.qty > remaining;
            if after.position.qty >= qty {
                break;
            }
        }
    }

    fn open_allowed(&self, leg: &Leg) -> bool {
        let c = &self.contracts[&leg.symbol];
        let gross = if self.hedge && (c.max_position.is_some() || !c.tiers.is_empty()) {
            let opposite = leg_key(&leg.symbol, -leg.sign);
            leg.position.qty + self.state.get(&opposite).map_or(0., |v| v.position.qty)
        } else {
            leg.position.qty
        };
        let value = gross * c.mark * c.unit;
        if c.max_position.is_some_and(|max| gross > max)
            || c.tier(value)
                .is_some_and(|tier| value > tier.cap || tier.leverage * c.long_ratio < 1. - 1e-10)
        {
            return false;
        }
        let risk = self.risk();
        let own = leg
            .data
            .isolated
            .is_none_or(|v| v + leg_pnl(leg, c) > c.maintenance(leg));
        own && risk.available >= -1e-8 && risk.cross_equity + 1e-8 >= risk.cross_maintenance
    }

    fn execute(&mut self, index: usize, want: f64, open: bool, forced: bool) {
        let old = &self.state.ledger.legs[index];
        let key = &old.data.key;
        let c = &self.contracts[&old.symbol];
        let buy = (old.sign > 0) == open;
        let size = lots(want.min(c.max_qty.unwrap_or(want)), c.step);
        let plan = c.book.plan(buy, size, c.step, !forced);
        let (qty, price) = c.book.average(buy, &plan, c.step);
        if qty <= 0. || (open && (qty < c.min_qty || qty * c.mark * c.unit < c.min_value)) {
            if !forced {
                self.report.waiting_depth = qty <= 0.
                    && size > 0.
                    && (!open || (want >= c.min_qty && want * c.mark * c.unit >= c.min_value));
                self.report
                    .issues
                    .push(format!("{key} 对手盘不足或未达到最小委托"));
            }
            return;
        }
        let (fee, today) = c.charge(old, qty, price, open);
        let before = old.position;
        let isolated = old.data.isolated;
        let wallet = self.state.ledger.balance;
        // 多档成交的浮点求和可能比总仓多一个尾差。
        let (size, offset) = if open {
            (
                qty,
                Offset::Open {
                    today: !c.day.is_empty(),
                },
            )
        } else {
            (
                qty.min(before.qty),
                Offset::Close {
                    today: today.min(before.today).min(before.qty),
                },
            )
        };
        let mut penalty = 0.;
        let Some(realized) = self
            .state
            .ledger
            .apply(index, size, price, offset, c.unit, |pnl| {
                if forced && isolated.is_none_or(|v| v + pnl - fee > 0.) {
                    penalty = qty * price * c.unit * c.liquidation_fee;
                }
                pnl - fee - penalty
            })
        else {
            let key = &self.state.ledger.legs[index].data.key;
            self.report
                .issues
                .push(format!("{key} 平仓数量与今昨仓不一致"));
            return;
        };
        let next = &mut self.state.ledger.legs[index];
        if open {
            if let Some(balance) = &mut next.data.isolated {
                *balance += c.margin(next.sign, qty, price);
            }
            if !self.open_allowed(&self.state.ledger.legs[index]) {
                let leg = &mut self.state.ledger.legs[index];
                leg.position = before;
                leg.data.isolated = isolated;
                self.state.ledger.balance = wallet;
                self.report
                    .issues
                    .push(format!("{} 可用资金不足或超过持仓及杠杆限制", leg.data.key));
                return;
            }
        } else {
            let shortfall = release_margin(next, qty, before.qty, realized - fee - penalty, forced);
            self.report.shortfall += shortfall;
            self.state.ledger.balance += shortfall;
        }
        let leg = &self.state.ledger.legs[index];
        let key = &leg.data.key;
        let c = self.contracts.get_mut(&leg.symbol).unwrap();
        c.book.consume(buy, plan, c.step);
        if leg.data.time == c.time {
            let entry = self.state.consumed.entry(leg.symbol.clone()).or_default();
            let key = c.book.depth_key(c.time);
            if entry.0 != key {
                *entry = (key, 0., 0.);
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
        self.report.fills.push(FillRecord {
            key: key.to_owned(),
            time: leg.data.time,
            open,
            forced,
            quantity: qty,
            price,
            close_today: today,
            fee,
            penalty,
            pnl: realized,
            slippage: (price - leg.data.mark) * qty * c.unit * if buy { 1. } else { -1. },
        });
        if qty + c.step * 1e-7 < want && !forced {
            self.report.issues.push(format!("{key} 未全部成交"));
        }
        if leg.position.qty < c.step * 0.5 {
            self.state.ledger.legs.remove(index);
        }
    }
}

fn side_suffix(sign: i8) -> &'static str {
    if sign > 0 {
        ":LONG"
    } else {
        ":SHORT"
    }
}

fn leg_key(symbol: &str, sign: i8) -> String {
    format!("{symbol}{}", side_suffix(sign))
}

use rust_decimal::{prelude::ToPrimitive, Decimal, RoundingStrategy};

// 期初股数、目标股数、当前价。
pub type Row = (f64, f64, f64);
pub type Settlement = (&'static str, f64, f64, f64, Option<f64>, Vec<f64>);

fn money(value: Decimal) -> Decimal {
    value.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero)
}

fn decimal(value: f64) -> Option<Decimal> {
    value.to_string().parse().ok()
}

pub fn settle_follow(equity: f64, cash: f64, fee_bps: f64, rows: Vec<Row>) -> Result<Settlement> {
    let fills = rows
        .into_iter()
        .map(|(before, after, price)| (before, after, price, price))
        .collect();
    settle_stock_fills(equity, cash, fee_bps, fills)
}

/// 股票成交以实际成交价结算现金和费用，持仓统一按最新价估值。
pub fn settle_stock_fills(
    equity: f64,
    cash: f64,
    fee_bps: f64,
    rows: Vec<(f64, f64, f64, f64)>,
) -> Result<Settlement> {
    if rows.iter().any(|r| r.0 < 0.0) {
        return Err("A 股跟随账本仅支持多头起始持仓".into());
    }
    if rows.iter().any(|r| r.1 < 0.0) {
        return Ok(("long_only", equity, cash, 0.0, None, vec![]));
    }
    calculate(equity, cash, fee_bps, rows).ok_or_else(|| "跟随估值超出有效范围".into())
}

fn calculate(
    equity: f64,
    cash: f64,
    fee_bps: f64,
    rows: Vec<(f64, f64, f64, f64)>,
) -> Option<Settlement> {
    let mut change = Decimal::ZERO;
    let mut turnover = Decimal::ZERO;
    let mut exposure = Decimal::ZERO;
    let mut buying = false;
    let mut values = Vec::with_capacity(rows.len());
    for (before, after, price, mark) in rows {
        let price = decimal(price)?;
        let after = decimal(after)?;
        let trade = after.checked_sub(decimal(before)?)?.checked_mul(price)?;
        buying |= trade > Decimal::ZERO;
        turnover = turnover.checked_add(trade.abs())?;
        change = change.checked_sub(trade)?;
        let value = money(after.checked_mul(decimal(mark)?)?);
        exposure = exposure.checked_add(value)?;
        values.push(value.to_f64()?);
    }
    let fee = turnover
        .checked_mul(decimal(fee_bps)?)?
        .checked_div(Decimal::from(10000))?;
    let fee = money(fee);
    let net = change.checked_sub(fee)?;
    let balance = decimal(cash)?.checked_add(net)?;
    let balance = money(balance);
    if buying && balance < Decimal::ZERO {
        return Some(("insufficient_cash", equity, cash, 0.0, None, vec![]));
    }
    let nav = balance.checked_add(exposure)?;
    Some((
        "settled",
        nav.to_f64()?,
        balance.to_f64()?,
        fee.to_f64()?,
        Some(exposure.to_f64()?),
        values,
    ))
}

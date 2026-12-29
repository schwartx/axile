use crate::exchange::value;
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
pub const SCALE: i64 = 1_000_000;
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Quote {
    pub time_us: i64,
    pub seq: u64,
    pub bids: Vec<[i64; 2]>,
    pub asks: Vec<[i64; 2]>,
    pub valid_until_us: Option<i64>,
    #[serde(default)]
    pub volume_units: Option<i64>,
    #[serde(default)]
    pub last_price_units: Option<i64>,
    #[serde(default)]
    pub turnover_units: Option<i64>,
}
impl Quote {
    pub fn validate_for(&self, tick: i64, step: i64) -> Result<()> {
        self.validate()?;
        ensure!(tick > 0 && step > 0, "无效最小价位或数量步长");
        for level in self.bids.iter().chain(&self.asks) {
            ensure!(level[0] % tick == 0, "盘口价格不符合最小价位");
            ensure!(
                value(level[0], step)? > 0,
                "单步成交金额低于现金精度，请调整数量步长"
            );
        }
        Ok(())
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(self.time_us >= 0 && self.seq > 0, "行情时间或序号无效");
        ensure!(
            !self.bids.is_empty()
                && !self.asks.is_empty()
                && self.bids.len() <= 100
                && self.asks.len() <= 100,
            "必须提供有界双边盘口"
        );
        ensure!(
            self.bids.iter().chain(&self.asks).all(|p| p[0] > 0
                && p[1] >= 0
                && p[0] <= 9_007_199_254_740_991
                && p[1] <= 9_007_199_254_740_991),
            "无效盘口价量"
        );
        ensure!(
            self.bids.windows(2).all(|p| p[0][0] > p[1][0])
                && self.asks.windows(2).all(|p| p[0][0] < p[1][0]),
            "盘口档位无序"
        );
        ensure!(
            self.bids[0][1] > 0 && self.asks[0][1] > 0,
            "买一和卖一数量必须为正"
        );
        ensure!(self.bids[0][0] < self.asks[0][0], "盘口交叉或锁定");
        ensure!(
            self.last_price_units
                .is_none_or(|v| (1..=9_007_199_254_740_991).contains(&v))
                && self
                    .turnover_units
                    .is_none_or(|v| (0..=9_007_199_254_740_991).contains(&v)),
            "成交价或成交额无效"
        );
        ensure!(
            self.valid_until_us.is_none_or(|t| t >= self.time_us),
            "报价期限早于来源时间"
        );
        ensure!(
            self.volume_units
                .is_none_or(|v| (0..=9_007_199_254_740_991).contains(&v)),
            "成交量无效"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Buy,
    Sell,
}
impl Side {
    pub fn name(&self) -> &'static str {
        if *self == Self::Buy {
            "buy"
        } else {
            "sell"
        }
    }
}

// 按盘口原顺序分配整数步数。试算不改深度，账户接受成交后才扣减。
pub(crate) fn sweep<P: PartialOrd + Copy>(
    levels: impl Iterator<Item = (P, i64)>,
    mut remaining: i64,
    lower: Option<P>,
    upper: Option<P>,
) -> Vec<(usize, i64)> {
    let mut plan = Vec::new();
    for (index, (price, size)) in levels.enumerate() {
        if remaining == 0 {
            break;
        }
        if size <= 0 || lower.is_some_and(|p| price < p) || upper.is_some_and(|p| price > p) {
            continue;
        }
        let taken = remaining.min(size);
        plan.push((index, taken));
        remaining -= taken;
    }
    plan
}

type Depth = Vec<(f64, f64)>;
#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Book {
    bids: Depth,
    asks: Depth,
    lower: f64,
    upper: f64,
    order_limit: Option<f64>,
    depth_id: Option<i64>,
}

pub(crate) fn lots(value: f64, step: f64) -> f64 {
    quantity(steps(value, step), step)
}

fn quantity(count: i64, step: f64) -> f64 {
    use rust_decimal::Decimal;
    // Convert the aggregate step count once, without rounding each level into the total.
    step.to_string()
        .parse::<Decimal>()
        .ok()
        .filter(|v| !v.is_zero())
        .and_then(|v| v.checked_mul(Decimal::from(count)))
        .and_then(|v| v.to_string().parse().ok())
        .unwrap_or(count as f64 * step)
}

fn steps(value: f64, step: f64) -> i64 {
    let units = value / step;
    let count = if (units.round() - units).abs() < 1e-8 {
        units.round()
    } else {
        units.floor()
    };
    count as i64
}

pub(crate) fn aligned(value: f64, step: f64) -> bool {
    ((value / step).round() - value / step).abs() < 1e-7
}

impl Book {
    // 已用深度的旧三元组用正时间戳作键。负数保留给原生更新号，避免两者碰撞。
    pub(crate) fn depth_key(&self, time: i64) -> i64 {
        self.depth_id.map_or(time, |id| -id)
    }

    /// 有更新号时只比较盘口编号，否则沿用行情时间。两种来源的键不能混用。
    pub fn checked_depth_key(&self, time: i64, previous: Option<i64>) -> Result<i64> {
        ensure!(
            time > 0 && self.depth_id.is_none_or(|id| id > 0),
            "盘口标识无效"
        );
        let key = self.depth_key(time);
        if let Some(old) = previous {
            if key < 0 && old < 0 {
                ensure!(key <= old, "盘口更新编号回退");
            } else if key > 0 && old > 0 {
                ensure!(key >= old, "盘口时间回退");
            }
        }
        Ok(key)
    }

    pub(crate) fn validate(&self, tick: Option<f64>) -> bool {
        let valid = |levels: &Depth, direction: f64| {
            levels
                .iter()
                .all(|&(p, q)| p > 0. && q > 0. && tick.is_none_or(|t| aligned(p, t)))
                && levels
                    .windows(2)
                    .all(|a| direction * (a[1].0 - a[0].0) > 0.)
        };
        self.depth_id.is_none_or(|id| id > 0)
            && valid(&self.bids, -1.)
            && valid(&self.asks, 1.)
            && !matches!((self.bids.first(), self.asks.first()), (Some(b),Some(a)) if b.0>=a.0)
    }

    pub(crate) fn plan(
        &self,
        buy: bool,
        requested: f64,
        step: f64,
        ordinary: bool,
    ) -> Vec<(usize, i64)> {
        let side = if buy { &self.asks } else { &self.bids };
        let levels = side.iter().map(|&(p, q)| (p, steps(q, step)));
        let mut lower = self.lower;
        let mut upper = (self.upper > 0.).then_some(self.upper);
        // 恢复已用深度和风险强平不受本次委托限价约束。
        if let Some(limit) = self.order_limit.filter(|_| ordinary) {
            if buy {
                upper = Some(upper.map_or(limit, |p| p.min(limit)));
            } else {
                lower = lower.max(limit);
            }
        }
        sweep(levels, steps(requested, step), Some(lower), upper)
    }
    pub(crate) fn restore(&mut self, buy: bool, used: f64, step: f64) {
        let plan = self.plan(buy, used, step, false);
        self.consume(buy, plan, step);
    }

    /// 股票撮合只试算本次可成交量。持久化成功后由柜台记入已用深度。
    pub fn stock_orders(mut self, buy: bool, used: f64) -> impl FnMut(f64) -> (f64, f64) {
        self.restore(buy, used, 1.);
        move |requested| {
            let plan = self.plan(buy, requested, 1., true);
            let fill = self.average(buy, &plan, 1.);
            self.consume(buy, plan, 1.);
            fill
        }
    }

    pub(crate) fn average(&self, buy: bool, plan: &[(usize, i64)], step: f64) -> (f64, f64) {
        let side = if buy { &self.asks } else { &self.bids };
        if let [(i, q)] = plan {
            return (quantity(*q, step), side[*i].0);
        }
        let mut amount = 0.;
        let mut filled = 0_i64;
        for &(i, q) in plan {
            amount += q as f64 * side[i].0;
            filled += q;
        }
        (
            quantity(filled, step),
            if filled > 0 {
                amount / filled as f64
            } else {
                0.
            },
        )
    }
    pub(crate) fn consume(&mut self, buy: bool, plan: Vec<(usize, i64)>, step: f64) {
        let side = if buy { &mut self.asks } else { &mut self.bids };
        for (i, q) in plan {
            side[i].1 -= quantity(q, step);
        }
    }
}

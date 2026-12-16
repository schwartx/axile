//! 在同一次账本借用内规划期货开平腿，不预占持仓。
use crate::Account;

pub type Quantities = (f64, f64);
pub type TargetLeg = (bool, &'static str, Quantities);
pub type TargetPlan = (f64, Quantities, Vec<TargetLeg>);
pub type CloseLeg = (f64, &'static str);

#[derive(Default)]
struct Side {
    qty: f64,
    today: f64,
    frozen: f64,
}

impl Side {
    fn check_close_volume(&self, volume: f64) -> Result<(), &'static str> {
        if volume > self.qty - self.frozen {
            return Err("平仓量超过可用持仓");
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct FuturesPosition {
    long: Side,
    short: Side,
}

impl Account {
    pub fn futures(
        &self,
        symbol: &str,
        only_long: Option<bool>,
    ) -> Result<FuturesPosition, &'static str> {
        let book = self
            .readable_book(Some(symbol))
            .ok_or("账户持仓与成交尚未核清")?;
        let mut result = FuturesPosition::default();
        for leg in &book.legs {
            let long = leg.sign > 0;
            if leg.symbol != symbol || only_long.is_some_and(|side| side != long) {
                continue;
            }
            let p = &leg.position;
            if p.qty == 0. {
                continue;
            }
            let today = p.today.ok_or("缺少今昨持仓拆分")?;
            let frozen = leg.data.frozen_volume();
            if p.qty.fract() != 0. || today.fract() != 0. || !(0.0..=p.qty).contains(&today) {
                return Err("今昨仓明细缺失或不一致，拒绝猜测平仓标志");
            }
            if frozen.fract() != 0. || !(0.0..=p.qty).contains(&frozen) {
                return Err("可用持仓数量无效");
            }
            let side = if long {
                &mut result.long
            } else {
                &mut result.short
            };
            side.qty += p.qty;
            side.today += today;
            side.frozen += frozen;
        }
        Ok(result)
    }
}

impl FuturesPosition {
    pub fn quantities(&self, allow_frozen: bool) -> Result<Quantities, &'static str> {
        if !allow_frozen && (self.long.frozen > 0. || self.short.frozen > 0.) {
            return Err("持仓存在冻结量，拒绝规划锁仓或解锁");
        }
        Ok((self.long.qty, self.short.qty))
    }

    pub fn plan(&self, target: f64, clear: bool) -> Result<TargetPlan, &'static str> {
        if clear && target != 0. {
            return Err("清仓目标必须为零");
        }
        let (mut long, mut short) = self.quantities(clear)?;
        let start = long - short;
        // 有今仓时保护整个方向，避免解锁触发平今计费。
        let targets = if clear {
            (0., 0.)
        } else {
            let keep_long = if self.long.today > 0. { long } else { 0. };
            let keep_short = if self.short.today > 0. { short } else { 0. };
            let goal = keep_long.max(target + keep_short);
            (goal, goal - target)
        };
        let mut legs = Vec::new();
        for (buy, qty, offset) in [
            (false, long - targets.0, "close"),
            (true, short - targets.1, "close"),
            (true, targets.0 - long, "open"),
            (false, targets.1 - short, "open"),
        ] {
            if qty > 0. {
                if buy == (offset == "open") {
                    long = targets.0;
                } else {
                    short = targets.1;
                }
                legs.push((buy, offset, (long, short)));
            }
        }
        Ok((start, targets, legs))
    }

    fn closing(&self, sell: bool) -> &Side {
        if sell {
            &self.long
        } else {
            &self.short
        }
    }

    pub fn validate_order(
        &self,
        sell: bool,
        volume: f64,
        close: bool,
        protect_today: bool,
    ) -> Result<(), &'static str> {
        self.quantities(close)?;
        if !close {
            return Ok(());
        }
        let side = self.closing(sell);
        if protect_today && side.today > 0. {
            return Err("待平方向出现今仓，停止解锁并等待重新规划");
        }
        side.check_close_volume(volume)
    }

    pub fn split_close(
        &self,
        sell: bool,
        volume: f64,
        today_first: bool,
    ) -> Result<Vec<CloseLeg>, &'static str> {
        let side = self.closing(sell);
        if side.frozen > 0. {
            return Err("持仓存在冻结量，无法安全分配今昨平仓");
        }
        side.check_close_volume(volume)?;
        let mut candidates = [
            (side.qty - side.today, "close_yesterday"),
            (side.today, "close_today"),
        ];
        if today_first {
            candidates.reverse();
        }
        let mut remaining = volume;
        let mut plan = Vec::with_capacity(2);
        for (available, offset) in candidates {
            let quantity = remaining.min(available);
            if quantity > 0. {
                plan.push((quantity, offset));
                remaining -= quantity;
            }
        }
        Ok(plan)
    }
}

//! 在同一次账本借用内规划期货开平腿，不预占持仓。
use crate::{Account, Holding, Leg};

pub type Quantities = (f64, f64);
pub type TargetLeg = (bool, &'static str, Quantities);
pub type TargetPlan = (f64, Quantities, Vec<TargetLeg>);
pub type CloseLeg = (f64, &'static str);

#[derive(Default)]
struct Side {
    qty: f64,
    today: f64,
    frozen: f64,
    frozen_today: f64,
    frozen_yesterday: f64,
}

impl Side {
    fn available_split(&self) -> Result<(f64, f64), &'static str> {
        let today = self.today - self.frozen_today;
        let yesterday = self.qty - self.today - self.frozen_yesterday;
        if self.frozen != self.frozen_today + self.frozen_yesterday || today < 0. || yesterday < 0.
        {
            return Err("冻结量无法与今昨平仓委托核对");
        }
        Ok((today, yesterday))
    }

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
        let legs = self
            .readable_legs(Some(symbol))
            .ok_or("账户持仓与成交尚未核清")?;
        let mut result = FuturesPosition::default();
        for leg in legs {
            let long = leg.sign > 0;
            if only_long.is_some_and(|side| side != long) {
                continue;
            }
            result.add_leg(leg)?;
        }
        if result.long.frozen > 0. || result.short.frozen > 0. {
            for ((s, _), entity) in &self.orders {
                if s != symbol {
                    continue;
                }
                let order = entity.read();
                let (Some(sign), Some(today)) = (order.close, order.close_today) else {
                    continue;
                };
                let side = if sign > 0 {
                    &mut result.long
                } else {
                    &mut result.short
                };
                if today {
                    side.frozen_today += order.frozen();
                } else {
                    side.frozen_yesterday += order.frozen();
                }
            }
        }
        Ok(result)
    }
}

impl FuturesPosition {
    pub(crate) fn add_leg(&mut self, leg: &Leg<Holding>) -> Result<(), &'static str> {
        let p = &leg.position;
        if p.qty == 0. {
            return Ok(());
        }
        let today = p.today.ok_or("缺少今昨持仓拆分")?;
        let frozen = leg.data.frozen_volume();
        if p.qty.fract() != 0. || today.fract() != 0. || !(0.0..=p.qty).contains(&today) {
            return Err("今昨仓明细缺失或不一致，拒绝猜测平仓标志");
        }
        if frozen.fract() != 0. || !(0.0..=p.qty).contains(&frozen) {
            return Err("可用持仓数量无效");
        }
        let side = if leg.sign > 0 {
            &mut self.long
        } else {
            &mut self.short
        };
        side.qty += p.qty;
        side.today += today;
        side.frozen += frozen;
        Ok(())
    }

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

    pub fn validate_split(&self, sell: bool, volume: f64, today: bool) -> Result<(), &'static str> {
        let side = self.closing(sell);
        let (td, yd) = side.available_split()?;
        let available = if today { td } else { yd };
        if volume > available {
            return Err("今昨仓已变化，需重新规划平仓");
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
        side.check_close_volume(volume)?;
        let (td, yd) = side.available_split()?;
        let mut candidates = [(yd, "close_yesterday"), (td, "close_today")];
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

/// 月份合约的品种前缀。保留原生大小写；品种归属由调用方的目录决定。
pub fn contract_prefix(local: &str) -> Option<&str> {
    let prefix = local.trim_end_matches(|c: char| c.is_ascii_digit());
    (!prefix.is_empty() && matches!(local.len() - prefix.len(), 3 | 4)).then_some(prefix)
}

pub fn product(symbol: &str) -> Option<String> {
    contract_prefix(symbol.rsplit('.').next()?)
        .filter(|code| code.bytes().all(|b| b.is_ascii_alphabetic()))
        .map(str::to_ascii_uppercase)
}

pub struct Policy {
    pub split: bool,
    pub product: Option<String>,
    pub custom: Option<String>,
    pub preset: Option<&'static str>,
    pub fallback: String,
}

pub type CloseDecision = (Option<String>, String, &'static str, Vec<CloseLeg>);
pub fn plan_close(
    ledger: &crate::resident::Resident,
    symbol: &str,
    sell: bool,
    volume: f64,
    policy: &Policy,
) -> Result<CloseDecision, String> {
    let product = policy.product.clone();
    if !volume.is_finite() || volume <= 0. {
        return Err(format!("{symbol}: 平仓量必须是有限正数"));
    }
    let (priority, source) = match (
        policy.custom.clone(),
        policy.preset,
        policy.fallback.clone(),
    ) {
        (Some(p), _, _) => (p, "override"),
        (_, Some(p), _) => (p.to_owned(), "preset"),
        (_, _, p) => (p, "default"),
    };
    if !matches!(priority.as_str(), "today_first" | "yesterday_first") {
        return Err("无效的平仓顺序".into());
    }
    if !policy.split {
        let (_, _, _, long, short) = ledger
            .position_quantities(symbol)
            .map_err(|_| format!("{symbol}: 账户持仓与成交尚未核清"))?;
        if volume > if sell { long } else { short } {
            return Err(format!("{symbol}: 平仓量超过可用持仓"));
        }
        return Ok((product, priority, "exchange", vec![(volume, "close")]));
    }
    let legs = ledger
        .account
        .futures(symbol, Some(sell))
        .and_then(|p| p.split_close(sell, volume, priority == "today_first"))
        .map_err(|e| format!("{symbol}: {e}"))?;
    let source = if product.is_some() {
        source
    } else {
        "exchange"
    };
    Ok((product, priority, source, legs))
}

pub fn single_offset(
    ledger: &crate::resident::Resident,
    symbol: &str,
    sell: bool,
    volume: f64,
    policy: &Policy,
) -> Result<&'static str, String> {
    let (_, _, _, legs) = plan_close(ledger, symbol, sell, volume, policy)?;
    match legs.as_slice() {
        [(_, offset)] => Ok(*offset),
        _ => Err("平仓涉及今昨两类持仓，请通过执行引擎拆单".into()),
    }
}

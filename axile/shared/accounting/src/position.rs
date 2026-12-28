use crate::{notional, pnl, sizing::add_quantity};

// 快照给出金额，逐笔成交给出价格与手数。乘数未到时分别保留两部分。
#[derive(Clone, Copy, Default)]
struct Cost {
    amount: f64,
    lots: f64,
}

impl Cost {
    fn priced(lots: f64) -> Self {
        Self { amount: 0., lots }
    }

    fn value(self, unit: f64) -> f64 {
        self.amount + self.lots * unit
    }

    fn fraction(self, ratio: f64) -> Self {
        Self {
            amount: self.amount * ratio,
            lots: self.lots * ratio,
        }
    }

    fn less(self, other: Self) -> Self {
        Self {
            amount: self.amount - other.amount,
            lots: self.lots - other.lots,
        }
    }
}

/// 钱包账本以原始均价保存。纯估值不经总成本反推均价，也不补写旧快照缺少的昨仓均价。
#[derive(Clone, Copy, Default)]
pub struct AveragePosition {
    pub qty: f64,
    pub today: f64,
    pub basis: f64,
    pub yesterday_basis: Option<f64>,
}

impl From<AveragePosition> for Position {
    #[inline]
    fn from(p: AveragePosition) -> Self {
        Self::from_average(p.qty, p.today, p.basis, p.yesterday_basis)
    }
}

impl AveragePosition {
    /// 仅用于已确定今昨归属和成本的成交或结算。
    pub(crate) fn update(&mut self, p: Position) {
        self.qty = p.qty;
        self.today = p.today.expect("模拟已确定平今手数");
        if let Some(basis) = p.average(Some(1.)) {
            self.basis = basis;
        }
        self.yesterday_basis = if self.today > 0. {
            p.yesterday_price(1.)
        } else {
            None
        };
    }
}

pub struct Snapshot {
    pub qty: f64,
    pub today: f64,
    pub cost: Option<f64>,
    pub previous_settlement: Option<f64>,
    pub price: Option<f64>,
    pub profit: Option<f64>,
}

/// 单一合约、单一方向。reference 包含已平仓的价差，独立于剩余持仓成本。
#[derive(Clone, Copy)]
pub struct Position {
    pub qty: f64,
    pub today: Option<f64>,
    cost: Option<Cost>,
    yesterday: Option<Cost>,
    reference: Option<Cost>,
}

impl Position {
    pub fn from_snapshot(s: Snapshot, sign: i8) -> Self {
        let cost = s.cost.map(|amount| Cost { amount, lots: 0. });
        let yesterday = if s.today == 0. {
            cost
        } else if s.today == s.qty {
            Some(Cost::default())
        } else {
            s.previous_settlement
                .map(|price| Cost::priced((s.qty - s.today) * price))
        };
        let reference = s.price.map(|p| Cost::priced(p * s.qty)).or_else(|| {
            Some(Cost {
                amount: s.cost? + f64::from(sign) * s.profit?,
                lots: 0.,
            })
        });
        Self {
            qty: s.qty,
            today: Some(s.today),
            cost,
            yesterday,
            reference,
        }
    }

    /// 旧模拟账本只有合并均价，缺少昨仓均价时保留原有分摊口径。
    #[inline]
    pub fn from_average(qty: f64, today: f64, average: f64, previous: Option<f64>) -> Self {
        let cost = Some(Cost::priced(qty * average));
        Self {
            qty,
            today: Some(today),
            cost,
            yesterday: Some(Cost::priced((qty - today) * previous.unwrap_or(average))),
            reference: cost,
        }
    }

    #[inline]
    pub fn cost(&self, unit: Option<f64>) -> Option<f64> {
        let cost = self.cost?;
        if cost.lots == 0. {
            return Some(cost.amount);
        }
        Some(cost.value(unit?))
    }

    #[inline]
    pub fn average(&self, unit: Option<f64>) -> Option<f64> {
        let cost = self.cost?;
        if self.qty == 0. {
            return None;
        }
        let amount = if cost.amount == 0. {
            0.
        } else {
            cost.amount / unit?
        };
        Some((cost.lots + amount) / self.qty)
    }

    pub fn yesterday_price(&self, unit: f64) -> Option<f64> {
        let qty = self.qty - self.today?;
        if qty <= 0. {
            return None;
        }
        Some(self.yesterday?.value(unit) / (qty * unit))
    }

    #[inline]
    pub fn change(&self, sign: i8, price: f64, unit: f64) -> Option<f64> {
        Some(pnl(
            sign,
            notional(self.qty, price, unit),
            self.reference?.value(unit),
        ))
    }

    #[inline]
    pub fn unrealized(&self, sign: i8, price: f64, unit: f64) -> Option<f64> {
        Some(pnl(
            sign,
            notional(self.qty, price, unit),
            self.cost(Some(unit))?,
        ))
    }

    pub fn open(&mut self, qty: f64, price: f64, today: bool) {
        self.qty = add_quantity(self.qty, qty);
        let lots = qty * price;
        if today {
            if let Some(n) = &mut self.today {
                *n = add_quantity(*n, qty);
            }
        } else if let Some(cost) = &mut self.yesterday {
            cost.lots += lots;
        }
        if let Some(cost) = &mut self.cost {
            cost.lots += lots;
        }
        if let Some(reference) = &mut self.reference {
            reference.lots += lots;
        }
    }

    fn remove(&mut self, qty: f64, today: f64) -> Option<Cost> {
        let old = self.qty - self.today?;
        let yesterday = self.yesterday?;
        let cost = self.cost?;
        let remaining_old = if old > 0. {
            yesterday.fraction((old - (qty - today)).max(0.) / old)
        } else {
            yesterday
        };
        let mut remaining = remaining_old;
        if self.today? > 0. {
            let current = cost
                .less(yesterday)
                .fraction((self.today? - today) / self.today?);
            remaining.amount += current.amount;
            remaining.lots += current.lots;
        }
        self.yesterday = Some(remaining_old);
        Some(remaining)
    }

    /// today 为实际平今手数。无法区分混仓时仅保留总手数和相对快照的权益变化。
    pub fn close(&mut self, qty: f64, price: f64, today: Option<f64>) -> bool {
        use crate::execution::same_fill;
        // Decimal fills may straddle the remaining quantity by a few ULPs.
        // Keep tiny positions distinct from zero, including each inventory bucket.
        let snap = |value: f64, held: f64| if same_fill(value, held) { held } else { value };
        if !qty.is_finite() || today.is_some_and(|v| !v.is_finite()) {
            return false;
        }
        let qty = snap(qty, self.qty);
        if qty <= 0. || qty > self.qty {
            return false;
        }
        if let (Some(held), Some(n)) = (self.today, today) {
            let n = snap(n, held);
            if n < 0.
                || (n > qty && !same_fill(n, qty))
                || n > held
                || (qty - n > self.qty - held && !same_fill(qty, self.qty - held + n))
            {
                return false;
            }
            self.cost = self.remove(qty, n);
            self.today = Some(add_quantity(held, -n).min(add_quantity(self.qty, -qty)));
        } else {
            self.today = None;
            self.cost = None;
            self.yesterday = None;
        }
        self.qty = add_quantity(self.qty, -qty);
        if let Some(reference) = &mut self.reference {
            reference.lots -= qty * price;
        }
        if self.qty == 0. {
            self.today = Some(0.);
            self.cost = Some(Cost::default());
            self.yesterday = self.cost;
        }
        true
    }

    /// 由平仓前后成本之差确定已实现损益，保留原有的今昨仓归属。
    pub(crate) fn realized(
        &self,
        next: &Self,
        sign: i8,
        qty: f64,
        price: f64,
        unit: f64,
    ) -> Option<f64> {
        Some(pnl(
            sign,
            notional(qty, price, unit),
            self.cost(Some(unit))? - next.cost(Some(unit))?,
        ))
    }

    /// 仅在收到明确结算事件时把当日损益转入钱包并滚动成本。
    pub fn settle(&mut self, sign: i8, price: f64, unit: f64) -> Option<f64> {
        let variation = self.unrealized(sign, price, unit)?;
        *self = Self::from_average(self.qty, 0., price, None);
        Some(variation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 平今若按混合均价摊销，剩余昨仓成本、已实现和未实现盈亏都会错。
    #[test]
    fn close_today_preserves_yesterday_after_restore() {
        let mut position = Position::from_average(1., 0., 100., None);
        position.open(1., 110., true);
        let average = position.average(Some(10.)).unwrap();
        let previous = position.yesterday_price(10.);
        let mut restored = Position::from_average(2., 1., average, previous);

        let before = restored;
        assert!(restored.close(1., 115., Some(1.)));
        let realized = before.realized(&restored, 1, 1., 115., 10.);

        assert_eq!(realized, Some(50.));
        assert_eq!(restored.cost(Some(10.)), Some(1000.));
        assert_eq!(restored.unrealized(1, 115., 10.), Some(150.));
    }

    // 乘数补齐前先平昨再平今，最终空仓也不可丢掉成交相对快照的盈亏。
    #[test]
    fn short_snapshot_keeps_realized_change_when_flat() {
        let mut position = Position::from_snapshot(
            Snapshot {
                qty: 2.,
                today: 1.,
                cost: Some(2100.),
                previous_settlement: Some(100.),
                price: Some(105.),
                profit: None,
            },
            -1,
        );

        assert!(position.close(1., 98., Some(0.)));
        assert_eq!(position.cost(Some(10.)), Some(1100.));
        assert!(position.close(1., 102., Some(1.)));
        assert_eq!(position.change(-1, 0., 10.), Some(100.));
    }
}

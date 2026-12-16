//! 柜台快照是权益基准。平至零的方向仍保存价差，直到新快照对齐。
use crate::{notional, AccountLedger, Leg, Mark, Offset, Position, Snapshot, Valuation};

#[derive(Default)]
pub struct Holding {
    pub unit: Option<f64>,
    pub frozen: f64,
    pub frozen_change: f64,
    pub profit: Option<f64>,
    pub expired: bool,
    /// 钱包按原币算浮盈，再换算成账户币种。零表示仅展示，不计入该钱包。
    pub wallet_rate: Option<f64>,
}

impl Holding {
    pub fn quote(&self, price: Option<f64>, unit: Option<f64>, closed: bool, valid: bool) -> Quote {
        let valid = valid && !self.expired;
        Quote {
            price: price.filter(|_| valid),
            unit: self.unit.or(unit),
            closed: closed && valid,
            valid,
            profit: self.profit.filter(|_| closed && valid),
            wallet_rate: self.wallet_rate,
        }
    }

    pub fn frozen_volume(&self) -> f64 {
        self.frozen + self.frozen_change
    }
}

pub struct Quote {
    price: Option<f64>,
    unit: Option<f64>,
    closed: bool,
    valid: bool,
    profit: Option<f64>,
    wallet_rate: Option<f64>,
}

impl Quote {
    pub fn priced(price: f64, unit: f64) -> Self {
        Self {
            price: Some(price),
            unit: Some(unit),
            closed: false,
            valid: true,
            profit: None,
            wallet_rate: None,
        }
    }
}

impl<T> Leg<T> {
    pub fn mark(&self, quote: Quote) -> Mark {
        let Quote {
            price,
            unit,
            closed,
            valid,
            profit,
            wallet_rate,
        } = quote;
        let p = &self.position;
        let flat = p.qty == 0.;
        let priced = if flat && valid { Some(0.) } else { price }.zip(unit);
        let (value, daily) = if flat {
            (Some(0.), Some(0.))
        } else {
            (
                priced.map(|(v, u)| notional(p.qty, v, u)),
                priced
                    .and_then(|(v, u)| p.unrealized(self.sign, v, u))
                    .or(profit),
            )
        };
        let change = match wallet_rate {
            Some(0.) => Some(0.),
            Some(rate) => daily.map(|pnl| pnl * rate),
            None => priced.and_then(|(v, u)| p.change(self.sign, v, u)),
        };
        Mark {
            unit,
            valid,
            closed,
            value,
            daily,
            change,
        }
    }
}

impl<T> AccountLedger<T> {
    /// 快照权益已含持仓盈亏，只加相对快照的变化。休市可单独展示柜台盈亏。
    pub fn mark<'a>(
        &'a self,
        mut quote: impl FnMut(&Leg<T>) -> Quote,
        emit: impl FnMut(&'a Leg<T>, Mark),
    ) -> Valuation {
        self.value(|leg| leg.mark(quote(leg)), emit)
    }
}

impl AccountLedger<Holding> {
    pub fn freeze(&mut self, symbol: &str, sign: i8, change: f64) -> Option<usize> {
        let index = self.index(symbol, sign)?;
        self.legs[index].data.frozen_change += change;
        Some(index)
    }

    fn index(&self, symbol: &str, sign: i8) -> Option<usize> {
        self.legs
            .iter()
            .position(|l| l.sign == sign && l.symbol == symbol)
    }

    pub fn restore(
        &mut self,
        symbol: String,
        sign: i8,
        snapshot: Snapshot,
        unit: Option<f64>,
        frozen: f64,
        expired: bool,
    ) {
        let profit = snapshot.profit;
        self.legs.push(Leg {
            symbol,
            sign,
            position: Position::from_snapshot(snapshot, sign),
            data: Holding {
                unit,
                frozen,
                profit,
                expired,
                ..Holding::default()
            },
        });
    }

    pub fn apply(
        &mut self,
        symbol: &str,
        sign: i8,
        qty: f64,
        price: f64,
        offset: Offset,
        unit: Option<f64>,
    ) -> bool {
        let index = match self.index(symbol, sign) {
            Some(i) => i,
            None if matches!(offset, Offset::Open { .. }) => {
                self.legs.push(Leg {
                    symbol: symbol.to_owned(),
                    sign,
                    position: Position::from_average(0., 0., 0., None),
                    data: Holding::default(),
                });
                self.legs.len() - 1
            }
            None => return false,
        };
        let leg = &mut self.legs[index];
        let Some(position) = leg.filled(qty, price, offset) else {
            return false;
        };
        leg.position = position;
        leg.data.profit = None;
        if let Some(unit) = unit {
            for leg in self.legs.iter_mut().filter(|l| l.symbol == symbol) {
                leg.data.unit = Some(unit);
            }
        }
        true
    }

    /// 执行起点由柜台重定成本与冻结，只核对数量和今昨分桶。
    pub fn matches(&self, target: &Self, execution: bool) -> bool {
        if self.legs.iter().filter(|l| l.position.qty > 0.).count() != target.legs.len() {
            return false;
        }
        target.legs.iter().all(|expected| {
            let Some(index) = self.index(&expected.symbol, expected.sign) else {
                return false;
            };
            let actual = &self.legs[index];
            let (a, b) = (&actual.position, &expected.position);
            if execution {
                return a.qty == b.qty && a.today == b.today;
            }
            if a.qty != b.qty
                || (a.today.is_some() && a.today != b.today)
                || actual.data.frozen_volume() != expected.data.frozen
                || (a.has_reference() && !b.has_reference())
            {
                return false;
            }
            let Some(unit) = expected.data.unit else {
                return true;
            };
            match (a.cost(Some(unit)), b.cost(Some(unit))) {
                (Some(x), Some(y)) => (x - y).abs() <= 1e-7_f64.max(1e-9 * x.abs().max(y.abs())),
                _ => true,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 缺价不可吞掉其他合约的盈亏，补价后平仓方向的价差只计入权益一次。
    #[test]
    fn partial_quotes_and_flat_legs_keep_the_snapshot_basis() {
        let mut book = AccountLedger::<Holding>::new(10000., Vec::new());
        let initial = Snapshot {
            qty: 2.,
            today: 0.,
            cost: Some(2000.),
            previous_settlement: None,
            price: Some(105.),
            profit: Some(100.),
        };
        book.restore("A".into(), 1, initial, Some(10.), 0., false);
        let open = Offset::Open { today: true };
        assert!(book.apply("B", -1, 2., 80., open, Some(10.)));
        let mut daily = Vec::new();
        let partial = book.mark(
            |leg| leg.data.quote(None, None, true, true),
            |_, mark| daily.push(mark.daily),
        );
        assert_eq!(partial.equity, None);
        assert_eq!(daily, [Some(100.), None]);

        let close = Offset::Close { today: 0. };
        assert!(book.apply("A", 1, 2., 111., close, None));
        let full = book.mark(|_| Quote::priced(76., 10.), |_, _| {});
        assert_eq!(full.equity, Some(10200.));
        assert_eq!(full.unrealized, Some(80.));
    }
}

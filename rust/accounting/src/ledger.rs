//! 每个账本只属于一个账户。持仓按合约与方向区分，渠道附加数据随持仓一起存放。
use crate::{equity, notional, AveragePosition, Holding, Position};

pub struct AccountLedger<T = Holding, P = Position> {
    pub balance: f64,
    pub legs: Vec<Leg<T, P>>,
}

pub struct Leg<T, P = Position> {
    pub symbol: String,
    pub sign: i8,
    pub position: P,
    pub data: T,
}

#[derive(Clone, Copy)]
pub struct Mark {
    pub unit: Option<f64>,
    pub valid: bool,
    pub closed: bool,
    pub value: Option<f64>,
    pub daily: Option<f64>,
    pub change: Option<f64>,
}

pub struct Valuation {
    pub equity: Option<f64>,
    pub unrealized: Option<f64>,
    pub market_value: Option<f64>,
}

impl<T, P> AccountLedger<T, P> {
    pub fn new(balance: f64, legs: Vec<Leg<T, P>>) -> Self {
        Self { balance, legs }
    }

    /// 每个方向只估值一次。缺价只影响依赖该价格的合计，其余明细照常输出。
    pub(crate) fn value<'a>(
        &'a self,
        mut mark: impl FnMut(&'a Leg<T, P>) -> Mark,
        mut emit: impl FnMut(&'a Leg<T, P>, Mark),
    ) -> Valuation {
        let (mut total, mut unrealized, mut market_value) = (Some(0.), Some(0.), Some(0.));
        for leg in &self.legs {
            let row = mark(leg);
            total = total.zip(row.change).map(|(a, b)| a + b);
            unrealized = unrealized.zip(row.daily).map(|(a, b)| a + b);
            market_value = market_value.zip(row.value).map(|(a, b)| a + b);
            emit(leg, row);
        }
        Valuation {
            equity: total.and_then(|change| equity(self.balance, change)),
            unrealized,
            market_value,
        }
    }
}

/// 成交归属由交易渠道或模拟撮合确定。
#[derive(Clone, Copy)]
pub enum Offset {
    Open { today: bool },
    Close { today: f64 },
    AutoClose { strict: bool },
}

impl<T, P: Copy + Into<Position>> Leg<T, P> {
    /// 在副本上试算，未知今昨归属时执行侧拒绝，展示侧保留数量与权益变化。
    pub fn filled(&self, qty: f64, price: f64, offset: Offset) -> Option<Position> {
        let mut p: Position = self.position.into();
        let today = match offset {
            Offset::Open { today } => {
                p.open(qty, price, today);
                return Some(p);
            }
            Offset::Close { today } => Some(today),
            Offset::AutoClose { .. } if p.today == Some(0.) => Some(0.),
            Offset::AutoClose { .. } if p.today == Some(p.qty) => Some(qty),
            Offset::AutoClose { strict: true } => return None,
            Offset::AutoClose { strict: false } => None,
        };
        p.close(qty, price, today).then_some(p)
    }
}

impl<T> AccountLedger<T, AveragePosition> {
    /// 钱包余额已含平仓损益、手续费和结算款，只加当前未实现盈亏。
    pub fn mark<'a>(
        &'a self,
        mut price: impl FnMut(&Leg<T, AveragePosition>) -> (f64, f64),
        emit: impl FnMut(&'a Leg<T, AveragePosition>, Mark),
    ) -> Valuation {
        self.value(
            |leg| {
                let (price, unit) = price(leg);
                let daily = Position::from(leg.position).unrealized(leg.sign, price, unit);
                Mark {
                    unit: Some(unit),
                    value: Some(notional(leg.position.qty, price, unit)),
                    daily,
                    change: daily,
                    valid: true,
                    closed: false,
                }
            },
            emit,
        )
    }

    /// 费用由渠道根据实际平仓损益确定。无效成交不会改变持仓和钱包。
    pub fn apply(
        &mut self,
        index: usize,
        qty: f64,
        price: f64,
        offset: Offset,
        unit: f64,
        net: impl FnOnce(f64) -> f64,
    ) -> Option<f64> {
        let leg = &mut self.legs[index];
        let next = leg.filled(qty, price, offset)?;
        let realized = match offset {
            Offset::Open { .. } => 0.,
            _ => Position::from(leg.position).realized(&next, leg.sign, qty, price, unit)?,
        };
        leg.position.update(next);
        self.balance += net(realized);
        Some(realized)
    }

    /// 只有明确的结算事件才将浮盈转入钱包并滚动成本。
    pub fn settle(&mut self, index: usize, price: f64, unit: f64) -> f64 {
        let leg = &mut self.legs[index];
        let mut position = Position::from(leg.position);
        let variation = position
            .settle(leg.sign, price, unit)
            .expect("模拟持仓已有成本");
        leg.position.update(position);
        self.balance += variation;
        variation
    }
}

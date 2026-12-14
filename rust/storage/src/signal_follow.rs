//! 信号账本只接收本轮行情和持仓，不访问交易账户。
use pyo3::{exceptions::PyValueError, prelude::*};
use rust_decimal::{prelude::ToPrimitive, Decimal, RoundingStrategy};

// 期初股数、目标股数、当前价。
type Row = (f64, f64, f64);
type Settlement = (&'static str, f64, f64, f64, Option<f64>, Vec<f64>);

fn money(value: Decimal) -> Decimal {
    value.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero)
}

fn decimal(value: f64) -> Option<Decimal> {
    value.to_string().parse().ok()
}

#[pyfunction]
pub fn settle_follow(equity: f64, cash: f64, fee_bps: f64, rows: Vec<Row>) -> PyResult<Settlement> {
    if rows.iter().any(|r| r.0 < 0.0) {
        return Err(PyValueError::new_err("A 股跟随账本仅支持多头起始持仓"));
    }
    if rows.iter().any(|r| r.1 < 0.0) {
        return Ok(("long_only", equity, cash, 0.0, None, vec![]));
    }
    calculate(equity, cash, fee_bps, rows)
        .ok_or_else(|| PyValueError::new_err("跟随估值超出有效范围"))
}

fn calculate(equity: f64, cash: f64, fee_bps: f64, rows: Vec<Row>) -> Option<Settlement> {
    let mut change = Decimal::ZERO;
    let mut turnover = Decimal::ZERO;
    let mut exposure = Decimal::ZERO;
    let mut buying = false;
    let mut values = Vec::with_capacity(rows.len());
    for (before, after, price) in rows {
        let price = decimal(price)?;
        let after = decimal(after)?;
        let trade = after.checked_sub(decimal(before)?)?.checked_mul(price)?;
        buying |= trade > Decimal::ZERO;
        turnover = turnover.checked_add(trade.abs())?;
        change = change.checked_sub(trade)?;
        let value = money(after.checked_mul(price)?);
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

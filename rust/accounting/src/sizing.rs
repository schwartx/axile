//! 规划基准、数量格点和最小可成交金额。
use crate::resident::{invalid, LedgerResult, Resident};
use rust_decimal::{prelude::ToPrimitive, Decimal};

// 渠道只提供换算所需的行情、乘数、交易单位、精度和原币门槛。
pub type Specification = (
    String,
    String,
    f64,
    f64,
    Option<f64>,
    Option<i32>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
);
pub type Size = (
    f64,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    &'static str,
);
const EXACT: &str = "COMMON.SIZING.EXACT";
const SMALL: &str = "COMMON.SIZING.BELOW_MIN_QUANTITY";
const ROUNDED: &str = "COMMON.SIZING.QUANTIZED";

fn decimal(n: f64) -> LedgerResult<Decimal> {
    n.to_string().parse().map_err(|_| invalid("价格或数量无效"))
}

pub(crate) fn below_notional(quantity: f64, price: f64, minimum: f64) -> LedgerResult<bool> {
    if minimum == 0. {
        return Ok(false);
    }
    let value = decimal(quantity)?
        .checked_mul(decimal(price)?)
        .ok_or_else(|| invalid("委托金额无效"))?;
    Ok(value < decimal(minimum)?)
}

pub fn quantize(volume: f64, step: f64) -> LedgerResult<f64> {
    let error = || invalid("数量或数量步长无效");
    let step = decimal(step)?;
    if step <= Decimal::ZERO {
        return Err(error());
    }
    let units = decimal(volume)?.checked_div(step).ok_or_else(error)?;
    let nearest = units.round();
    let whole = if (units - nearest).abs() <= Decimal::new(1, 9) {
        nearest
    } else {
        units.trunc()
    };
    whole
        .checked_mul(step)
        .and_then(|n| n.to_f64())
        .ok_or_else(error)
}

fn rounded(raw: f64, precision: i32) -> f64 {
    if precision >= 0 {
        if precision > 323 {
            return raw;
        }
        format!("{:.*}", precision as usize, raw)
            .parse()
            .unwrap_or(raw)
    } else {
        let step = 10f64.powf(-f64::from(precision));
        if step.is_infinite() {
            return 0.;
        }
        (raw / step).round_ties_even() * step
    }
}

impl Resident {
    pub fn size_target(
        &self,
        symbol: &str,
        weight: f64,
        spec: &Specification,
    ) -> LedgerResult<Size> {
        let (ref kind, ref mode, price, multiple, mut step, precision, minimum, notional, native) =
            *spec;
        let native_price = native.unwrap_or(price);
        let equity = self.cash().ok_or_else(|| invalid("缺少账户权益"))?.0;
        let (current, long, short, ..) = self.position_quantities(symbol)?;
        if weight == 0. {
            return Ok((
                equity,
                Some(0.),
                Some(0.),
                Some(current),
                step,
                None,
                None,
                None,
                "COMMON.SIZING.ZERO_TARGET",
            ));
        }
        let fixed = mode != "weight";
        let futures = matches!(kind.as_str(), "ctp" | "tq");
        if futures && mode == "quantity" && weight.fract() != 0. {
            return Err(invalid(format!("{symbol} 的目标手数必须为整数: {weight}")));
        }
        if !fixed && weight != 0. && equity < 0. {
            if kind == "linear" {
                return Err(invalid("负账户净权益不能换算非零目标权重"));
            }
            if kind == "gm" {
                return Ok((
                    equity,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    "GM.SIZING.NEGATIVE_EQUITY",
                ));
            }
        }
        let unit = (price > 0. && multiple > 0.).then_some(price * multiple);
        let raw = if mode == "delta" {
            current + weight
        } else if fixed {
            weight
        } else {
            equity * weight / unit.ok_or_else(|| invalid("价格或乘数无效"))?
        };
        if !raw.is_finite() {
            return Err(invalid("目标数量无效"));
        }
        let mut target = match kind.as_str() {
            "linear" | "units" => quantize(raw, step.ok_or_else(|| invalid("缺少数量步长"))?)?,
            "gm" => {
                let lot = step
                    .filter(|s| *s > 0.)
                    .ok_or_else(|| invalid("一手数量无效"))?;
                let lots = raw / lot;
                (if fixed { lots.trunc() } else { lots.floor() }) * lot
            }
            "tq" => raw.trunc(),
            _ => {
                if let Some(n) = precision {
                    step = Some(10f64.powf(-f64::from(n)));
                    rounded(raw, n)
                } else if let Some(lot) = step.filter(|n| *n > 1.) {
                    (raw / lot).trunc() * lot
                } else if futures {
                    raw.trunc()
                } else {
                    step = None;
                    raw
                }
            }
        };
        let mut reason = if raw != 0. && target == 0. && !(fixed && futures) {
            SMALL
        } else if (raw - target).abs() > 1e-12 || (kind == "tq" && fixed && raw != target) {
            ROUNDED
        } else {
            EXACT
        };
        let mut unavailable = false;
        if kind == "linear" {
            let quantity = quantize((target - current).abs(), step.unwrap())?;
            let changed = !crate::execution::same(target, current);
            unavailable = fixed && reason == SMALL;
            if changed && below_notional(quantity, native_price, notional.unwrap_or_default())? {
                if (-short..=long).contains(&target) {
                    reason = "PURE_REDUCE_BELOW_MIN_NOTIONAL";
                } else {
                    target = current;
                    unavailable = fixed;
                    reason = "BELOW_MIN_NOTIONAL";
                }
            }
            if fixed && changed && minimum.is_some_and(|m| quantity < m) {
                unavailable = true;
                reason = SMALL;
            }
        }
        let value = if fixed {
            unit.map(|v| v * if futures { target.abs() } else { raw.abs() })
        } else {
            Some((equity * weight).abs())
        };
        let minimum_value = if kind == "linear" {
            notional.map(|n| n * price / native_price)
        } else {
            notional
        };
        Ok((
            equity,
            Some(raw),
            (!unavailable).then_some(target),
            Some(current),
            step,
            unit,
            value,
            minimum_value,
            reason,
        ))
    }
}

//! 规划基准、数量格点和最小可成交金额。
use crate::futures::FuturesPosition;
use crate::resident::{invalid, runtime, LedgerResult, Resident};
use crate::LiveLedger;
use rust_decimal::{prelude::ToPrimitive, Decimal};
use std::collections::HashSet;

/// 仅明确声明独立平仓下限的接口使用它，其余沿用普通委托下限。
#[derive(Clone, Copy, Default)]
pub struct QuantityMinimum {
    pub standard: Option<f64>,
    pub reduce: Option<f64>,
    pub reduce_step: Option<f64>,
}

impl QuantityMinimum {
    pub(crate) fn for_order(self, closing: bool) -> Option<f64> {
        if closing {
            self.reduce.or(self.standard)
        } else {
            self.standard
        }
    }
}

// 交易接口只提供换算所需的行情、乘数、交易单位、精度和原币门槛。
pub type Specification = (
    String,
    String,
    f64,
    f64,
    Option<f64>,
    Option<i32>,
    QuantityMinimum,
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
/// 试算和正式规划共享同一份数量依据，保留原币门槛与计价金额的区别。
#[derive(Clone)]
pub struct Sizing {
    pub mode: String,
    pub weight: f64,
    pub price: Option<f64>,
    pub multiplier: Option<f64>,
    pub minimum: Option<f64>,
    pub values: Size,
}

impl Sizing {
    fn new(weight: f64, spec: &Specification, minimum: Option<f64>, values: Size) -> Self {
        let (kind, mode, price, multiple, ..) = spec;
        let (_, raw, _, _, step, unit, ..) = values;
        Self {
            mode: mode.clone(),
            weight: if mode == "quantity" { 0. } else { weight },
            price: (unit.is_some() || raw.is_none()).then_some(*price),
            multiplier: (*multiple > 0.
                && unit.is_some()
                && (kind != "integer_futures" || mode == "weight"))
                .then_some(*multiple),
            minimum: if kind == "linear" { minimum } else { step },
            values,
        }
    }
}

const EXACT: &str = "COMMON.SIZING.EXACT";
const SMALL: &str = "COMMON.SIZING.BELOW_MIN_QUANTITY";
const ROUNDED: &str = "COMMON.SIZING.QUANTIZED";

fn decimal(n: f64) -> LedgerResult<Decimal> {
    n.to_string().parse().map_err(|_| invalid("价格或数量无效"))
}

// Keep consecutive decimal fills on the same scale as the sizing inputs.
pub(crate) fn add_quantity(a: f64, b: f64) -> f64 {
    let sum = a + b;
    if a.fract() == 0. && b.fract() == 0. {
        return sum;
    }
    let exact = |v| decimal(v).ok().filter(|d| d.to_f64() == Some(v));
    exact(a)
        .zip(exact(b))
        .and_then(|(x, y)| x.checked_add(y))
        .and_then(|n| n.to_f64())
        .unwrap_or(sum)
}

pub(crate) fn below_quantity(quantity: f64, minimum: Option<f64>) -> bool {
    minimum.is_some_and(|v| quantity < v && !crate::execution::same_fill(quantity, v))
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

/// 只在同一次账本借用内复用核对结果，行情请求返回后重新建立。
pub struct Planning<'a> {
    live: Option<&'a LiveLedger>,
    settled: HashSet<&'a str>,
}

pub(crate) struct PlanPosition {
    equity: f64,
    pub long: f64,
    pub short: f64,
    pub futures: Option<Result<FuturesPosition, &'static str>>,
}

impl PlanPosition {
    pub fn net(&self) -> f64 {
        self.long - self.short
    }
}

impl Resident {
    pub fn planning<'a>(&'a self, symbols: impl Iterator<Item = &'a str>) -> Planning<'a> {
        let mut settled: HashSet<_> = symbols.collect();
        for ((symbol, _), order) in &self.account.orders {
            if settled.is_empty() {
                break;
            }
            if settled.contains(symbol.as_str()) && !order.read().aligned() {
                settled.remove(symbol.as_str());
            }
        }
        Planning {
            live: self.account.ready_live(),
            settled,
        }
    }
}

impl Planning<'_> {
    pub(crate) fn position(&self, symbol: &str, managed: bool) -> LedgerResult<PlanPosition> {
        let live = self
            .live
            .filter(|_| self.settled.contains(symbol))
            .ok_or_else(|| runtime(format!("{symbol}: 账户持仓与成交尚未核清")))?;
        let mut position = PlanPosition {
            equity: live.cash.0,
            long: 0.,
            short: 0.,
            futures: managed.then(|| Ok(FuturesPosition::default())),
        };
        for &index in live.indices(symbol) {
            let leg = &live.book().legs[index];
            if leg.sign > 0 {
                position.long += leg.position.qty;
            } else {
                position.short += leg.position.qty;
            }
            // 今昨仓异常沿用原来的品种级分派错误，不影响其他合约定量。
            if let Some(Ok(futures)) = &mut position.futures {
                if let Err(error) = futures.add_leg(leg) {
                    position.futures = Some(Err(error));
                }
            }
        }
        Ok(position)
    }

    pub fn preview_sides(
        &self,
        symbol: &str,
        weights: [f64; 2],
        spec: &Specification,
    ) -> LedgerResult<[Sizing; 2]> {
        self.position(symbol, false)?
            .size_sides(symbol, weights, spec)
    }

    pub fn preview(&self, symbol: &str, weight: f64, spec: &Specification) -> LedgerResult<Sizing> {
        self.position(symbol, false)?
            .size_target(symbol, weight, spec)
    }

    /// 只减仓限制按量化后的目标与实际两侧持仓判断，不能用净头寸替代多空两侧。
    pub fn blocked_opening(
        &self,
        symbol: &str,
        weight: f64,
        spec: &Specification,
    ) -> LedgerResult<Option<Sizing>> {
        let position = self.position(symbol, false)?;
        let mut size = position.size_target(symbol, weight, spec)?;
        let Some(target) = size.values.2 else {
            return Ok(None);
        };
        let held = if target < 0. {
            position.short
        } else {
            position.long
        };
        if target.abs() <= held || crate::execution::same(target.abs(), held) {
            return Ok(None);
        }
        size.values.2 = None;
        size.values.8 = "COMMON.SIZING.ZERO_OPEN_LIMIT";
        Ok(Some(size))
    }

    pub fn unchanged(&self, symbol: &str, weight: f64, spec: &Specification) -> LedgerResult<bool> {
        let position = self.position(symbol, false)?;
        let target = position.size_target(symbol, weight, spec)?.values.2;
        Ok(target == Some(position.net()) && (position.long == 0. || position.short == 0.))
    }
}

impl PlanPosition {
    pub(crate) fn size_sides(
        &self,
        symbol: &str,
        weights: [f64; 2],
        spec: &Specification,
    ) -> LedgerResult<[Sizing; 2]> {
        let size = |held, weight: f64| {
            if spec.0 == "linear" && spec.1 == "quantity" && weight != 0. {
                let step = spec.4.ok_or_else(|| invalid("缺少数量步长"))?;
                if (quantize(weight, step)? - weight).abs() > step * 1e-9 {
                    return Err(invalid(format!("{symbol} 显式目标数量不符合合约步长")));
                }
            }
            Self {
                equity: self.equity,
                long: held,
                short: 0.,
                futures: None,
            }
            .size_target(symbol, weight, spec)
        };
        Ok([size(self.long, weights[0])?, size(self.short, weights[1])?])
    }

    pub(crate) fn size_target(
        &self,
        symbol: &str,
        weight: f64,
        spec: &Specification,
    ) -> LedgerResult<Sizing> {
        let (ref kind, ref mode, price, multiple, mut step, precision, limits, notional, native) =
            *spec;
        let sized = |minimum, values| Ok(Sizing::new(weight, spec, minimum, values));
        let native_price = native.unwrap_or(price);
        let equity = self.equity;
        let current = self.net();
        if weight == 0. {
            return sized(
                limits.for_order(true),
                (
                    equity,
                    Some(0.),
                    Some(0.),
                    Some(current),
                    limits.reduce_step.or(step),
                    None,
                    None,
                    None,
                    "COMMON.SIZING.ZERO_TARGET",
                ),
            );
        }
        let fixed = mode != "weight";
        let futures = matches!(kind.as_str(), "futures" | "integer_futures");
        if futures && mode == "quantity" && weight.fract() != 0. {
            return Err(invalid(format!("{symbol} 的目标手数必须为整数: {weight}")));
        }
        if !fixed && equity < 0. {
            if kind == "linear" {
                return Err(invalid("负账户净权益不能换算非零目标权重"));
            }
            if matches!(kind.as_str(), "stock" | "board_lot") {
                return sized(
                    None,
                    (
                        equity,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        "COMMON.SIZING.NEGATIVE_EQUITY",
                    ),
                );
            }
        }
        let unit = (price.is_finite() && price > 0. && multiple.is_finite() && multiple > 0.)
            .then_some(price * multiple);
        if futures && !fixed && unit.is_none() {
            let reason = if !price.is_finite() || price <= 0. {
                "COMMON.SIZING.INVALID_PRICE"
            } else {
                "COMMON.SIZING.MISSING_UNIT_MULTIPLIER"
            };
            return sized(
                None,
                (
                    equity,
                    None,
                    None,
                    Some(current),
                    step,
                    None,
                    None,
                    None,
                    reason,
                ),
            );
        }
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
            "linear" => {
                // 步长限制本腿的委托量。减仓从当前净仓起算，反手开仓从减仓后的边界起算。
                let (reduced, opening, unchanged) =
                    crate::execution::classify(current, self.long, self.short, raw);
                let base = if opening {
                    reduced.unwrap_or(current)
                } else {
                    step = limits.reduce_step.or(step);
                    current
                };
                if unchanged {
                    current
                } else {
                    let delta = quantize(raw - base, step.ok_or_else(|| invalid("缺少数量步长"))?)?;
                    decimal(base)?
                        .checked_add(decimal(delta)?)
                        .and_then(|n| n.to_f64())
                        .ok_or_else(|| invalid("目标数量无效"))?
                }
            }
            "units" => quantize(raw, step.ok_or_else(|| invalid("缺少数量步长"))?)?,
            "stock" | "board_lot" => {
                let lot = step
                    .filter(|s| *s > 0.)
                    .ok_or_else(|| invalid("一手数量无效"))?;
                // 数量模式指定最终持仓。整手、零股和可卖限制由委托差量执行。
                if kind == "stock" && mode == "quantity" {
                    if raw < 0. || raw.fract() != 0. {
                        return Err(invalid(format!("{symbol} 的目标持仓必须为非负整数")));
                    }
                    raw
                } else {
                    let lots = raw / lot;
                    (if fixed { lots.trunc() } else { lots.floor() }) * lot
                }
            }
            "integer_futures" => raw.trunc(),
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
        } else if (raw - target).abs() > 1e-12
            || (kind == "integer_futures" && fixed && raw != target)
        {
            ROUNDED
        } else {
            EXACT
        };
        let mut unavailable = false;
        let mut minimum = limits.standard;
        if kind == "linear" {
            // 反手先减后开。平掉的数量不能用来凑足新开仓的最小金额。
            let (reduced, opening, unchanged) =
                crate::execution::classify(current, self.long, self.short, target);
            let boundary = reduced.unwrap_or(current);
            let lot = step.unwrap();
            let close = quantize(
                (boundary - current).abs(),
                limits.reduce_step.unwrap_or(lot),
            )?;
            let quantity = if opening {
                quantize((target - boundary).abs(), lot)?
            } else {
                close
            };
            unavailable = fixed && reason == SMALL;
            // 平仓下限只作用于减仓腿，反手开仓仍按普通委托检查。
            let close_minimum = limits.for_order(true);
            let small_close = reduced.is_some() && below_quantity(close, close_minimum);
            if small_close || (reduced.is_some() && !opening) {
                minimum = close_minimum;
            }
            if small_close || (opening && below_quantity(quantity, limits.standard)) {
                target = current;
                unavailable = fixed;
                reason = SMALL;
            } else if !unchanged
                && below_notional(quantity, native_price, notional.unwrap_or_default())?
            {
                if opening {
                    target = current;
                    unavailable = fixed;
                    reason = "BELOW_MIN_NOTIONAL";
                } else if reason != SMALL {
                    // 非零目标不足一步时，保留数量不可用或权重取整为零的原因。
                    reason = "PURE_REDUCE_BELOW_MIN_NOTIONAL";
                }
            }
        }
        let value = if fixed {
            unit.map(|v| v * if futures { target.abs() } else { raw.abs() })
        } else {
            Some((equity * weight).abs())
        };
        let minimum_value = if kind == "linear" {
            notional.map(|n| {
                if native.is_some() {
                    n * price / native_price
                } else {
                    n * multiple
                }
            })
        } else {
            notional
        };
        sized(
            minimum,
            (
                equity,
                Some(raw),
                (!unavailable).then_some(target),
                Some(current),
                step,
                unit,
                value,
                minimum_value,
                reason,
            ),
        )
    }
}

//! Independent, per-symbol equity replay for native and browser analysis.
//!
//! A ledger accepts one already-filtered observation at a time. Only current
//! holdings, their last prices, and one closing equity per observed day remain
//! resident; historical observations are never retained by the replay engine.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

pub const ENGINE_VERSION: &str = "equity-ledger-2";

/// One normalized execution observation. Absent and empty targets differ:
/// upstream participation filtering skips absent targets and accepts clears.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Observation {
    pub id: i64,
    pub execution_id: Option<String>,
    /// UTC Unix microseconds supplied by the storage projection.
    pub time: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trading_day: Option<String>,
    /// 费率试算需要先恢复窗口起点前的模拟仓位。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub before_window: bool,
    pub asset: Option<f64>,
    pub target: Option<BTreeMap<String, f64>>,
    pub prices: BTreeMap<String, f64>,
    pub target_weight: Option<BTreeMap<String, f64>>,
    pub sizing_fallback: bool,
    pub quantity_target: bool,
    pub target_units: Option<BTreeMap<String, f64>>,
    pub target_quantities: Option<BTreeMap<String, f64>>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub closed_symbols: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_closed: bool,
    /// Target calculation failed before a new instruction was produced.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub carry_forward: bool,
}

impl Observation {
    pub fn day(&self) -> Result<String, String> {
        match &self.trading_day {
            Some(day) => Ok(day.clone()),
            None => Ok(local_datetime(self.time)?.date().to_string()),
        }
    }

    pub fn replay_target(&self, target_weight: bool) -> Option<&BTreeMap<String, f64>> {
        if self.quantity_target {
            self.target_units.as_ref()
        } else if target_weight {
            self.target_weight.as_ref()
        } else {
            self.target.as_ref()
        }
    }

    fn quantity(&self, symbol: &str) -> Option<f64> {
        self.target_quantities.as_ref()?.get(symbol).copied()
    }

    fn fixed_units(&self, target_weight: bool) -> Option<&BTreeMap<String, f64>> {
        if self.quantity_target || !target_weight {
            self.target_units.as_ref()
        } else {
            None
        }
    }
}

/// A missing trade price can also be a missing mark for an existing position.
#[derive(Default)]
pub struct ReplayGaps {
    pub target: bool,
    pub marks: BTreeSet<String>,
    pub trades: BTreeSet<String>,
}

impl ReplayGaps {
    pub fn complete(&self) -> bool {
        !self.target && self.marks.is_empty() && self.trades.is_empty()
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct ReplayClose {
    pub cumulative_return: Option<f64>,
    pub daily_return: Option<f64>,
}

#[derive(Clone, Copy, Debug)]
pub struct Holding {
    /// Price-to-account-currency sensitivity, which can include conversion.
    pub units: f64,
    /// Original quantity prevents conversion changes from creating turnover.
    pub quantity: Option<f64>,
    pub mark: f64,
}

impl Holding {
    const ZERO: Self = Self {
        units: 0.0,
        quantity: Some(0.0),
        mark: 0.0,
    };
}

/// Streaming state for one target mode and one independent equity baseline.
#[derive(Clone)]
pub struct ReplayLedger {
    pub initial_equity: f64,
    pub equity: f64,
    pub fee_rate: f64,
    pub target_weight: bool,
    pub initialized: bool,
    pub previous_close: Option<f64>,
    pub positions: BTreeMap<String, Holding>,
    pub closes: BTreeMap<String, Option<f64>>,
}

impl ReplayLedger {
    pub fn new(initial_equity: f64, fee_rate: f64, target_weight: bool) -> Result<Self, String> {
        if !initial_equity.is_finite() || initial_equity <= 0.0 {
            return Err("initial equity must be finite and positive".into());
        }
        if !fee_rate.is_finite() || fee_rate < 0.0 {
            return Err("fee rate must be finite and non-negative".into());
        }
        Ok(Self {
            initial_equity,
            equity: initial_equity,
            fee_rate,
            target_weight,
            initialized: false,
            previous_close: Some(initial_equity),
            positions: BTreeMap::new(),
            closes: BTreeMap::new(),
        })
    }

    /// Mark existing holdings without resizing them or charging turnover.
    pub fn mark_held(&mut self, item: &Observation) -> Result<bool, String> {
        let mut marked = 0;
        for (symbol, holding) in &mut self.positions {
            if let Some(&price) = item.prices.get(symbol) {
                self.equity += holding.units * (price - holding.mark);
                holding.mark = price;
                marked += 1;
            }
        }
        if marked == 0 {
            return Ok(false);
        }
        let day = item.day()?;
        self.closes
            .insert(day, (marked == self.positions.len()).then_some(self.equity));
        Ok(true)
    }

    /// Settle each priced holding exactly once, even on an incomplete day.
    /// An unknown mark stays at its last valid price until the next observation.
    pub fn push(&mut self, item: &Observation) -> Result<ReplayGaps, String> {
        let day = item.day()?;
        let mut gaps = ReplayGaps::default();
        let mut pnl = 0.0;
        for (symbol, old) in &self.positions {
            if item.closed_symbols.contains(symbol) {
                continue;
            }
            if let Some(price) = item.prices.get(symbol) {
                pnl += old.units * (price - old.mark);
            } else {
                gaps.marks.insert(symbol.clone());
            }
        }
        let mut equity = self.equity + pnl;
        let instruction = item.replay_target(self.target_weight);
        gaps.target = instruction.is_none() && !item.carry_forward;
        if let Some(target) = instruction.filter(|_| !item.carry_forward) {
            let next = self.plan(item, target, equity, &mut gaps)?;
            if self.initialized {
                let mut total_turnover = 0.0;
                for (symbol, old) in &self.positions {
                    if item.closed_symbols.contains(symbol) || gaps.marks.contains(symbol) {
                        continue;
                    }
                    let new = next.get(symbol).copied().unwrap_or(Holding::ZERO);
                    total_turnover += turnover(*old, new, item.prices[symbol]);
                }
                for (symbol, new) in &next {
                    if !self.positions.contains_key(symbol) {
                        total_turnover += turnover(Holding::ZERO, *new, new.mark);
                    }
                }
                equity -= self.fee_rate * total_turnover;
            }
            self.positions = next;
            self.initialized = true;
        } else {
            // Without an instruction we can still mark holdings, never clear them.
            for (symbol, old) in &mut self.positions {
                if !item.closed_symbols.contains(symbol) {
                    if let Some(price) = item.prices.get(symbol) {
                        old.mark = *price;
                    }
                }
            }
        }
        self.equity = equity;
        self.closes
            .insert(day, (self.initialized && gaps.complete()).then_some(equity));
        Ok(gaps)
    }

    fn plan(
        &self,
        item: &Observation,
        target: &BTreeMap<String, f64>,
        equity: f64,
        gaps: &mut ReplayGaps,
    ) -> Result<BTreeMap<String, Holding>, String> {
        let units = item.fixed_units(self.target_weight);
        let desired = units.unwrap_or(target);
        let mut next = BTreeMap::new();
        let mut reduce_only = false;
        for (symbol, old) in &self.positions {
            if item.closed_symbols.contains(symbol) {
                next.insert(symbol.clone(), *old);
            } else if gaps.marks.contains(symbol) {
                next.insert(symbol.clone(), *old);
                let unchanged = units
                    .and_then(|map| map.get(symbol))
                    .is_some_and(|units| old.same_quantity(*units, item.quantity(symbol)));
                if !unchanged {
                    gaps.trades.insert(symbol.clone());
                    reduce_only = true;
                }
            }
        }
        for (symbol, &value) in desired {
            if value == 0.0 || item.closed_symbols.contains(symbol) || gaps.marks.contains(symbol) {
                continue;
            }
            let Some(&mark) = item.prices.get(symbol) else {
                gaps.trades.insert(symbol.clone());
                continue;
            };
            let old = self.positions.get(symbol).copied().unwrap_or(Holding::ZERO);
            let new = if units.is_some() {
                Holding {
                    units: value,
                    quantity: item.quantity(symbol),
                    mark,
                }
            } else if !gaps.marks.is_empty() {
                // Unknown simulated equity: a clear or the closing leg of a
                // reversal is known, but no nonzero weight can be sized.
                if value.signum() == old.units.signum() {
                    next.insert(symbol.clone(), Holding { mark, ..old });
                }
                continue;
            } else {
                if equity <= 0.0 {
                    return Err("模拟权益非正，无法继续按权重调仓".into());
                }
                if mark == 0.0 {
                    return Err(format!("zero price for {symbol} at {}", item.time));
                }
                Holding {
                    units: value * equity / mark,
                    quantity: None,
                    mark,
                }
            };
            // Unconfirmed existing exposure blocks all additions, including
            // the opening half of a reversal. Priced reductions still settle.
            let allowed = if reduce_only { old.reduce_to(new) } else { new };
            if allowed.units != 0.0 {
                next.insert(symbol.clone(), allowed);
            }
        }
        Ok(next)
    }

    /// Consume the ledger without retaining a second map of closing equities.
    pub fn finish(self) -> BTreeMap<String, ReplayClose> {
        let mut previous_close = self.previous_close;
        self.closes
            .into_iter()
            .map(|(day, close)| {
                let value = ReplayClose {
                    cumulative_return: close.map(|v| v / self.initial_equity - 1.0),
                    daily_return: close
                        .zip(previous_close.filter(|v| *v > 0.0))
                        .map(|(end, start)| end / start - 1.0),
                };
                previous_close = close;
                (day, value)
            })
            .collect()
    }
}

impl Holding {
    fn same_quantity(self, units: f64, quantity: Option<f64>) -> bool {
        match self.quantity.zip(quantity) {
            Some((old, new)) => old == new,
            None => self.units == units,
        }
    }

    fn reduce_to(self, new: Self) -> Self {
        let (from, to) = self
            .quantity
            .zip(new.quantity)
            .unwrap_or((self.units, new.units));
        if from == 0.0 || from.signum() != to.signum() {
            Self::ZERO
        } else if to.abs() > from.abs() {
            Self {
                units: if self.quantity.is_some() && new.quantity.is_some() {
                    new.units * (from / to)
                } else {
                    self.units
                },
                mark: new.mark,
                ..self
            }
        } else {
            new
        }
    }
}

fn turnover(old: Holding, new: Holding, price: f64) -> f64 {
    if let (Some(old_quantity), Some(new_quantity)) = (old.quantity, new.quantity) {
        let multiplier = if new_quantity != 0.0 {
            new.units / new_quantity
        } else if old_quantity != 0.0 {
            old.units / old_quantity
        } else {
            0.0
        };
        (new_quantity - old_quantity).abs() * multiplier * price
    } else {
        (new.units - old.units).abs() * price
    }
}

pub fn local_datetime(time: i64) -> Result<chrono::NaiveDateTime, String> {
    chrono::DateTime::<chrono::Utc>::from_timestamp_micros(time)
        .map(|v| {
            v.with_timezone(&chrono::FixedOffset::east_opt(28800).unwrap())
                .naive_local()
        })
        .ok_or_else(|| "microsecond timestamp is out of range".into())
}

#[derive(Serialize)]
pub struct PreviewMode {
    pub start: Option<i64>,
    pub used: usize,
    pub skipped: usize,
    pub closes: BTreeMap<String, ReplayClose>,
}

pub fn preview(
    items: &[Observation],
    equity: f64,
    fee: f64,
    target_weight: bool,
) -> Result<PreviewMode, String> {
    replay_observations(items, equity, fee, target_weight, |_, _| Ok(()))
}

/// Observe the incoming portfolio before settling and replacing its positions.
pub fn replay_observations(
    items: &[Observation],
    equity: f64,
    fee: f64,
    target_weight: bool,
    mut observe: impl FnMut(&ReplayLedger, &Observation) -> Result<(), String>,
) -> Result<PreviewMode, String> {
    let mut ledger = ReplayLedger::new(equity, fee, target_weight)?;
    let mut start = None;
    let mut used = 0;
    let mut skipped = 0;
    let mut active_day = None;
    for item in items {
        let day = item.day()?;
        if item.session_closed {
            if item.asset.is_none() || active_day.as_ref() != Some(&day) {
                continue;
            }
            ledger.mark_held(item)?;
            active_day = None;
        } else {
            active_day = Some(day);
            if !item.before_window {
                observe(&ledger, item)?;
            }
        }
        if item.before_window {
            if !item.session_closed {
                ledger.push(item)?;
            }
            if ledger.initialized && ledger.equity > 0. {
                start = Some(item.time);
                ledger.previous_close = Some(ledger.equity);
                ledger.initial_equity = ledger.equity;
            }
            ledger.closes.clear();
            continue;
        }
        if item.session_closed {
            continue;
        }
        let gaps = ledger.push(item)?;
        if !gaps.complete() {
            skipped += 1;
        } else if ledger.initialized {
            start.get_or_insert(item.time);
            used += 1;
        }
    }
    Ok(PreviewMode {
        start,
        used,
        skipped,
        closes: ledger.finish(),
    })
}

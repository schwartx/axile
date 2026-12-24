//! Independent equity ledger, matching Python's `equity-ledger-1` semantics.
//!
//! A ledger accepts one already-filtered observation at a time. Only current
//! holdings, their last prices, and one closing equity per observed day remain
//! resident; historical observations are never retained by the replay engine.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

pub const ENGINE_VERSION: &str = "equity-ledger-1";

/// One normalized execution observation. Absent and empty targets differ:
/// upstream participation filtering skips absent targets and accepts clears.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Observation {
    pub id: i64,
    pub execution_id: Option<String>,
    /// UTC Unix microseconds supplied by the storage projection.
    pub time: i64,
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
    pub fn replay_target(&self, target_weight: bool) -> Option<&BTreeMap<String, f64>> {
        if self.quantity_target {
            self.target_units.as_ref()
        } else if target_weight {
            self.target_weight.as_ref()
        } else {
            self.target.as_ref()
        }
    }

    pub fn missing_symbols<'a>(
        &'a self,
        target: &'a BTreeMap<String, f64>,
        previous: impl Iterator<Item = &'a String> + 'a,
    ) -> impl Iterator<Item = &'a String> {
        previous
            .chain(
                target
                    .iter()
                    .filter(|(_, value)| **value != 0.0)
                    .map(|(s, _)| s),
            )
            .filter(|s| !self.closed_symbols.contains(*s) && !self.prices.contains_key(*s))
    }

    pub fn advance_symbols(&self, target: &BTreeMap<String, f64>, previous: &mut BTreeSet<String>) {
        previous.retain(|symbol| {
            self.closed_symbols.contains(symbol) || !self.prices.contains_key(symbol)
        });
        previous.extend(
            target
                .iter()
                .filter(|(symbol, weight)| {
                    **weight != 0.0
                        && !self.closed_symbols.contains(*symbol)
                        && self.prices.contains_key(*symbol)
                })
                .map(|(symbol, _)| symbol.clone()),
        );
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct ReplayClose {
    pub cumulative_return: Option<f64>,
    pub daily_return: Option<f64>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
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
        let day = local_datetime(item.time)?.date().to_string();
        self.closes
            .insert(day, (marked == self.positions.len()).then_some(self.equity));
        Ok(true)
    }

    /// Settle the previous holdings, then rebalance at pre-fee equity.
    ///
    /// The first observation establishes an already-open baseline, so opening
    /// turnover before this baseline is deliberately not charged. For fixed quantities
    /// an unpriced symbol keeps its previous position and mark until a quote arrives.
    pub fn push(&mut self, item: &Observation) -> Result<(), String> {
        let day = local_datetime(item.time)?.date().to_string();

        // Compute the complete transition before replacing state, so a missing
        // price or invalid weight transition never partially advances a ledger.
        let mut equity = self.equity;
        if self.initialized {
            let mut pnl = 0.0;
            for (symbol, holding) in &self.positions {
                if !item.closed_symbols.contains(symbol)
                    && !(item.quantity_target && !item.prices.contains_key(symbol))
                {
                    pnl += holding.units * (price(item, symbol)? - holding.mark);
                }
            }
            equity += pnl;
        }
        let complete = !item.quantity_target
            || item.target_units.as_ref().is_some_and(|units| {
                item.missing_symbols(units, self.positions.keys())
                    .next()
                    .is_none()
            });
        let mut target = positions(item, equity, self.target_weight)?;
        if self.initialized {
            let mut total_turnover = 0.0;
            for (symbol, old) in &self.positions {
                if item.closed_symbols.contains(symbol)
                    || (item.quantity_target && !item.prices.contains_key(symbol))
                {
                    target.insert(symbol.clone(), *old);
                    continue;
                }
                let new = target.get(symbol).copied().unwrap_or(Holding::ZERO);
                total_turnover += turnover(*old, new, price(item, symbol)?);
            }
            for (symbol, new) in &target {
                if !self.positions.contains_key(symbol) {
                    total_turnover += turnover(Holding::ZERO, *new, new.mark);
                }
            }
            equity -= self.fee_rate * total_turnover;
        }
        self.positions = target;
        self.equity = equity;
        self.initialized = true;
        self.closes.insert(day, complete.then_some(equity));
        Ok(())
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

fn price(item: &Observation, symbol: &str) -> Result<f64, String> {
    item.prices
        .get(symbol)
        .copied()
        .ok_or_else(|| format!("missing price for {symbol} at {}", item.time))
}

fn positions(
    item: &Observation,
    equity: f64,
    target_weight: bool,
) -> Result<BTreeMap<String, Holding>, String> {
    if !target_weight || item.quantity_target {
        if let Some(units) = &item.target_units {
            return units
                .iter()
                .filter(|(symbol, units)| {
                    **units != 0.0
                        && !item.closed_symbols.contains(*symbol)
                        && (!item.quantity_target || item.prices.contains_key(*symbol))
                })
                .map(|(symbol, units)| {
                    Ok((
                        symbol.clone(),
                        Holding {
                            units: *units,
                            quantity: item
                                .target_quantities
                                .as_ref()
                                .and_then(|quantities| quantities.get(symbol))
                                .copied(),
                            mark: price(item, symbol)?,
                        },
                    ))
                })
                .collect();
        }
    }
    let weights = if target_weight {
        item.target_weight.as_ref()
    } else {
        item.target.as_ref()
    };
    let Some(weights) = weights else {
        return Ok(BTreeMap::new());
    };
    let active = || {
        weights
            .iter()
            .filter(|(symbol, weight)| **weight != 0.0 && !item.closed_symbols.contains(*symbol))
    };
    if equity <= 0.0 && active().next().is_some() {
        return Err("模拟权益非正，无法继续按权重调仓".into());
    }
    active()
        .map(|(symbol, weight)| {
            let mark = price(item, symbol)?;
            if mark == 0.0 {
                return Err(format!("zero price for {symbol} at {}", item.time));
            }
            Ok((
                symbol.clone(),
                Holding {
                    units: weight * equity / mark,
                    quantity: None,
                    mark,
                },
            ))
        })
        .collect()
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

#[derive(Serialize, Deserialize)]
pub struct Opening {
    pub time: i64,
    pub holdings: [Option<BTreeMap<String, Holding>>; 2],
}

impl Opening {
    pub fn positions(&self, target: bool) -> Option<&BTreeMap<String, Holding>> {
        self.holdings[usize::from(target)].as_ref()
    }
}

pub fn preview(
    items: &[Observation],
    equity: f64,
    fee: f64,
    target_weight: bool,
    opening: Option<&Opening>,
) -> Result<PreviewMode, String> {
    replay_observations(items, equity, fee, target_weight, opening, |_, _| Ok(()))
}

/// Observe the incoming portfolio before settling and replacing its positions.
pub fn replay_observations(
    items: &[Observation],
    equity: f64,
    fee: f64,
    target_weight: bool,
    opening: Option<&Opening>,
    mut observe: impl FnMut(&ReplayLedger, &Observation) -> Result<(), String>,
) -> Result<PreviewMode, String> {
    let mut ledger = ReplayLedger::new(equity, fee, target_weight)?;
    let mut start = None;
    if let Some(book) = opening {
        if let Some(positions) = book.positions(target_weight) {
            ledger.positions.clone_from(positions);
            ledger.initialized = true;
            start = Some(book.time);
        }
    }
    let mut previous = ledger.positions.keys().cloned().collect::<BTreeSet<_>>();
    // The opening book already includes the anchor trade and its fees.
    let items = &items[items.partition_point(|item| start.is_some_and(|t| item.time <= t))..];
    let mut used = 0;
    let mut skipped = 0;
    for item in items {
        if item.session_closed {
            continue;
        }
        if item.carry_forward {
            observe(&ledger, item)?;
            used += usize::from(ledger.mark_held(item)?);
            continue;
        }
        let Some(target) = item.replay_target(target_weight) else {
            skipped += 1;
            continue;
        };
        let missing = item
            .missing_symbols(target, previous.iter())
            .next()
            .is_some();
        if missing {
            skipped += 1;
            if !item.quantity_target {
                ledger
                    .closes
                    .insert(local_datetime(item.time)?.date().to_string(), None);
                continue;
            }
        }
        item.advance_symbols(target, &mut previous);
        observe(&ledger, item)?;
        ledger.push(item)?;
        if !missing {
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

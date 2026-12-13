//! Distinct cost and replay prices from the same finite business evidence.

pub(crate) fn positive(value: Option<f64>) -> Option<f64> {
    value.filter(|value| value.is_finite() && *value > 0.0)
}

pub(crate) fn mid(bid: Option<f64>, ask: Option<f64>) -> Option<f64> {
    let (bid, ask) = (positive(bid)?, positive(ask)?);
    // Halving first avoids overflow for two individually finite quotes.
    (ask >= bid).then_some(bid / 2.0 + ask / 2.0)
}

pub(crate) fn cost_reference(
    bid: Option<f64>,
    ask: Option<f64>,
    last: Option<f64>,
) -> (Option<f64>, Option<&'static str>) {
    if let Some(value) = mid(bid, ask) {
        (Some(value), Some("mid"))
    } else if let Some(value) = positive(last) {
        (Some(value), Some("last"))
    } else {
        (None, None)
    }
}

pub(crate) fn replay_reference(
    bid: Option<f64>,
    ask: Option<f64>,
    last: Option<f64>,
    book_valid: Option<bool>,
) -> Option<f64> {
    if book_valid == Some(false) {
        return None;
    }
    positive(last).or_else(|| mid(bid, ask))
}

/// Frozen sizing evidence; zero targets do not require a price or conversion.
pub(crate) struct Sizing<'a> {
    pub mode: Option<&'a str>,
    pub status: Option<&'a str>,
    pub quantity: Option<f64>,
    pub equity: Option<f64>,
    pub notional: Option<f64>,
    pub reference: Option<f64>,
    pub multiplier: Option<f64>,
    pub conversion: Option<Option<f64>>,
}

impl Sizing<'_> {
    pub(crate) fn weight_and_units(&self) -> Option<(f64, f64)> {
        if !matches!(self.mode.unwrap_or("weight"), "weight" | "quantity")
            || self.status != Some("SIZED")
        {
            return None;
        }
        let equity = positive(self.equity)?;
        let quantity = self.quantity.filter(|value| value.is_finite())?;
        if quantity == 0.0 {
            return Some((0.0, 0.0));
        }
        let notional = positive(self.notional)?;
        // Replay marks are native prices. The sizing reference can already be
        // converted, so notional / reference would cancel the frozen FX rate.
        let multiplier = match (self.conversion, positive(self.reference)) {
            (Some(rate), _) => positive(self.multiplier)? * positive(rate)?,
            (None, Some(reference)) => notional / reference,
            (None, None) => positive(self.multiplier)?,
        };
        let weight = quantity * notional / equity;
        let units = quantity * multiplier;
        (weight.is_finite() && units.is_finite()).then_some((weight, units))
    }
}

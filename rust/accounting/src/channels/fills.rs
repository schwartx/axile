use crate::resident::{invalid, LedgerResult};
use std::collections::HashMap;

/// 上期所同一数字成交号在柜台回报和结算单中分别以空格和零补位。
pub fn trade_id<'a>(exchange: &str, id: &'a str) -> &'a str {
    if exchange != "SHFE" || !id.starts_with('0') || !id.bytes().all(|b| b.is_ascii_digit()) {
        return id;
    }
    let digits = id.trim_start_matches('0');
    if digits.is_empty() {
        "0"
    } else {
        digits
    }
}

pub fn side(
    row: &crate::activity::TradeRow,
    cash_stock: bool,
) -> Option<(bool, bool, Option<f64>)> {
    let buy = match row.2.direction.as_str() {
        crate::activity::BUY => true,
        crate::activity::SELL => false,
        _ => return None,
    };
    let offset = row.2.offset.as_str();
    if cash_stock
        && (row.0 .3.starts_with("gm-fallback:") || offset != if buy { "OPEN" } else { "CLOSE" })
    {
        return None;
    }
    let today = match offset {
        "OPEN" => return Some((buy, true, None)),
        "CLOSETODAY" => Some(row.1 .2),
        "CLOSEYESTERDAY" => Some(0.),
        "CLOSE" if matches!(row.0 .2.as_str(), "SHFE" | "INE") => Some(0.),
        "CLOSE" => None,
        _ => return None,
    };
    Some((!buy, false, today))
}
pub fn confirmed(
    row: crate::activity::TradeRow,
    cash_stock: bool,
) -> LedgerResult<crate::ConfirmedFill> {
    let (long, open, _) =
        side(&row, cash_stock).ok_or_else(|| invalid("无法核对成交的持仓方向和开平"))?;
    Ok((row, (long, open)))
}
pub type TotalsInput = (
    String,
    bool,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
);
type TurnKey = (String, bool, bool);
pub struct Turnover {
    totals: HashMap<TurnKey, (f64, Option<f64>)>,
    pub volume: f64,
}
impl Turnover {
    pub fn new(rows: Vec<TotalsInput>) -> Option<Self> {
        let mut result = Self {
            totals: HashMap::new(),
            volume: 0.,
        };
        for (symbol, long, unit, open, open_amount, close, close_amount) in rows {
            for (opening, qty, amount) in
                [(true, open?, open_amount), (false, close?, close_amount)]
            {
                if qty == 0. {
                    continue;
                }
                result.volume += qty;
                let item = result
                    .totals
                    .entry((symbol.clone(), long, opening))
                    .or_insert((0., Some(0.)));
                item.0 += qty;
                item.1 = item
                    .1
                    .zip(amount)
                    .zip(unit.filter(|n| *n != 0.))
                    .map(|((base, v), u)| base + v / u);
            }
        }
        Some(result)
    }
    pub fn match_trades(
        &self,
        rows: Vec<crate::activity::TradeRow>,
    ) -> Option<Vec<crate::ConfirmedFill>> {
        let mut actual = HashMap::<TurnKey, (f64, f64)>::new();
        let mut fills = Vec::with_capacity(rows.len());
        for row in rows {
            let fill = confirmed(row, false).ok()?;
            let ((key, fields, ..), (long, open)) = &fill;
            if key.2.is_empty() {
                return None;
            }
            let totals = actual.entry((key.0.clone(), *long, *open)).or_default();
            totals.0 += fields.2;
            totals.1 += fields.2 * fields.3;
            fills.push(fill);
        }
        if actual.len() != self.totals.len() {
            return None;
        }
        for (key, (volume, value)) in &self.totals {
            let (qty, amount) = actual.get(key)?;
            if volume != qty
                || value.is_some_and(|v| {
                    !v.is_finite()
                        || !amount.is_finite()
                        || (v - amount).abs() > 1e-7_f64.max(1e-9 * v.abs().max(amount.abs()))
                })
            {
                return None;
            }
        }
        Some(fills)
    }
}

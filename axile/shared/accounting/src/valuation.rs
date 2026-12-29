//! 行情选择、估值和增量输出在同一次账本借用中完成。
use crate::{assets::Detail, resident::Resident};
use std::collections::HashMap;

// 原生均价、行情与浮盈保留计价币，市值和展示浮盈用同一基准折算。
type WalletPosition<'a> = (
    usize,
    &'a str,
    bool,
    f64,
    f64,
    Option<f64>,
    (f64, i64),
    Option<f64>,
    Option<f64>,
    Option<f64>,
);
pub type WalletView<'a> = (
    (Option<f64>, Vec<WalletPosition<'a>>, bool),
    (f64, f64, &'a str),
    bool,
);

impl Resident {
    pub fn estimate_wallet(
        &mut self,
        cursor: &mut crate::MarkCursor,
        marks: &HashMap<String, (f64, i64)>,
        now: i64,
        age: u64,
    ) -> Option<WalletView<'_>> {
        let live = self.account.valid_live()?;
        for leg in &live.book.legs {
            if now.abs_diff(marks.get(&leg.symbol)?.1) > age {
                return None;
            }
        }
        let pending = !self.settled();
        let live = self.account.live.as_mut().unwrap();
        let basis = self.session.basis.as_ref()?;
        let (base, observed) = basis.observation();
        let cash = (base, live.cash.1, observed);
        let mut changes = Vec::new();
        let (equity, _, projected) = live.mark_with(
            cursor,
            |s| crate::Market {
                price: Some(marks[s].0),
                ..Default::default()
            },
            |i, _, mark| changes.push((i, mark)),
        );
        let mut rows = Vec::with_capacity(changes.len());
        for (i, mark) in changes {
            let leg = &live.book.legs[i];
            let asset = leg.data.wallet_asset.as_ref()?;
            let rate = live.wallet.rates.display[asset];

            let (symbol, long, qty, amounts, ..) = crate::resident::marked(leg, mark);
            rows.push((
                i,
                symbol,
                long,
                qty.0,
                qty.4,
                amounts.2,
                marks[symbol],
                mark.value.map(|v| v * rate),
                mark.daily,
                mark.daily.map(|v| v * rate),
            ));
        }
        Some(((equity, rows, projected), cash, pending))
    }
}

pub fn value(
    qty: f64,
    multiple: f64,
    cost: Option<f64>,
    price: Option<f64>,
) -> (Option<f64>, Option<f64>) {
    let units = qty * multiple;
    (
        price.map(|p| crate::notional(qty, p, multiple)),
        cost.filter(|_| units > 0.).map(|v| v / units),
    )
}

pub fn with_unit_value(position: &Detail, values: &HashMap<String, f64>) -> Option<Detail> {
    let unit = values.get(&position.0).filter(|_| position.4.is_none())?;
    let mut row = position.clone();
    row.4 = Some(row.2 * unit);
    Some(row)
}

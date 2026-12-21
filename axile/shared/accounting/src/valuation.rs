//! 行情选择、估值和增量输出在同一次账本借用中完成。
use crate::{
    assets::{Detail, Header},
    resident::{invalid, LedgerResult, Resident},
};
use std::collections::HashMap;

pub type FuturesQuote = (
    f64,
    Option<f64>,
    Option<String>,
    Option<String>,
    bool,
    Option<String>,
    Option<i64>,
    Option<String>,
);

// 原生均价、行情与浮盈保留计价币，市值和展示浮盈用同一基准折算。
type WalletPosition<'a> = (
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
        let (equity, _, projected) = live.mark_with(
            true,
            |s| crate::Market {
                price: Some(marks[s].0),
                ..Default::default()
            },
            |_, _, _| {},
        );
        let mut rows = Vec::with_capacity(live.book.legs.len());
        for (leg, cached) in live.book.legs.iter().zip(&live.cache) {
            let asset = leg.data.wallet_asset.as_ref()?;
            let rate = live.wallet.rates.display[asset];
            let mark = cached.mark.unwrap();
            let (symbol, long, qty, amounts, ..) = crate::resident::marked(leg, mark);
            rows.push((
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

pub fn futures_position(
    position: &Detail,
    quotes: &HashMap<String, FuturesQuote>,
) -> LedgerResult<Detail> {
    let (multiple, price, reason, source, reference, day, timestamp, time) = quotes
        .get(&position.0)
        .ok_or_else(|| invalid(format!("{} 缺少估值观测", position.0)))?;
    let mut row = position.clone();
    let (snapshot, _, _, _, _, _, observation) = &mut row.9;
    snapshot.4 = (*multiple > 0.).then_some(*multiple);
    row.7 = *price;
    (row.4, row.5) = value(row.2, *multiple, snapshot.1, *price);
    *observation = (
        observation.0.take(),
        reason.clone(),
        source.clone(),
        *reference,
        day.clone(),
        *timestamp,
        time.clone(),
    );
    Ok(row)
}

pub fn local_positions(header: &mut Header, source: String, day: String, stamp: Option<String>) {
    header.5 = source;
    if let Some(stamp) = stamp {
        // 本地成交后未刷新资金，原快照的费用已不再对应这些仓位。
        header.4 = (stamp, 0.);
        let funds = &mut header.6;
        funds.2 = day;
        funds.3 = None;
        funds.4 = None;
        funds.5.clear();
    }
}

pub fn with_unit_value(position: &Detail, values: &HashMap<String, f64>) -> Option<Detail> {
    let unit = values.get(&position.0).filter(|_| position.4.is_none())?;
    let mut row = position.clone();
    row.4 = Some(row.2 * unit);
    Some(row)
}

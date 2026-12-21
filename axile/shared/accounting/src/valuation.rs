//! 行情选择、估值和增量输出在同一次账本借用中完成。
use crate::{
    assets::{Detail, Header},
    resident::{invalid, LedgerResult, Resident, Updates},
};
use std::collections::HashMap;

pub type Price = (f64, f64, Option<String>);

#[derive(Default)]
pub struct Quotes {
    pub prices: HashMap<String, FuturesMarket>,
    pub stock_ticks: HashMap<String, (f64, f64, String, f64)>,
    pub marks: HashMap<String, (f64, i64)>,
    pub day: String,
}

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

pub type FuturesInput = (Option<f64>, Option<Price>, bool, bool, bool);
pub type FuturesView<'a> = (
    Updates<'a>,
    HashMap<String, Price>,
    bool,
    (f64, f64, &'a str),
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

#[derive(Default, PartialEq)]
pub struct FuturesMarket {
    last: Option<Price>,
    unit: Option<f64>,
    closed: bool,
    valid: bool,
    enabled: bool,
}
impl FuturesMarket {
    fn quote(&self) -> crate::Market {
        crate::Market {
            price: self.last.as_ref().filter(|_| self.enabled).map(|p| p.0),
            unit: self.unit,
            closed: self.closed,
            valid: self.valid,
        }
    }
}
// 只采纳本交易日的基准价，避免把上一日行情带入开盘后的浮盈。
pub(crate) fn futures_prices(
    rows: &mut [crate::assets::Detail],
    day: &str,
) -> HashMap<String, Price> {
    let mut prices = HashMap::new();
    for row in rows {
        let (_, _, _, _, quote_day, timestamp, update) = &row.9 .6;
        let current = !day.is_empty() && quote_day.as_deref() == Some(day);
        row.7 = row.7.filter(|p| current && *p > 0.);
        if let Some(price) = row.7 {
            prices.insert(
                row.0.clone(),
                (price, timestamp.unwrap_or_default() as f64, update.clone()),
            );
        }
    }
    prices
}

impl Resident {
    pub fn stock_tick(
        &mut self,
        symbol: String,
        price: f64,
        timestamp: f64,
        stamp: String,
        valuation_price: f64,
    ) {
        if price.is_finite()
            && price > 0.
            && self
                .account
                .live
                .as_ref()
                .is_some_and(|live| !live.indices(&symbol).is_empty())
            && self
                .quotes
                .stock_ticks
                .get(&symbol)
                .is_none_or(|t| timestamp >= t.1)
        {
            self.quotes
                .stock_ticks
                .insert(symbol, (price, timestamp, stamp, valuation_price));
        }
    }

    pub(crate) fn futures_basis(
        &mut self,
        day: String,
        snapshots: HashMap<String, Price>,
        limit: f64,
    ) {
        if self.quotes.day != day {
            self.quotes.day = day;
            self.quotes.prices.clear();
        }
        for (s, p) in snapshots {
            let market = self.quotes.prices.entry(s).or_default();
            if p.1 <= limit && market.last.as_ref().is_none_or(|old| old.1 < p.1) {
                market.last = Some(p);
            }
        }
    }
    pub fn estimate_futures(
        &mut self,
        revision: u64,
        day: String,
        limit: f64,
        inputs: HashMap<String, FuturesInput>,
    ) -> Option<FuturesView<'_>> {
        if self.revision() != revision || !self.valid() {
            return None;
        }
        let pending = self.reconciling() || !self.settled();
        let live = self.account.live.as_mut().unwrap();
        let markets = &mut self.quotes.prices;
        let basis = self.session.basis.as_ref()?;
        let (base, observed) = basis.observation();
        let cash = (base, live.cash.1, observed);
        for (symbol, (unit, quote, closed, valid, fresh)) in inputs {
            let valid = valid && self.quotes.day == day;
            let m = markets.entry(symbol.clone()).or_default();
            let previous = m.quote();
            if let Some(q) = quote.filter(|q| {
                valid
                    && (fresh || (closed && q.1 > 0. && q.1 <= limit))
                    && m.last.as_ref().is_none_or(|p| q.1 >= p.1)
            }) {
                m.last = Some(q);
            }
            m.unit = unit;
            m.closed = closed;
            m.valid = valid;
            m.enabled = valid && (closed || fresh);
            let reprice = previous != m.quote();
            if reprice {
                live.dirty(&symbol, true);
            }
        }
        let mut rows = Vec::new();
        let mut prices = HashMap::new();
        let (equity, expired, projected) = live.mark_with(
            true,
            |s, _| markets.get(s).map(FuturesMarket::quote).unwrap_or_default(),
            |i, leg, mark| {
                if leg.position.qty == 0. {
                    return;
                }
                if let Some(p) = markets
                    .get(&leg.symbol)
                    .filter(|m| m.enabled)
                    .and_then(|m| m.last.as_ref())
                {
                    prices.insert(leg.symbol.clone(), p.clone());
                }
                rows.push((i, crate::resident::marked(leg, mark)));
            },
        );
        Some(((equity, rows, expired, projected), prices, pending, cash))
    }
    pub fn wallet_mark(&mut self, symbol: String, price: f64, time: i64, now: i64, age: u64) {
        if now.abs_diff(time) > age || self.quotes.marks.get(&symbol).is_some_and(|p| p.1 >= time) {
            return;
        }
        let previous = self.quotes.marks.insert(symbol.clone(), (price, time));
        if let Some(live) = &mut self.account.live {
            live.dirty(&symbol, previous.is_none_or(|p| p.0 != price));
        }
    }
    pub fn clear_marks(&mut self, symbol: Option<&str>) {
        self.quotes
            .marks
            .retain(|s, _| symbol.is_some_and(|k| k != s));
    }
    pub fn estimate_wallet(&mut self, now: i64, age: u64) -> Option<WalletView<'_>> {
        let marks = &self.quotes.marks;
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
            false,
            |s, _| crate::Market {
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

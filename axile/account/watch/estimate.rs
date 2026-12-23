//! 账户订阅从同一份行情选择价格，账本核算后在这里组装展示字段。
use crate::pb::{EquityEstimate, Position};
use crate::runtime::{
    clock::{iso, local},
    ledger::Ledger,
    price::{
        validation::{FUTURE, MAX_AGE},
        PriceData,
    },
    quotes::{Quotes, MARK_MAX_AGE_MS},
    Account, Error, Result,
};
use axile_accounting::{assets::Basis, resident::Marked, Market};
use chrono::NaiveDate;
use serde_json::json;
use std::collections::{HashMap, HashSet};

// 估值与其有效截止时间（Unix 秒）。截止时间只用于唤醒订阅者。
type Estimate = (Option<EquityEstimate>, Option<f64>);

fn waiting(status: &str) -> Estimate {
    (
        Some(EquityEstimate {
            status: status.into(),
            ..Default::default()
        }),
        None,
    )
}

fn direction(long: bool) -> &'static str {
    if long {
        "多头"
    } else {
        "空头"
    }
}

fn position(row: Marked<'_>, price: Option<f64>, stamp: Option<&str>, stock: bool) -> Position {
    let (
        symbol,
        long,
        (volume, today, yesterday, frozen, available),
        (value, cost, average, profit, pnl),
        closed,
        _,
    ) = row;
    Position {
        symbol: symbol.into(),
        direction: direction(long).into(),
        volume,
        available_volume: Some(available),
        market_value: value,
        price,
        quote_time: stamp.map(str::to_owned),
        closed,
        pnl,
        today_volume: today,
        yesterday_volume: yesterday,
        position_price: average,
        position_cost: cost,
        frozen: Some(frozen),
        unrealized_pnl: if stock { profit } else { None },
        daily_holding_pnl: if stock { None } else { profit },
        position_profit: if stock { None } else { profit },
        avg_price: if stock { average } else { None },
        ..Default::default()
    }
}

fn positions(
    quotes: &Quotes,
    ledger: &Ledger,
    stock: bool,
    revision: Option<u64>,
    mut until: Option<f64>,
    select: impl Fn(&Basis, &str, Option<&PriceData>) -> Option<(Market, Option<String>, Option<f64>)>,
) -> Result<Estimate> {
    let mut book = ledger.lock();
    if revision.is_some_and(|r| r != book.revision()) {
        return Ok(waiting("quotes"));
    }
    if !book.valid() {
        return Ok(waiting("refresh"));
    }
    let Some(basis) = book.session.basis.as_ref() else {
        return Ok(waiting("refresh"));
    };
    let (base, observed) = basis.observation();
    let observed = if !stock {
        iso(local(
            axile_storage::parse_time_us(observed).map_err(Error::invalid)?,
        ))
    } else {
        observed.to_owned()
    };
    let available = book.cash().unwrap().1;
    let pending = book.reconciling() || !book.settled();
    let mut prices = HashMap::new();
    {
        let rows = quotes.lock();
        for symbol in book.symbols() {
            let q = rows.get(symbol).and_then(|r| {
                if stock {
                    r.book.as_ref()
                } else {
                    r.last.as_ref()
                }
            });
            let Some((market, stamp, expires)) = select(basis, symbol, q) else {
                return Ok(waiting("refresh"));
            };
            if let Some(end) = expires {
                until = Some(until.map_or(end, |v| v.min(end)));
            }
            prices.insert(symbol.to_owned(), (market, stamp));
        }
    }
    let (equity, rows, expired, projected) = book.mark_updates(|s| prices[s].0)?;
    let positions: Vec<_> = rows
        .into_iter()
        .map(|(_, row)| {
            let (market, stamp) = &prices[row.0];
            if !stock && !row.5 {
                return position(row, None, None, stock);
            }
            position(row, market.price, stamp.as_deref(), stock)
        })
        .collect();
    Ok((
        Some(EquityEstimate {
            status: "ok".into(),
            base,
            observed_at: observed,
            available,
            equity,
            expired,
            projected: projected || (!stock && pending),
            reconciling: pending,
            positions,
            price_basis: stock.then(|| "last".into()),
        }),
        until,
    ))
}

impl Account {
    pub(super) fn estimate(&self) -> Result<Estimate> {
        let mut selected = self.watch.equity_revision.lock().unwrap();
        let Ok(broker) = self.broker() else {
            return Ok(Estimate::default());
        };
        // 排队期间读者可能已经离开或重新订阅，以拿到锁时的需求为准。
        let ready = self
            .watch
            .estimating()
            .then(|| broker.state())
            .transpose()?
            .filter(|s| self.ready_at(Some(s)));
        if self.plugin.manifest["select_equity"] == true {
            let book = self.ledger.lock();
            let revision = (ready.is_some() && book.valid()).then_some(book.revision());
            if *selected != revision {
                let symbols =
                    json!(revision.map(|_| book.symbols().into_iter().collect::<HashSet<_>>()));
                drop(book);
                if !broker
                    .query_json::<bool>("select_equity", symbols)
                    .unwrap_or(false)
                {
                    *selected = None;
                    return Ok(Estimate::default());
                }
                *selected = revision;
            }
        }
        let Some(state) = ready else {
            return Ok(Estimate::default());
        };
        let quotes = &broker.host.quotes;
        let value = match self.plugin.descriptor()["valuation"].as_str() {
            Some("futures") => {
                self.futures_estimate(quotes, state.market_status.as_deref() == Some("ready"))
            }
            Some("wallet") => wallet(quotes, &self.ledger, self.clock.ms()),
            Some("stock") => self.stock_estimate(quotes),
            _ => return Ok(Estimate::default()),
        };
        Ok(value.unwrap_or_default())
    }

    fn stock_estimate(&self, quotes: &Quotes) -> Result<Estimate> {
        let point = self.clock.shanghai();
        let now = point.timestamp_micros() as f64 / 1e6;
        let (closed, end) = self.stock_valuation_window(point);
        positions(
            quotes,
            &self.ledger,
            true,
            None,
            Some(end as f64),
            |basis, symbol, q| {
                let mut market = Market {
                    price: basis.snapshot_price(symbol),
                    closed,
                    ..Default::default()
                };
                let Some(q) = q.filter(|q| {
                    q.timestamp as f64 >= basis.observed_ms()
                        && (closed
                            || (q.timestamp > 0
                                && (-FUTURE..=MAX_AGE)
                                    .contains(&(now - q.timestamp as f64 / 1000.))))
                }) else {
                    return Some((market, None, None));
                };
                // 股票按单精度重估，比较快照时保留原始报价。
                let price = q.stock_reference_price();
                if !price.is_finite() || price <= 0. {
                    return Some((market, None, None));
                }
                if market.price != Some(price) {
                    market.price = Some(price as f32 as f64);
                }
                Some((
                    market,
                    Some(q.update_time.clone()),
                    (!closed).then_some(q.timestamp as f64 / 1000. + MAX_AGE),
                ))
            },
        )
    }

    fn futures_estimate(&self, quotes: &Quotes, ready: bool) -> Result<Estimate> {
        let (day, revision) = self
            .ledger
            .read(|book| (book.current_trading_day().to_owned(), book.revision()));
        if day.is_empty() {
            return Ok(waiting("refresh"));
        }
        let date = NaiveDate::parse_from_str(&day, "%Y%m%d")
            .map_err(|_| Error::invalid("无效的柜台交易日"))?;
        let point = self.clock.shanghai();
        let now = point.timestamp_micros() as f64 / 1e6;
        let result = positions(
            quotes,
            &self.ledger,
            false,
            Some(revision),
            None,
            |basis, symbol, q| {
                let (_, _, windows) = axile_accounting::china_futures::scope(symbol)?;
                let (closed, valid, next) =
                    crate::runtime::schedule::futures_valuation_window(point, date, windows);
                let mut market = Market {
                    unit: None,
                    closed,
                    valid: valid && basis.matches_day(&day),
                    price: None,
                };
                let Some(q) = q.filter(|q| {
                    market.valid
                        && q.timestamp > 0
                        && if q.trading_day.is_empty() {
                            crate::runtime::schedule::trading_day(local(q.timestamp * 1000))
                                .is_ok_and(|d| d == day)
                        } else {
                            q.trading_day == day
                        }
                }) else {
                    return Some((market, None, next));
                };
                let time = q.timestamp as f64 / 1000.;
                let fresh = ready && q.freshness_error(now).is_none();
                if !fresh && !(closed && time <= now) {
                    return Some((market, None, next));
                }
                market.price = Some(q.row.1);
                market.unit = q.volume_multiple.filter(|m| m.is_finite() && *m != 0.);
                let deadline = time.min(q.received_at) + MAX_AGE;
                let expires = if closed {
                    next
                } else {
                    Some(next.map_or(deadline, |end| end.min(deadline)))
                };
                Some((market, Some(q.update_time.clone()), expires))
            },
        )?;
        if self
            .ledger
            .read(|book| book.current_trading_day() != day || book.revision() != revision)
        {
            return Ok(waiting("quotes"));
        }
        Ok(result)
    }
}

fn wallet(quotes: &Quotes, ledger: &Ledger, now: i64) -> Result<Estimate> {
    let mut book = ledger.lock();
    let marks = {
        let rows = quotes.lock();
        book.symbols()
            .into_iter()
            .filter_map(|s| Some((s.to_owned(), rows.get(s)?.mark?)))
            .collect()
    };
    let valid = book.valid();
    let Some(((equity, rows, projected), (base, available, observed), pending)) =
        book.estimate_wallet(&marks, now, MARK_MAX_AGE_MS)
    else {
        return Ok(waiting(if valid { "quotes" } else { "refresh" }));
    };
    let observed = axile_storage::parse_time_us(observed).map_err(Error::invalid)?;
    let until = marks
        .values()
        .map(|m| m.1)
        .min()
        .map(|ms| (ms + MARK_MAX_AGE_MS as i64) as f64 / 1000.);
    let positions: Vec<_> = rows
        .into_iter()
        .map(
            |(s, long, volume, free, avg, (price, time), value, profit, converted)| Position {
                symbol: s.into(),
                direction: direction(long).into(),
                volume,
                available_volume: Some(free),
                avg_price: avg,
                price: Some(price),
                market_value: value,
                quote_time: Some(iso(local(time * 1000))),
                unrealized_pnl: converted,
                open_price: avg,
                mark_price: Some(price),
                native_unrealized_pnl: profit,
                ..Default::default()
            },
        )
        .collect();
    Ok((
        Some(EquityEstimate {
            status: "ok".into(),
            price_basis: Some("mark".into()),
            base,
            available,
            equity,
            observed_at: iso(local(observed)),
            positions,
            projected,
            expired: false,
            reconciling: pending,
        }),
        until,
    ))
}

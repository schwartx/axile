//! 账户订阅从同一份行情选择价格，账本核算后在这里组装展示字段。
use super::Rows;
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

#[derive(Default)]
pub(super) struct Selection {
    revision: Option<u64>,
    prices: Prices,
    marks: HashMap<String, (f64, i64)>,
}

type Selected = (Market, Option<String>);
#[derive(Default)]
pub(super) struct Prices {
    layout: Option<u64>,
    values: HashMap<String, Selected>,
    until: Option<f64>,
    ready: bool,
    time: f64,
    recheck: bool,
}

struct Sample<'a> {
    quotes: &'a Quotes,
    ledger: &'a Ledger,
    now: f64,
    ready: bool,
    stock: bool,
    revision: Option<u64>,
    until: Option<f64>,
}

impl Prices {
    fn refresh(
        &mut self,
        book: &mut axile_accounting::resident::Resident,
        sample: &Sample<'_>,
        select: impl Fn(
            &Basis,
            &str,
            Option<&PriceData>,
            &crate::runtime::quotes::Cache,
        ) -> Option<(Market, Option<String>, Option<f64>)>,
    ) -> bool {
        let Sample {
            quotes,
            stock,
            now,
            ready,
            until,
            ..
        } = *sample;
        let Some(basis) = book.session.basis.as_ref() else {
            return false;
        };
        let layout = book.layout();
        let mut changes = Vec::new();
        {
            let mut cache = quotes.lock();
            // 定时唤醒、时钟回退、切换交易时段和连接代次都可能改变报价选择。
            let refresh = self.layout != layout
                || cache.changes.is_none()
                || self.ready != ready
                || self.recheck
                || now < self.time
                || self.until.is_some_and(|end| now >= end);
            if refresh {
                self.until = until;
                self.recheck = false;
                if self.layout != layout {
                    self.values.clear();
                }
            }
            let rows = &mut *cache;
            let mut pending = rows.changes.take().unwrap_or_default();
            let mut update = |key: std::borrow::Cow<'_, str>| {
                let symbol = key.as_ref();
                let old = self.values.get_mut(symbol);
                if !refresh && old.is_none() {
                    return Some(());
                }
                let q = rows.rows.get(symbol).and_then(|r| {
                    if stock {
                        r.book.as_ref()
                    } else {
                        r.last.as_ref()
                    }
                });
                let (market, stamp, expires) = select(basis, symbol, q, rows)?;
                if let Some(end) = expires {
                    self.until = Some(self.until.map_or(end, |v| v.min(end)));
                }
                // 超前的行情在后续采样时可能恢复有效，即使没有新推送。
                if q.is_some_and(|r| r.timestamp as f64 > now * 1000. || r.received_at > now) {
                    self.recheck = true;
                }
                if let Some(row) = old {
                    if row.0 != market || row.1 != stamp {
                        changes.push((key.into_owned(), row.0 != market));
                        *row = (market, stamp);
                    }
                } else {
                    self.values.insert(key.into_owned(), (market, stamp));
                }
                Some(())
            };
            let ok = if refresh {
                pending.clear();
                book.symbols()
                    .into_iter()
                    .all(|s| update(s.into()).is_some())
            } else {
                pending.drain().all(|s| update(s.into()).is_some())
            };
            rows.changes = Some(pending);
            if !ok {
                self.layout = None;
                book.reset_marks();
                return false;
            }
            self.time = now;
            self.ready = ready;
            self.layout = layout;
        }
        for (s, reprice) in changes {
            book.quote_changed(&s, reprice);
        }
        true
    }
}

fn positions(
    prices: &mut Prices,
    reader: &mut Rows,
    sample: Sample<'_>,
    select: impl Fn(
        &Basis,
        &str,
        Option<&PriceData>,
        &crate::runtime::quotes::Cache,
    ) -> Option<(Market, Option<String>, Option<f64>)>,
) -> Result<Estimate> {
    let Sample {
        ledger,
        stock,
        revision,
        ..
    } = sample;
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
    if !prices.refresh(&mut book, &sample, select) {
        return Ok(waiting("refresh"));
    }
    let previous = reader.mark;
    let (equity, rows, expired, projected) =
        book.mark_updates(&mut reader.mark, |s| prices.values[s].0)?;
    reader.begin(previous);
    let positions: Vec<_> = rows
        .into_iter()
        .map(|(i, row)| {
            reader.index(i);
            let (market, stamp) = &prices.values[row.0];
            if !stock && !row.5 {
                return position(row, None, None, stock);
            }
            let mut result = position(row, market.price, stamp.as_deref(), stock);
            result.valuation_source = market.reference.map(str::to_owned);
            result.valuation_reference = market.reference.map(|_| true);
            result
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
        prices.until,
    ))
}

impl Account {
    pub(super) fn estimate(&self, reader: &mut Rows) -> Result<Estimate> {
        let mut selected = self.watch.selection.lock().unwrap();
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
            if selected.revision != revision {
                let symbols =
                    json!(revision.map(|_| book.symbols().into_iter().collect::<HashSet<_>>()));
                drop(book);
                if !broker
                    .query_json::<bool>("select_equity", symbols)
                    .unwrap_or(false)
                {
                    selected.revision = None;
                    return Ok(Estimate::default());
                }
                selected.revision = revision;
            }
        }
        let Some(state) = ready else {
            return Ok(Estimate::default());
        };
        let quotes = &broker.host.quotes;
        let value = match self.plugin.descriptor()["valuation"].as_str() {
            Some("futures") => self.futures_estimate(
                &mut selected.prices,
                reader,
                quotes,
                state.market_status.as_deref() == Some("ready"),
            ),
            Some("wallet") => wallet(&mut selected, reader, quotes, &self.ledger, self.clock.ms()),
            Some("stock") => self.stock_estimate(&mut selected.prices, reader, quotes),
            _ => return Ok(Estimate::default()),
        };
        Ok(value.unwrap_or_default())
    }

    fn stock_estimate(
        &self,
        prices: &mut Prices,
        reader: &mut Rows,
        quotes: &Quotes,
    ) -> Result<Estimate> {
        let point = self.clock.shanghai();
        let now = point.timestamp_micros() as f64 / 1e6;
        let (closed, end) = self.stock_valuation_window(point);
        positions(
            prices,
            reader,
            Sample {
                quotes,
                ledger: &self.ledger,
                now,
                ready: true,
                stock: true,
                revision: None,
                until: Some(end as f64),
            },
            |basis, symbol, q, _| {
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

    fn futures_estimate(
        &self,
        prices: &mut Prices,
        reader: &mut Rows,
        quotes: &Quotes,
        ready: bool,
    ) -> Result<Estimate> {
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
            prices,
            reader,
            Sample {
                quotes,
                ledger: &self.ledger,
                now,
                ready,
                stock: false,
                revision: Some(revision),
                until: None,
            },
            |basis, symbol, q, cache| {
                let (_, _, windows) = axile_accounting::china_futures::scope(symbol)?;
                let (closed, valid, next) =
                    crate::runtime::schedule::futures_valuation_window(point, date, windows);
                let mut market = Market {
                    unit: None,
                    closed,
                    valid: valid && basis.matches_day(&day),
                    reference: None,
                    price: None,
                };
                if market.valid && self.plugin.id() == "ctp" {
                    if let Some(previous) =
                        crate::runtime::schedule::reference_day(point, date, windows)
                    {
                        market.closed = true;
                        if let Some((price, source)) = cache
                            .close(symbol, previous)
                            .map(|p| (p, "ctp_day_close"))
                            .or_else(|| basis.reference_price(symbol))
                        {
                            market.price = Some(price);
                            market.reference = Some(source);
                        }
                        return Some((market, None, next));
                    }
                }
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

fn wallet(
    selected: &mut Selection,
    reader: &mut Rows,
    quotes: &Quotes,
    ledger: &Ledger,
    now: i64,
) -> Result<Estimate> {
    let mut book = ledger.lock();
    let marks = &mut selected.marks;
    {
        let mut cache = quotes.lock();
        let layout = book.layout();
        let refresh = selected.prices.layout != layout || cache.changes.is_none();
        let cache = &mut *cache;
        let pending = cache.changes.get_or_insert_with(HashSet::new);
        if refresh {
            pending.clear();
            if selected.prices.layout == layout {
                book.reset_marks();
            }
            marks.clear();
            for s in book.symbols() {
                if let Some(m) = cache.rows.get(s).and_then(|r| r.mark) {
                    marks.insert(s.to_owned(), m);
                }
            }
            selected.prices.layout = book.layout();
        } else {
            for s in pending.drain() {
                if !book.has_symbol(&s) {
                    continue;
                }
                let mark = cache.rows.get(&s).and_then(|r| r.mark);
                let old = marks.get(&s).copied();
                if old != mark {
                    book.quote_changed(&s, old.map(|m| m.0) != mark.map(|m| m.0));
                    if let Some(m) = mark {
                        marks.insert(s, m);
                    } else {
                        marks.remove(&s);
                    }
                }
            }
        }
    }
    let previous = reader.mark;
    let valid = book.valid();
    let Some(((equity, rows, projected), (base, available, observed), pending)) =
        book.estimate_wallet(&mut reader.mark, marks, now, MARK_MAX_AGE_MS)
    else {
        return Ok(waiting(if valid { "quotes" } else { "refresh" }));
    };
    reader.begin(previous);
    let observed = axile_storage::parse_time_us(observed).map_err(Error::invalid)?;
    let until = marks
        .values()
        .map(|m| m.1)
        .min()
        .map(|ms| (ms + MARK_MAX_AGE_MS as i64) as f64 / 1000.);
    let positions: Vec<_> = rows
        .into_iter()
        .map(
            |(i, s, long, volume, free, avg, (price, time), value, profit, converted)| {
                reader.index(i);
                Position {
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
                }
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

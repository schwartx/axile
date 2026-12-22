use super::*;
use axile_accounting::{
    assets::{self, BasisRow, Detail, FeeRow},
    engine::{Action, Sweep},
    valuation,
    wallet::{WalletDetail, WalletFunds, WalletSnapshot},
    Turnover,
};
use serde::Deserialize;
use std::collections::BTreeMap;

type Wallet = (WalletSnapshot, WalletFunds, Vec<WalletDetail>);

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Assets {
    Snapshot(Box<assets::BasisRow<String>>),
    Wallet(Box<Wallet>),
    Cash(Value),
}

#[derive(Deserialize)]
struct Cash {
    total: f64,
    available: f64,
    currency: String,
    trading_day: String,
    commission: Option<f64>,
}

#[derive(Deserialize)]
struct Position {
    symbol: String,
    long: bool,
    volume: f64,
    today_volume: f64,
    frozen: f64,
    trading_day: String,
    exchange_id: String,
    hedge_flag: Option<String>,
    position_cost: Option<f64>,
    position_profit: Option<f64>,
    commission: Option<f64>,
    open_volume: Option<f64>,
    open_amount: Option<f64>,
    close_volume: Option<f64>,
    close_amount: Option<f64>,
}

// 金额必须有完整分项，结算价和费率必须各分项相同，才能作为整仓属性。
fn position_attributes(rows: &[Value], mut result: Value) -> Value {
    for name in [
        "previous_volume",
        "open_cost",
        "close_profit",
        "close_profit_by_date",
        "close_profit_by_trade",
        "margin",
        "exchange_margin",
        "frozen_margin",
        "frozen_cash",
        "frozen_commission",
        "commission",
        "long_frozen",
        "short_frozen",
        "strike_frozen",
        "strike_frozen_amount",
        "abandon_frozen",
        "open_volume",
        "close_volume",
        "open_amount",
        "close_amount",
        "tas_volume",
        "tas_cost",
    ] {
        if let Some(total) = rows
            .iter()
            .map(|row| row[name].as_f64())
            .sum::<Option<f64>>()
        {
            result[name] = json!(total);
        }
    }
    for name in [
        "trading_day",
        "exchange_id",
        "settlement_price",
        "previous_settlement_price",
        "margin_rate_money",
        "margin_rate_volume",
    ] {
        let first = &rows[0][name];
        if !first.is_null() && rows.iter().all(|row| row[name] == *first) {
            result[name] = first.clone();
        }
    }
    result
}

fn changed() -> Error {
    Error::unavailable("资金查询期间收到了新的回报或执行状态已变，请重新核对")
}

impl Broker {
    pub fn initial_assets(&self, key: &str, positions: bool) -> Result<BasisRow> {
        let a = self.account()?;
        if a.ledger
            .lock()
            .initial_execution(Some(key), positions)?
            .is_some()
        {
            return Ok(a.ledger.assets(None, Some(key))?);
        }
        if a.plugin.manifest["check_orders"] == true && !a.ledger.lock().orders_idle(true) {
            self.sweep(&a)?;
            if !a.ledger.lock().orders_idle(true) {
                return Err(Error::unavailable("上轮委托或成交尚未核清，已阻断本次下单"));
            }
        }
        self.assets(Some(key), false)
    }

    fn sweep(&self, a: &Account) -> Result<()> {
        self.refresh_orders(None, None)?;
        let mut sweep = Sweep::begin(&mut a.ledger.lock())?;
        let result = loop {
            let action = sweep.next(&a.ledger.lock(), false);
            let response = match action {
                Some(Action::Cancel(key, _)) => self.cancel_order(&key, None, None, &mut || Ok(())),
                Some(Action::Reconcile(key)) => self.reconcile_order(&key, None),
                Some(Action::Trades(key)) => self.repair_order_trades(&key, None),
                None => break Ok(()),
                _ => unreachable!(),
            };
            if let Err(e) = response {
                if e.interrupts_execution() {
                    break Err(e);
                }
                // 拒撤或超时仍需查询真实终态，不能跳过其余旧委托。
                sweep.respond(Some((&e).into()));
            }
        };
        let mut book = a.ledger.lock();
        book.cancel_deltas();
        result?;
        if let Some((restricted, details)) = sweep.pending(&book) {
            let message = format!("旧委托尚未确认结束，停止新增委托：{details}");
            return Err(if restricted {
                Error::blocked("COMMON.CANCEL.RESTRICTED", message)
            } else {
                Error::unavailable(message)
            });
        }
        Ok(())
    }

    pub fn assets(&self, execution: Option<&str>, refresh: bool) -> Result<BasisRow> {
        let a = self.account()?;
        let ledger = &a.ledger;
        if !refresh && !ledger.lock().complete() {
            self.refresh_orders(None, None)?;
        }
        let (revision, day) = {
            let mut book = ledger.lock();
            let revision = if refresh {
                book.execution_revision(execution)?
            } else {
                book.revision()
            };
            (revision, book.current_trading_day().to_owned())
        };
        let response = self.query(
            "assets",
            json!({"refresh":refresh,"execution_id":execution}),
        )?;
        let assets = serde_json::from_value(response.value)?;
        let scope = execution.map(String::from);
        let cash_only = refresh && !matches!(assets, Assets::Wallet(_));
        // 柜台请求完成后才加锁，安装与读取使用同一版本。
        let (mut book, before);
        let installed = match assets {
            Assets::Wallet(snapshot) => {
                let (wallet, funds, details) = *snapshot;
                (book, before) = ledger.begin_report();
                book.wallet_snapshot(wallet, funds, details, revision, (scope, refresh))?
            }
            Assets::Snapshot(basis) => {
                let (_, _, _, _, _, source, funds) = &basis.0;
                if assets::DEGRADED_SOURCES.contains(&source.as_str()) || (!refresh && !funds.9) {
                    return Err(Error::unavailable("账户缺少已确认的资产快照"));
                }
                let basis = assets::map_payload(*basis, |s| s.as_str().into());
                (book, before) = ledger.begin_report();
                if refresh {
                    let (total, available, _, _, stamp, _, funds) = basis.0;
                    book.refresh_cash(
                        revision,
                        execution,
                        (total, available),
                        (stamp, funds.0, day, funds.3, funds.4, funds.6),
                    )?
                } else {
                    let stock =
                        a.market_schedule == axile_accounting::market::MarketSchedule::CnStock;
                    let confirmed = response
                        .trades
                        .map(|fills| fills.into_iter().map(|fill| fill.row).collect());
                    book.install_assets(
                        basis,
                        &day,
                        (scope, Some(revision)),
                        confirmed,
                        stock,
                        None,
                    )?
                }
            }
            Assets::Cash(raw) => {
                let cash = Cash::deserialize(&raw)?;
                if day != cash.trading_day {
                    return Err(Error::unavailable("账户查询交易日与当前会话不一致"));
                }
                let observed = (a.clock.now(), a.clock.time_us() as f64 / 1000.);
                let raw = raw.to_string();
                if refresh {
                    (book, before) = ledger.begin_report();
                    book.refresh_cash(
                        revision,
                        execution,
                        (cash.total, cash.available),
                        (
                            observed,
                            raw.as_str().into(),
                            day,
                            cash.commission,
                            Some(cash.currency),
                            None,
                        ),
                    )?
                } else {
                    let (basis, totals) =
                        self.positions(&a, cash, observed, &raw, execution.is_some())?;
                    let fills = if totals.as_ref().is_none_or(|t| ledger.lock().needs_fills(t)) {
                        Some(
                            self.recent_fills(None)?
                                .into_iter()
                                .map(|f| f.row)
                                .collect(),
                        )
                    } else {
                        None
                    };
                    (book, before) = ledger.begin_report();
                    book.install_assets(
                        basis,
                        &day,
                        (scope, Some(revision)),
                        fills,
                        false,
                        Some((totals.as_ref(), a.clock.ms() as f64)),
                    )?
                }
            }
        };
        if !installed {
            return Err(changed());
        }
        let snapshot =
            crate::runtime::ledger::snapshot::own_assets(book.read_assets(None, execution)?);
        if let Some(replay) = ledger.replay() {
            if cash_only {
                replay.capture_cash((snapshot.0 .0, snapshot.0 .1), revision);
            } else {
                replay.capture_basis(&snapshot);
            }
        }
        ledger.finish_report(book, before)?;
        a.balances_changed();
        Ok(snapshot)
    }

    // 同一合约的多空两侧共用一次估值。柜台快照失败时保留已有参考价。
    fn position_quote(
        &self,
        a: &Account,
        symbol: &str,
        specs: &crate::instrument::Rows,
        cache_only: bool,
    ) -> (Option<f64>, assets::Observation) {
        let missing = |reason: &str| {
            (
                None,
                (None, Some(reason.to_owned()), None, false, None, None, None),
            )
        };
        if !specs.get(symbol).is_some_and(|s| s.multiplier > 0.) {
            return missing("missing_multiplier");
        }
        let cache = a.quotes.lock().unwrap().clone();
        let now = || a.clock.time_us() as f64 / 1e6;
        let mut quote = cache.last(symbol);
        if !cache_only
            && quote
                .as_ref()
                .is_none_or(|q| q.freshness_error(now()).is_some())
        {
            let result = self.request_quotes(&[symbol], QuoteUse::Snapshot, specs);
            quote = cache.last(symbol);
            if result.is_err() && quote.is_none() {
                return missing("quote_query_failed");
            }
        }
        let Some(q) = quote else {
            return missing("missing_quote");
        };
        let reference = q.freshness_error(now()).is_some();
        (
            Some(q.row.1),
            (
                None,
                None,
                Some(format!("{}_last_price", a.plugin.id())),
                reference,
                Some(q.trading_day),
                Some(q.timestamp),
                Some(q.update_time),
            ),
        )
    }

    fn positions(
        &self,
        a: &Account,
        cash: Cash,
        observed: (String, f64),
        raw: &str,
        cache_only: bool,
    ) -> Result<(BasisRow, Option<Turnover>)> {
        let rows: Vec<Value> = serde_json::from_value(self.query("positions", Value::Null)?.value)?;
        let mut groups = BTreeMap::<(String, bool), Vec<(Position, Value)>>::new();
        for value in rows {
            let row = Position::deserialize(&value)?;
            if row.symbol.is_empty()
                || row.trading_day != cash.trading_day
                || row.volume < 0.
                || row.frozen < 0.
                || !(0.0..=row.volume).contains(&row.today_volume)
            {
                return Err(Error::invalid("柜台持仓交易日或今昨仓数量无效"));
            }
            groups
                .entry((row.symbol.clone(), row.long))
                .or_default()
                .push((row, value));
        }
        let mut keys = groups.keys().map(|k| k.0.clone()).collect::<Vec<_>>();
        keys.dedup();
        let specs = self.specs(&keys)?;
        if !cache_only {
            let mut held: Vec<_> = groups
                .iter()
                .filter(|(_, rows)| rows.iter().any(|(p, _)| p.volume > 0.))
                .map(|((s, _), _)| s.as_str())
                .collect();
            held.dedup();
            // 估值订阅失败不影响持仓事实，缺价合约仍可逐个查快照。
            let _ = self.request_quotes(&held, QuoteUse::Valuation, &specs);
        }
        let mut details = Vec::<Detail>::new();
        let mut closed = Vec::new();
        let mut totals = Vec::new();
        let mut observations = std::collections::HashMap::new();
        for ((symbol, long), group) in groups {
            let unit = specs.get(&symbol).map(|s| s.multiplier);
            let mut fees = Vec::new();
            let mut native = Vec::new();
            let (mut volume, mut today, mut frozen) = (0., 0., 0.);
            for (p, v) in group {
                let fee: FeeRow = (
                    (
                        symbol.clone(),
                        if long { "多头" } else { "空头" }.into(),
                        unit,
                    ),
                    (Some(p.trading_day), Some(p.exchange_id), p.hedge_flag),
                    (
                        Some(p.volume),
                        p.position_cost,
                        p.position_profit,
                        p.commission,
                    ),
                    (p.open_volume, p.open_amount, p.close_volume, p.close_amount),
                );
                totals.push((
                    symbol.clone(),
                    long,
                    unit,
                    p.open_volume,
                    p.open_amount,
                    p.close_volume,
                    p.close_amount,
                ));
                if p.volume == 0. {
                    closed.push(fee);
                    continue;
                }
                volume += p.volume;
                today += p.today_volume;
                frozen += p.frozen;
                fees.push(fee);
                native.push(v);
            }
            if native.is_empty() {
                continue;
            }
            let cost: Option<f64> = fees.iter().map(|fee| fee.2 .1).sum();
            let profit: Option<f64> = fees.iter().map(|fee| fee.2 .2).sum();
            let attrs = position_attributes(
                &native,
                json!({
                    "volume":volume, "today_volume":today, "frozen":frozen,
                    "position_cost":cost, "position_profit":profit,
                }),
            );
            let exchange = attrs["exchange_id"].as_str().unwrap_or_default().to_owned();
            let settlement = attrs["previous_settlement_price"].as_f64();
            let evidence =
                json!({"native_positions":native,"position_attributes":attrs}).to_string();
            let (price, observation) = observations
                .entry(symbol.clone())
                .or_insert_with(|| self.position_quote(a, &symbol, &specs, cache_only))
                .clone();
            let (value, average) = valuation::value(volume, unit.unwrap_or_default(), cost, price);
            let data = (
                (Some(today), cost, settlement, profit, unit),
                cash.trading_day.clone(),
                exchange,
                String::new(),
                Some(frozen),
                fees,
                observation,
            );
            details.push((
                symbol,
                long,
                volume,
                (volume - frozen).max(0.),
                value,
                average,
                evidence.as_str().into(),
                price,
                None,
                data,
            ));
        }
        let funds = (
            raw.into(),
            a.plugin.id().to_owned(),
            cash.trading_day,
            cash.commission,
            Some(cash.currency.clone()),
            closed,
            None,
            Default::default(),
            None,
            true,
        );
        let header = (
            cash.total,
            cash.available,
            assets::total_position_value(details.iter()),
            cash.currency,
            observed,
            "real".into(),
            funds,
        );
        Ok(((header, details), Turnover::new(totals)))
    }
}

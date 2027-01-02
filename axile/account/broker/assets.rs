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
    Snapshot(Box<assets::BasisRow>),
    Liquidation(Box<assets::BasisRow>),
    Wallet(Box<Wallet>),
    Cash(Cash),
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
    previous_settlement_price: Option<f64>,
    position_cost: Option<f64>,
    position_profit: Option<f64>,
    commission: Option<f64>,
    open_volume: Option<f64>,
    open_amount: Option<f64>,
    close_volume: Option<f64>,
    close_amount: Option<f64>,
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
        if a.plugin.manifest["check_orders"] == true && !a.ledger.lock().portfolio_idle(true) {
            self.sweep(&a)?;
            if !a.ledger.lock().portfolio_idle(true) {
                return Err(Error::unavailable("上轮委托或成交尚未核清，已阻断本次下单"));
            }
        }
        if a.plugin.descriptor()["valuation"] != "wallet" {
            return self.assets(Some(key), false);
        }
        let pending = a.ledger.read(|book| {
            book.pending(None)
                .into_iter()
                .filter(|row| {
                    book.order_execution(&row.key)
                        .is_some_and(|owner| owner != key)
                })
                .map(|row| (row.key, row.filled))
                .collect::<Vec<_>>()
        });
        if let Some(snapshot) = self.try_assets(Some(key), false)? {
            return Ok(snapshot);
        }
        // 旧挂单在首次查询中成交会使绝对快照过期。仅在原执行尚未绑定账本、
        // 旧单已终态且逐笔和持仓核清时重读一次。第二次变化仍按原规则拒绝。
        let settled = a.ledger.read(|book| {
            book.execution().is_none()
                && book.portfolio_idle(false)
                && book.error().is_none()
                && book.readable(None)
                && pending.iter().any(|(id, filled)| {
                    book.terminal_order(id)
                        .is_some_and(|row| row.filled > *filled)
                })
        });
        if !settled || !a.ready()? {
            return Err(changed());
        }
        a.risk
            .primary()
            .filter(|session| session.identity.execution_id.as_deref() == Some(key))
            .ok_or_else(changed)?
            .checkpoint()?;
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

    pub(in crate::runtime) fn confirm_missing_orders(
        &self,
        a: &Account,
        includes: impl Fn(&str) -> bool,
    ) -> Result<()> {
        let keys = a.ledger.read(|book| {
            book.session
                .unconfirmed_orders(None)
                .filter(|key| includes(&key.0))
                .cloned()
                .collect::<Vec<_>>()
        });
        for key in keys {
            self.reconcile_order(&key, None)?;
        }
        Ok(())
    }

    // 断线时成交的旧委托可能已从在途列表消失。近期成交只补活动明细，
    // 需按原委托补齐账本逐笔，再用柜台绝对持仓校准，不能在快照后重复增减。
    pub(in crate::runtime) fn repair_order_gaps(
        &self,
        a: &Account,
        includes: impl Fn(&str) -> bool,
    ) -> Result<()> {
        self.confirm_missing_orders(a, &includes)?;
        let missing = a.ledger.read(|book| {
            book.account
                .missing_orders()
                .into_iter()
                .filter(|key| includes(&key.0))
                .cloned()
                .collect::<Vec<_>>()
        });
        for key in missing {
            self.repair_order_trades(&key, None)?;
        }
        Ok(())
    }

    fn repair_wallet_gaps(&self, a: &Account) -> Result<()> {
        self.repair_order_gaps(a, |_| true)?;
        if !a.ledger.read(|book| book.settled() && !book.blocked()) {
            return Err(Error::unavailable(
                "委托累计与逐笔成交尚未核清，无法校准钱包",
            ));
        }
        Ok(())
    }

    // 补查后再读账本。重连时即使基准仍有效，也要在逐笔核清后重新校准。
    pub(in crate::runtime) fn refresh_reconciled_assets(
        &self,
        a: &Account,
        reconnect: bool,
    ) -> Result<()> {
        if a.ledger
            .read(|book| book.needs_asset_refresh() || reconnect && book.settled())
        {
            self.assets(None, false)?;
        }
        Ok(())
    }

    pub fn assets(&self, execution: Option<&str>, refresh: bool) -> Result<BasisRow> {
        self.try_assets(execution, refresh)?.ok_or_else(changed)
    }

    pub(super) fn value_simulation(&self) -> Result<()> {
        self.read_assets(None, false, true)?.ok_or_else(changed)?;
        Ok(())
    }

    fn try_assets(&self, execution: Option<&str>, refresh: bool) -> Result<Option<BasisRow>> {
        self.read_assets(execution, refresh, false)
    }

    fn read_assets(
        &self,
        execution: Option<&str>,
        refresh: bool,
        background: bool,
    ) -> Result<Option<BasisRow>> {
        let a = self.account()?;
        let ledger = &a.ledger;
        let _trace = crate::runtime::trace::observe(axile_accounting::decision::current());
        if !refresh && !ledger.lock().complete() {
            // @trace 委托未核清，先刷新委托
            trace!();
            self.refresh_orders(None, None)?;
        }
        if execution.is_none() && !refresh && a.plugin.descriptor()["valuation"] == "wallet" {
            self.repair_wallet_gaps(&a)?;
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
        let response = if background {
            self.request("assets", &json!({"background":true}), None, None)?
        } else {
            self.query(
                "assets",
                json!({"refresh":refresh,"execution_id":execution}),
            )?
        };
        let assets = serde_json::from_value(response.value)?;
        let liquidated = matches!(assets, Assets::Liquidation(_));
        if liquidated && (refresh || a.plugin.manifest["signal"] != true) {
            return Err(Error::invalid("无效的模拟强平快照"));
        }
        let scope = execution.filter(|_| !liquidated).map(String::from);
        // 同步模拟柜台持有结算后的可卖量、均价和市值，实盘收尾仍只刷新资金。
        let simulated = a.plugin.manifest["signal"] == true;
        let cash_only = refresh && !simulated && !matches!(assets, Assets::Wallet(_));
        // 所有柜台查询在账本锁外完成。安装、读取和发布使用同一份账本。
        let observed = || (a.clock.now(), a.clock.time_us() as f64 / 1000.);
        let positions = match &assets {
            Assets::Cash(cash) if day != cash.trading_day => {
                return Err(Error::unavailable("账户查询交易日与当前会话不一致"));
            }
            Assets::Cash(cash) if !refresh => {
                let (basis, totals) = self.positions(&a, cash, observed(), execution.is_some())?;
                let fills = if totals.as_ref().is_none_or(|t| ledger.lock().needs_fills(t)) {
                    Some(
                        self.recent_fills(None, &Value::Null)?
                            .into_iter()
                            .map(|f| f.row)
                            .collect(),
                    )
                } else {
                    None
                };
                Some((basis, totals, fills))
            }
            _ => None,
        };
        let (snapshot, _) = ledger.apply_report(None, |book, _| {
            let installed = match assets {
                Assets::Wallet(snapshot) => {
                    let (wallet, funds, details) = *snapshot;
                    book.wallet_snapshot(wallet, funds, details, revision, (scope, refresh))?
                }
                Assets::Snapshot(basis) | Assets::Liquidation(basis) => {
                    let (.., source, (.., confirmed, _)) = &basis.0;
                    if assets::DEGRADED_SOURCES.contains(&source.as_str())
                        || (!refresh && !confirmed)
                    {
                        // @trace 缺少已确认的资产快照，账本保持不变
                        trace!(refresh, confirmed);
                        return Err(Error::unavailable("账户缺少已确认的资产快照"));
                    }
                    let basis = *basis;
                    if liquidated {
                        // The broker settled these independent closes while valuing the account.
                        // Reconcile their order/trade pairs before accepting the absolute snapshot.
                        let fills = response.trades.unwrap_or_default();
                        if book.revision() != revision || fills.len() != response.orders.len() {
                            return Ok(None);
                        }
                        for (fill, order) in fills.into_iter().zip(response.orders) {
                            let terms = axile_accounting::resident::TradeTerms::Instrument {
                                unit: fill.unit,
                                cash_stock: false,
                                require_close_split: false,
                            };
                            book.record_trade(fill.row, terms, Some((order, a.clock.now())))?;
                        }
                        let current = book.revision();
                        book.install_assets(basis, &day, (None, Some(current)), None, false, None)?
                    } else if refresh && simulated {
                        book.refresh_simulated_positions(revision, execution, basis, &day)?
                    } else if refresh {
                        let (total, available, _, _, stamp, _, funds) = basis.0;
                        book.refresh_cash(
                            revision,
                            execution,
                            (total, available),
                            (stamp, day, funds.2, funds.3, funds.5),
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
                Assets::Cash(cash) => {
                    if let Some((basis, totals, fills)) = positions {
                        book.install_assets(
                            basis,
                            &day,
                            (scope, Some(revision)),
                            fills,
                            false,
                            Some((totals.as_ref(), a.clock.ms() as f64)),
                        )?
                    } else {
                        book.refresh_cash(
                            revision,
                            execution,
                            (cash.total, cash.available),
                            (observed(), day, cash.commission, Some(cash.currency), None),
                        )?
                    }
                }
            };
            // @trace $采用快照
            trace!(revision, refresh, installed);
            if !installed {
                return Ok(None);
            }
            let snapshot = crate::runtime::ledger::snapshot::own_assets(
                book.read_assets(None, execution.filter(|_| !liquidated))?,
            );
            if let Some(replay) = ledger.replay() {
                if cash_only {
                    replay.capture_cash((snapshot.0 .0, snapshot.0 .1), revision);
                } else {
                    replay.capture_basis(&snapshot);
                }
            }
            Ok(Some(snapshot))
        })?;
        let Some(snapshot) = snapshot else {
            return Ok(None);
        };
        a.balances_changed();
        if liquidated {
            a.orders_changed();
            if execution.is_some() {
                return Err(Error::unavailable("本轮发生强平，不再调仓"));
            }
        }
        Ok(Some(snapshot))
    }

    // 同一合约的多空两侧共用一次估值。柜台快照失败时保留已有参考价。
    fn position_quote(
        &self,
        a: &Account,
        symbol: &str,
        specs: &crate::instrument::Rows,
        cache_only: bool,
        trading_day: &str,
        settlement: Option<f64>,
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
        let cache = &self.host.quotes;
        let now = || a.clock.time_us() as f64 / 1e6;
        let mut quote = cache.last(symbol);
        if !cache_only
            && quote
                .as_ref()
                .is_none_or(|q| q.freshness_error(now()).is_some())
        {
            let result = self.request_quotes(&[symbol], QuoteUse::Snapshot, specs);
            quote = cache.last(symbol);
            if result.is_err() && quote.is_none() && a.plugin.id() != "ctp" {
                return missing("quote_query_failed");
            }
        }
        if a.plugin.id() == "ctp" {
            let day = chrono::NaiveDate::parse_from_str(trading_day, "%Y%m%d").ok();
            let previous = day
                .zip(axile_accounting::china_futures::scope(symbol))
                .and_then(|(day, (_, _, windows))| {
                    crate::runtime::schedule::reference_day(a.clock.shanghai(), day, windows)
                });
            if let Some(previous) = previous {
                let close = cache.lock().close(symbol, previous);
                let source = if close.is_some() {
                    "ctp_day_close"
                } else {
                    "ctp_pre_settlement"
                };
                return match close.or(settlement) {
                    Some(price) => (
                        Some(price),
                        (None, None, Some(source.into()), true, None, None, None),
                    ),
                    None => missing("missing_quote"),
                };
            }
            quote = quote
                .filter(|q| q.trading_day == trading_day && q.timestamp as f64 <= now() * 1000.);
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
        cash: &Cash,
        observed: (String, f64),
        cache_only: bool,
    ) -> Result<(BasisRow, Option<Turnover>)> {
        let rows: Vec<Position> = self.query_json("positions", Value::Null)?;
        let mut groups = BTreeMap::<(String, bool), Vec<Position>>::new();
        for row in rows {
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
                .push(row);
        }
        let mut keys = groups.keys().map(|k| k.0.clone()).collect::<Vec<_>>();
        keys.dedup();
        let specs = self.specs(&keys)?;
        if !cache_only {
            let mut held: Vec<_> = groups
                .iter()
                .filter(|(_, rows)| rows.iter().any(|p| p.volume > 0.))
                .map(|((s, _), _)| s.as_str())
                .collect();
            held.dedup();
            // 估值订阅失败不影响持仓事实，缺价合约仍可逐个查快照。
            let _ = self.request_quotes(&held, QuoteUse::Valuation, &specs);
        }
        let mut details = Vec::<Detail>::new();
        let mut closed = Vec::new();
        let mut totals = Vec::new();
        // 多空、投保分行时，同合约只能使用一致的昨结。
        let mut settlements = std::collections::HashMap::new();
        for p in groups.values().flatten().filter(|p| p.volume > 0.) {
            if let Some(price) = p.previous_settlement_price.filter(|v| *v > 0.) {
                let agreed = settlements.entry(p.symbol.clone()).or_insert(Some(price));
                if *agreed != Some(price) {
                    *agreed = None;
                }
            }
        }
        let mut observations = std::collections::HashMap::new();
        for ((symbol, long), group) in groups {
            let unit = specs.get(&symbol).map(|s| s.multiplier);
            let mut fees = Vec::new();
            let mut exchange = String::new();
            let mut settlement = None;
            let (mut volume, mut today, mut frozen) = (0., 0., 0.);
            for p in group {
                if p.volume > 0. {
                    if fees.is_empty() {
                        exchange.clone_from(&p.exchange_id);
                        settlement = p.previous_settlement_price;
                    } else {
                        if exchange != p.exchange_id {
                            exchange.clear();
                        }
                        if settlement != p.previous_settlement_price {
                            settlement = None;
                        }
                    }
                }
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
            }
            if fees.is_empty() {
                continue;
            }
            let cost: Option<f64> = fees.iter().map(|fee| fee.2 .1).sum();
            let profit: Option<f64> = fees.iter().map(|fee| fee.2 .2).sum();
            let (price, observation) = observations
                .entry(symbol.clone())
                .or_insert_with(|| {
                    self.position_quote(
                        a,
                        &symbol,
                        &specs,
                        cache_only,
                        &cash.trading_day,
                        settlements.get(&symbol).copied().flatten(),
                    )
                })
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
                price,
                None,
                data,
            ));
        }
        let funds = (
            a.plugin.id().to_owned(),
            cash.trading_day.clone(),
            cash.commission,
            Some(cash.currency.clone()),
            closed,
            None,
            Default::default(),
            None,
            true,
            None,
        );
        let header = (
            cash.total,
            cash.available,
            assets::total_position_value(details.iter()),
            cash.currency.clone(),
            observed,
            "real".into(),
            funds,
        );
        Ok(((header, details), Turnover::new(totals)))
    }
}

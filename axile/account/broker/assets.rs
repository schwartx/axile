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

type Wallet = (
    WalletSnapshot,
    WalletFunds<String>,
    Vec<WalletDetail<String>>,
);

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
    today: f64,
    frozen: f64,
    trading_day: String,
    exchange_id: String,
    hedge_flag: Option<String>,
    position_cost: Option<f64>,
    previous_settlement_price: Option<f64>,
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
    pub fn initial_assets(&self, key: &str, positions: bool, _quantity: bool) -> Result<Value> {
        let a = self.account()?;
        if a.ledger
            .lock()
            .initial_execution(Some(key), positions)?
            .is_some()
        {
            return a.ledger.assets_snapshot();
        }
        if a.descriptor()["check_orders"] == true && !a.ledger.lock().orders_idle(true) {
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
        loop {
            let action = sweep.next(&a.ledger.lock(), false);
            match action {
                Some(Action::Cancel(key, _)) => {
                    self.cancel_order(&key, "", None, &mut || Ok(()))?;
                }
                Some(Action::Reconcile(key)) => self.reconcile_order(&key, None)?,
                Some(Action::Trades(key)) => self.repair_order_trades(&key, None)?,
                _ => break,
            }
            sweep.respond(None);
        }
        let pending = sweep.pending(&a.ledger.lock());
        a.ledger.lock().cancel_deltas();
        if let Some((_, e)) = pending {
            return Err(Error::unavailable(e));
        }
        Ok(())
    }

    pub fn assets(&self, execution: Option<&str>, refresh: bool) -> Result<Value> {
        let a = self.account()?;
        let ledger = &a.ledger;
        if !refresh && !ledger.lock().complete() {
            self.refresh_orders(None, None)?;
        }
        let revision = if refresh {
            ledger.lock().execution_revision(execution)?
        } else {
            ledger.lock().revision()
        };
        let scope = execution.map(String::from);
        let before = ledger.cursor();
        let mut refreshed_cash = None;
        let response = self.query(
            "assets",
            json!({"refresh":refresh,"execution_id":execution}),
        )?;
        let installed = match serde_json::from_value(response.value)? {
            Assets::Snapshot(basis) => {
                let basis = assets::map_payload(*basis, |s| s.as_str().into());
                let day = ledger.lock().current_trading_day().to_owned();
                if refresh {
                    let (total, available, _, _, stamp, _, funds) = basis.0;
                    refreshed_cash = Some((total, available));
                    ledger
                        .lock()
                        .refresh_cash(
                            revision,
                            (total, available),
                            (stamp, funds.0, day, funds.3, funds.4, funds.6),
                        )?
                        .is_some()
                } else {
                    let stock =
                        a.market_schedule == axile_accounting::market::MarketSchedule::CnStock;
                    let confirmed = (!response.trades.is_empty()).then_some(response.trades);
                    ledger.lock().install_assets(
                        basis,
                        &day,
                        (scope, Some(revision)),
                        confirmed,
                        stock,
                        None,
                    )?
                }
            }
            Assets::Wallet(snapshot) => self.wallet(*snapshot, revision, scope, refresh)?,
            Assets::Cash(raw) => {
                let cash: Cash = serde_json::from_value(raw.clone())?;
                let day = ledger.lock().current_trading_day().to_owned();
                if day != cash.trading_day {
                    return Err(Error::unavailable("账户查询交易日与当前会话不一致"));
                }
                let observed = (a.clock.now(), a.clock.time_us() as f64 / 1000.);
                let raw = raw.to_string();
                if refresh {
                    refreshed_cash = Some((cash.total, cash.available));
                    ledger
                        .lock()
                        .refresh_cash(
                            revision,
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
                        .is_some()
                } else {
                    let (basis, totals) = self.positions(&a, cash, observed, &raw)?;
                    let fills = if totals.as_ref().is_none_or(|t| ledger.lock().needs_fills(t)) {
                        Some(self.recent("recent_trades", None)?.trades)
                    } else {
                        None
                    };
                    ledger.lock().install_assets(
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
        if let Some(r) = ledger.replay() {
            if let Some(cash) = refreshed_cash {
                r.capture_cash(cash, revision);
            } else {
                r.capture_assets(&ledger.lock());
            }
        }
        ledger.finish(before)?;
        a.changed("BALANCE");
        ledger.assets_snapshot()
    }

    fn wallet(
        &self,
        (wallet, funds, details): Wallet,
        revision: u64,
        execution: Option<String>,
        refresh: bool,
    ) -> Result<bool> {
        let a = self.account()?;
        let (total, available, stamp, raw, generation) = funds;
        let funds = (total, available, stamp, raw.as_str().into(), generation);
        let details = details
            .into_iter()
            .map(|(p, pnl, stamp, notional, raw)| (p, pnl, stamp, notional, raw.as_str().into()))
            .collect();
        let result = a
            .ledger
            .lock()
            .wallet_snapshot(wallet, funds, details, revision, (execution, refresh))?
            .is_some();
        Ok(result)
    }

    fn positions(
        &self,
        a: &Account,
        cash: Cash,
        observed: (String, f64),
        raw: &str,
    ) -> Result<(BasisRow, Option<Turnover>)> {
        let rows: Vec<Value> = serde_json::from_value(self.query("positions", Value::Null)?.value)?;
        let mut groups = BTreeMap::<(String, bool), Vec<(Position, Value)>>::new();
        for value in rows {
            let row: Position = serde_json::from_value(value.clone())?;
            if row.symbol.is_empty()
                || row.trading_day != cash.trading_day
                || row.volume < 0.
                || row.frozen < 0.
                || !(0.0..=row.volume).contains(&row.today)
            {
                return Err(Error::invalid("柜台持仓交易日或今昨仓数量无效"));
            }
            groups
                .entry((row.symbol.clone(), row.long))
                .or_default()
                .push((row, value));
        }
        let keys = groups.keys().map(|k| k.0.clone()).collect::<Vec<_>>();
        let specs = self.specs(&keys)?;
        let mut details = Vec::<Detail>::new();
        let mut closed = Vec::new();
        let mut totals = Vec::new();
        let mut observations = std::collections::HashMap::new();
        for ((symbol, long), group) in groups {
            let unit = specs.get(&symbol).map(|s| s.multiplier);
            let mut fees = Vec::new();
            let mut native = Vec::new();
            let (mut volume, mut today, mut frozen) = (0., 0., 0.);
            let (mut cost, mut profit, mut settlement) = (Some(0.), Some(0.), None);
            let mut exchange = String::new();
            for (p, v) in group {
                let fee: FeeRow = (
                    (
                        symbol.clone(),
                        if long { "多头" } else { "空头" }.into(),
                        unit,
                    ),
                    (
                        Some(p.trading_day),
                        Some(p.exchange_id.clone()),
                        p.hedge_flag,
                    ),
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
                fees.push(fee);
                native.push(v);
                volume += p.volume;
                today += p.today;
                frozen += p.frozen;
                cost = cost.zip(p.position_cost).map(|(x, y)| x + y);
                profit = profit.zip(p.position_profit).map(|(x, y)| x + y);
                settlement = p.previous_settlement_price;
                exchange = p.exchange_id;
            }
            if volume == 0. {
                continue;
            }
            let attrs = json!({"volume":volume,"today_volume":today,"frozen":frozen,"position_cost":cost,"position_profit":profit,"previous_settlement_price":settlement,"exchange_id":exchange,"trading_day":cash.trading_day});
            let evidence =
                json!({"native_positions":native,"position_attributes":attrs}).to_string();
            let data = (
                (Some(today), cost, settlement, profit, unit),
                cash.trading_day.clone(),
                exchange,
                String::new(),
                Some(frozen),
                fees,
                Default::default(),
            );
            let detail = (
                symbol.clone(),
                long,
                volume,
                (volume - frozen).max(0.),
                None,
                None,
                evidence.as_str().into(),
                None,
                None,
                data,
            );
            if let std::collections::hash_map::Entry::Vacant(entry) =
                observations.entry(symbol.clone())
            {
                let last = a.quotes.lock().unwrap().last(&symbol);
                let q = match last {
                    Some(q) => Some(q),
                    None => self
                        .quotes(&[&symbol], false)
                        .ok()
                        .and_then(|mut r| r.remove(&symbol)),
                };
                let price = q.as_ref().map(|q| q.row.1).filter(|p| *p > 0.);
                entry.insert((
                    unit.unwrap_or_default(),
                    price,
                    price.is_none().then(|| "missing_quote".into()),
                    price.map(|_| "last_price".into()),
                    true,
                    q.as_ref().map(|q| q.trading_day.clone()),
                    q.as_ref().map(|q| q.timestamp),
                    q.map(|q| q.update_time),
                ));
            }
            details.push(valuation::futures_position(&detail, &observations)?);
        }
        let funds = (
            raw.into(),
            a.broker_type.clone(),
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
            "broker".into(),
            funds,
        );
        Ok(((header, details), Turnover::new(totals)))
    }
}

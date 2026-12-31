//! 执行目标、品种交易窗口和委托限制在同一轮计划上冻结。
use super::{
    driver::{AlgorithmState, Run},
    pricing::{self, Price},
};
use crate::runtime::{broker::QuoteUse, clock::Local, Error};
use axile_accounting::engine::{self, Candidate, Plan, Rules};
use axile_accounting::market::{MarketSession, ProductSession};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

pub(super) struct PreparedExecution {
    pub start: engine::Start,
    pub deadlines: Arc<engine::Deadlines>,
    pub all_closed: bool,
    pub closed_exits: HashSet<String>,
}

pub(super) fn allows(deadlines: &engine::Deadlines, symbol: &str, now: f64) -> bool {
    matches!(deadlines.session(symbol), Ok(ProductSession::Open(end)) if end.is_none_or(|t| now < t as f64))
}

pub struct Inputs {
    pub trigger: String,
    pub account_id: i64,
    pub deadlines: Arc<engine::Deadlines>,
    pub quantity: bool,
    pub algorithm: Value,
    pub product_algorithms: Value,
    pub trade_rules: Value,
    pub(crate) futures_close_policy: crate::futures_close::FuturesClosePolicy,
    pub stock_session: Option<(&'static str, chrono::NaiveDate)>,
}

pub(in crate::runtime) fn tradable(
    rows: &[Candidate],
) -> impl Iterator<Item = (&str, f64)> + Clone {
    rows.iter()
        .filter(|(_, _, _, closed)| !closed)
        .map(|(symbol, weight, ..)| (symbol.as_str(), *weight))
}

pub(in crate::runtime) fn apply_session(
    market: &MarketSession,
    now: Local,
    rows: &mut [Candidate],
) -> crate::runtime::Result<HashMap<String, Option<i64>>> {
    let mut allowed = HashMap::new();
    for (symbol, _, _, closed) in rows {
        if *closed {
            continue;
        }
        match market
            .product_session(symbol, now)
            .map_err(Error::invalid)?
        {
            ProductSession::Open(end) => {
                allowed.insert(symbol.clone(), end);
            }
            ProductSession::Closed => *closed = true,
        }
    }
    Ok(allowed)
}

pub(in crate::runtime) fn codes(fields: &Value, name: &str) -> HashSet<String> {
    fields[name]
        .as_array()
        .into_iter()
        .flatten()
        .map(|v| {
            let code = v.as_str().unwrap();
            if fields["signal_hedge"] == true {
                side(code).map_or(code, |(symbol, _)| symbol)
            } else {
                code
            }
            .to_owned()
        })
        .collect()
}

pub(super) fn side(symbol: &str) -> Option<(&str, bool)> {
    let (base, suffix) = symbol.split_once(':')?;
    if base.is_empty() || base.trim() != base {
        return None;
    }
    match suffix {
        "LONG" => Some((base, false)),
        "SHORT" => Some((base, true)),
        _ => None,
    }
}

pub(in crate::runtime) fn targets(
    facts: &Value,
    futures: bool,
    closed: HashSet<String>,
) -> crate::runtime::Result<engine::Targets> {
    let mut current = Vec::new();
    let mut sides = (facts["signal_hedge"] == true).then(std::collections::BTreeMap::new);
    for (symbol, value) in facts["curr_target"].as_object().unwrap() {
        let weight = value
            .as_f64()
            .ok_or_else(|| crate::runtime::Error::invalid("目标数量无效"))?;
        // 历史目标仅用于展示。实际持仓在每次规划时单独补零，含撤单期间新增的持仓。
        if weight != 0. {
            if let Some(pairs) = sides.as_mut() {
                let (base, short) = side(symbol).ok_or_else(|| Error::invalid("目标缺少方向"))?;
                pairs.entry(base.to_owned()).or_insert([0_f64; 2])[usize::from(short)] = weight;
            } else {
                current.push((symbol.clone(), weight));
            }
        }
    }
    let mut targets = engine::Targets::from((
        current,
        closed,
        codes(facts, "forbidden_symbols"),
        codes(facts, "risk_symbols"),
        futures,
    ));
    if let Some(pairs) = sides {
        targets.set_sides(pairs);
    }
    Ok(targets)
}

pub(super) fn prepare_plan(
    held: &HashSet<String>,
    facts: &serde_json::Value,
    clearing: bool,
    futures: bool,
    market: &MarketSession,
    now: Local,
) -> crate::runtime::Result<PreparedExecution> {
    let mut targets = targets(facts, futures, codes(facts, "portfolio_closed_symbols"))?;
    if !clearing {
        for symbol in facts["enhanced_symbols"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            targets.include_resident(symbol.into());
        }
    }
    let mut rows = targets.candidates(held, |_| true);
    let deadlines = Arc::new(engine::Deadlines {
        known: apply_session(market, now, &mut rows)?,
        market: market.clone(),
        at: now,
    });
    let all_closed = !rows.is_empty() && deadlines.known.is_empty();
    // 闭市合约没有定量结果。只认已明确清零或转入风控的目标。
    let closed_exits = rows
        .iter()
        .filter(|(_, weight, risk, closed)| *closed && (*risk || *weight == 0.))
        .map(|(symbol, ..)| symbol.clone())
        .collect();
    targets.restrict(deadlines.clone(), rows);
    Ok(PreparedExecution {
        start: engine::Start { targets, clearing },
        deadlines,
        all_closed,
        closed_exits,
    })
}

#[test]
fn night_plan_excludes_day_only_holdings_and_stops_at_gold_close() {
    let facts = serde_json::json!({
        "curr_target": {"au2612": 1}, "last_target": {},
        "portfolio_closed_symbols": [], "forbidden_symbols": [], "risk_symbols": []
    });
    let now: Local = "2026-12-18T22:00:00+08:00".parse().unwrap();
    let close = (now + chrono::Duration::minutes(270)).timestamp(); // 次日 02:30
    let schedule = axile_accounting::market::MarketSchedule::CnFutures;
    let market = schedule.market_session(now, &schedule.windows(|_| false));
    let held = HashSet::from(["IF2703".into()]);
    let plan = prepare_plan(&held, &facts, false, true, &market, now).unwrap();
    let rows = plan.start.targets.candidates(&held, |_| true);
    assert_eq!(tradable(&rows).collect::<Vec<_>>(), [("au2612", 1.)]);
    assert_eq!(plan.start.targets.closed_symbols(), ["IF2703"]);
    assert!(!allows(&plan.deadlines, "IF2703", now.timestamp() as f64));
    assert!(allows(&plan.deadlines, "au2612", (close - 1) as f64));
    assert!(!allows(&plan.deadlines, "au2612", close as f64));
}

pub(crate) type Bounds = (Option<u64>, Option<u64>);
pub(crate) fn volume_bounds(bounds: Bounds, cap: Option<u64>) -> Result<Bounds, String> {
    let (min, max) = bounds;
    let max = max.into_iter().chain(cap).min();
    if let (Some(low), Some(high)) = (min, max) {
        if low > high {
            return Err(format!("有效数量限制冲突: 最小 {low} > 最大 {high}"));
        }
    }
    Ok((min, max))
}

pub(super) fn algorithm<'a>(run: &'a Run, symbol: &str) -> crate::runtime::Result<&'a Value> {
    let inputs = &run.inputs;
    selected_algorithm(
        run.broker.account()?.as_ref(),
        &inputs.algorithm,
        &inputs.product_algorithms,
        symbol,
    )
}

pub(in crate::runtime) fn selected_algorithm<'a>(
    account: &crate::runtime::Account,
    default: &'a Value,
    products: &'a Value,
    symbol: &str,
) -> crate::runtime::Result<&'a Value> {
    if !products.as_object().is_some_and(|items| !items.is_empty()) {
        return Ok(default);
    }
    let selected = if account.uses_catalog() {
        let key = engine::futures_scope(symbol)
            .filter(|name| !name.contains('_'))
            .ok_or_else(|| {
                Error::invalid(format!(
                    "无法识别 {symbol} 的算法品种，已阻止使用账户默认算法"
                ))
            })?;
        products.get(key)
    } else if account.plugin.manifest["uppercase_symbols"] == true {
        products.get(symbol.to_ascii_uppercase())
    } else {
        products.get(symbol)
    };
    Ok(selected.unwrap_or(default))
}

// 只冻结首笔委托能使用的盘口。改价、重试和后续行情仍由实际成交时的资金检查约束。
fn stock_limits(
    config: &Value,
    rule: &Value,
    quote: Option<&super::price::PriceData>,
) -> [Option<f64>; 2] {
    let Some(q) = quote.filter(|_| config["method"] == "SINGLE-MAKER") else {
        return [None; 2];
    };
    let params = &config["params"];
    let passive = rule
        .get("price")
        .unwrap_or(&params["price_strategy"])
        .as_str()
        .is_some_and(|s| s.eq_ignore_ascii_case("PASSIVE"));
    [true, false].map(|buy| {
        let kind = if buy {
            "open_order_type"
        } else {
            "close_order_type"
        };
        if params[kind] == "MARKET" || (!q.book_valid() && params["on_missing_book"] == "market") {
            return None;
        }
        let side = if buy == passive { &q.row.2 } else { &q.row.3 };
        if !q.book_valid() && params["on_missing_book"] != "last" {
            return Some(if buy { 0. } else { f64::MAX });
        }
        Some(
            side.first()
                .map(|row| row.0)
                .filter(|p| *p > 0.)
                .unwrap_or(q.row.1),
        )
    })
}

pub(super) fn apply_bounds(
    symbol: &str,
    rules: &mut Rules,
    instrument: Option<&crate::pb::Instrument>,
    cap: Option<u64>,
    policy: &crate::futures_close::FuturesClosePolicy,
) -> crate::runtime::Result<()> {
    if rules.offset {
        let row = instrument.ok_or_else(|| Error::invalid(format!("缺少合约资料: {symbol}")))?;
        rules.close = Some(policy.resolve(symbol, &row.exchange));
        rules.limit = row.bounds(false, false);
        rules.market = row.bounds(true, false);
        rules.open_limit = row.bounds(false, true);
        rules.open_market = row.bounds(true, true);
    }
    rules.limit = volume_bounds(rules.limit, cap).map_err(Error::invalid)?;
    rules.market = volume_bounds(rules.market, cap).map_err(Error::invalid)?;
    Ok(())
}

pub(super) fn plan(run: &Run, targets: &[Candidate]) -> crate::runtime::Result<engine::Reply> {
    let broker = &run.broker;
    let model = broker.state()?.parameter_model;
    let offset = model == "offset";
    let inputs = &run.inputs;
    let (_, header) = run.engine.ledger.lock().asset_basis(Some(&run.key))?;
    let account = broker.account()?;
    let candidates = tradable(targets);
    let stock_simulation = account.plugin.id() == "rebalance_signal"
        && account.instrument_kind() == "stock"
        && candidates.clone().any(|(_, weight)| weight > 0.);
    let keys: Vec<_> = candidates.clone().map(|(s, _)| s.to_owned()).collect();
    let mut instruments = broker.specs(&keys)?;
    let mut required = Vec::new();
    let mut rows = Vec::new();
    {
        let book = (offset && inputs.quantity).then(|| run.engine.ledger.lock());
        let positions = book
            .as_ref()
            .map(|b| b.planning(keys.iter().map(String::as_str)));
        for (symbol, weight) in candidates.clone() {
            let rule = pricing::rules(inputs.trade_rules.get(symbol), inputs.quantity);
            let unchanged = match &positions {
                Some(pos) if weight != 0. && weight.fract() == 0. => {
                    let instrument = instruments
                        .get(symbol)
                        .ok_or_else(|| Error::invalid(format!("缺少合约资料: {symbol}")))?;
                    let spec = instrument.specification(account.instrument_kind(), &rule, 0.)?;
                    pos.unchanged(symbol, weight, &spec)?
                }
                _ => false,
            };
            // 零目标无需换算。真正需要平仓的品种在执行前统一订阅。
            if (weight != 0. || stock_simulation) && !unchanged {
                required.push(symbol);
            }
            rows.push((symbol, weight, rule, unchanged));
        }
    }
    let purpose = if run.market_stream.is_some() {
        QuoteUse::Planning
    } else {
        QuoteUse::Snapshot
    };
    let mut quotes = broker.request_quotes(&required, purpose, &instruments)?;
    let pricing = pricing::Pricing::new(&account, &header, candidates, &quotes)?;
    let mut plans = Vec::new();
    let mut stock_orders = Vec::new();
    let mut errors = Vec::new();
    for (symbol, weight, rule, unchanged) in rows {
        let instrument = instruments.remove(symbol);
        let quote = quotes.remove(symbol);
        let reference = quote
            .as_ref()
            .map(|q| (q.reference_price(), q.timestamp))
            .or_else(|| {
                run.engine
                    .quotes
                    .last(symbol)
                    .map(|q| (q.reference_price(), q.timestamp))
            });
        let fixed = unchanged.then(|| reference.map_or(0., |r| r.0));
        let config = algorithm(run, symbol)?;
        let priced = pricing.price(
            symbol,
            weight,
            &rule,
            instrument.as_ref(),
            quote.as_ref(),
            fixed,
            config,
        )?;
        let name = config["method"]
            .as_str()
            .ok_or_else(|| Error::invalid("缺少算法名称"))?;
        let (spec, conversion, rejection, tick) = match priced {
            Price::Ready(spec, conversion, tick) => (Some(spec), conversion, None, tick),
            Price::Rejected(row, issue) => {
                let _trace = crate::runtime::trace::observe(run.engine.owner);
                let reason = row.values.8;
                // @trace 未取得有效定价
                trace!(symbol, weight, reason);
                errors.push(engine::pricing_rejection((
                    symbol.into(),
                    super::output::sizing_reason(account.plugin.id(), reason).into_owned(),
                    row.mode.clone(),
                    issue.map(str::to_owned),
                )));
                (None, None, Some(row), None)
            }
        };
        if stock_simulation && spec.is_some() {
            stock_orders.push((weight, stock_limits(config, &rule, quote.as_ref())));
        }
        {
            let mut strategies = run.strategies.lock().unwrap();
            let strategy = strategies
                .entry(symbol.into())
                .or_insert_with(|| AlgorithmState {
                    name: name.into(),
                    ..Default::default()
                });
            if spec.is_some() || (strategy.initial.is_none() && quote.is_some()) {
                strategy.initial = quote;
            }
            strategy.conversion = conversion;
            strategy.rejection = rejection;
            strategy.reference = reference;
        }
        let Some(spec) = spec else { continue };
        let cap = if offset || matches!(spec.0.as_str(), "stock" | "board_lot") {
            pricing::order_cap(&rule["max_single_order_size"])?
        } else {
            None
        };
        let option =
            run.algorithms
                .prepare(symbol, config, &run.session.identity.broker_type, &model)?;
        let rules = pricing.contracts.order_rules(
            symbol,
            &model,
            tick,
            instrument.as_ref(),
            cap,
            &inputs.futures_close_policy,
        )?;
        {
            let mut strategies = run.strategies.lock().unwrap();
            let strategy = strategies.get_mut(symbol).unwrap();
            strategy.tick = rules.tick;
            // 与价格、开平限制一起随定量更新。普通委托不要求合约支持条件退出。
            strategy.exit_lots = pricing.contracts.exit_lots(symbol, instrument.as_ref());
            strategy.instrument = instrument.map(|row| (row, cap));
        }
        plans.push(Plan {
            symbol: symbol.into(),
            pricing: spec,
            option,
            rules,
        });
    }
    // 和预览使用相同的目标换算。先释放账本锁，再由模拟柜台按本轮盘口核算资金。
    if stock_simulation {
        let quantities = {
            let book = run.engine.ledger.lock();
            let planning = book.planning(plans.iter().map(|p| p.symbol.as_str()));
            let mut quantities = serde_json::Map::new();
            for (plan, (weight, limits)) in plans.iter().zip(stock_orders) {
                if let Some(target) = planning
                    .preview(&plan.symbol, weight, &plan.pricing)?
                    .values
                    .2
                {
                    quantities.insert(
                        plan.symbol.clone(),
                        serde_json::json!([
                            target,
                            limits,
                            plan.rules.stock_lot,
                            plan.rules.limit.1
                        ]),
                    );
                }
            }
            quantities
        };
        broker.query("stock_budget", Value::Object(quantities))?;
    }
    Ok(engine::Reply {
        plans: Some(plans),
        rejections: errors,
        ..Default::default()
    })
}

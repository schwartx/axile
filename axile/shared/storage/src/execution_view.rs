//! 从冻结事实临时组装执行详情；不保存摘要或对账副本。
use axile_accounting::activity;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

const EPS: f64 = 1e-9;

#[derive(Clone, Copy)]
pub(crate) enum OrderPrices {
    Confirmed,
    // 0034 需要用旧口径核验升级前已冻结的摘要。
    Legacy,
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|v| v.is_finite())
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or(&[])
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}

fn source(assets: &Value) -> &str {
    if !assets.is_object() {
        "unavailable"
    } else {
        assets["source"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("real")
    }
}

fn degraded(assets: &Value) -> bool {
    matches!(source(assets), "assumed" | "error" | "unavailable")
}

fn equity(assets: &Value) -> Option<f64> {
    (!degraded(assets))
        .then(|| number(&assets["total_asset"]))
        .flatten()
}

fn positions(assets: &Value) -> HashMap<&str, f64> {
    let mut quantities = HashMap::new();
    for position in array(&assets["positions"]) {
        let symbol = text(&position["symbol"]);
        if symbol.is_empty() {
            continue;
        }
        let volume = number(&position["volume"]).unwrap_or(0.0).abs();
        let direction = text(&position["direction"]);
        let sign = if direction.contains('空') || direction.to_lowercase().contains("short") {
            -1.0
        } else {
            1.0
        };
        *quantities.entry(symbol).or_default() += sign * volume;
    }
    quantities
}

fn observed(assets: &Value, positions: &HashMap<&str, f64>, symbol: &str) -> Option<f64> {
    if degraded(assets) || !assets["positions"].is_array() {
        return None;
    }
    let quantity = positions.get(symbol).copied().unwrap_or(0.0);
    quantity.is_finite().then_some(quantity)
}

fn converted(value: Option<f64>, conversion: &Value) -> Option<f64> {
    if !conversion.is_object() {
        return value;
    }
    Some(value? * number(&conversion["rate"]).filter(|rate| *rate > 0.0)?)
}

fn side(direction: &Value) -> &'static str {
    let direction = text(direction).to_uppercase();
    if direction.contains("SELL") || direction.contains('卖') {
        "sell"
    } else if direction.contains("BUY") || direction.contains('买') {
        "buy"
    } else {
        "none"
    }
}

fn filled(orders: &[Value], prices: OrderPrices) -> (f64, Option<f64>, Option<f64>, Option<f64>) {
    let (mut quantity, mut value, mut native) = (0.0, Some(0.0), Some(0.0));
    for order in orders {
        let sign = if order["side"] == "sell" { -1.0 } else { 1.0 };
        let volume = sign * number(&order["filled_volume"]).unwrap_or(0.0).abs();
        if volume == 0.0 && matches!(prices, OrderPrices::Confirmed) {
            continue;
        }
        let average = number(&order["avg_price"]);
        let amount = match prices {
            OrderPrices::Confirmed => average.map(|price| volume * price),
            OrderPrices::Legacy => Some(volume * average.unwrap_or(0.0)),
        };
        quantity += volume;
        native = native.zip(amount).map(|(sum, amount)| sum + amount);
        value = value
            .zip(converted(amount, &order["value_conversion"]))
            .map(|(sum, amount)| sum + amount);
    }
    let average = native
        .filter(|_| quantity.abs() > EPS)
        .map(|amount| amount.abs() / quantity.abs());
    (quantity, value, native, average)
}

fn fee(trade: &Value, prices: OrderPrices) -> (Option<f64>, Option<&str>) {
    let amount = number(&trade["commission"]);
    (
        match prices {
            OrderPrices::Confirmed => amount,
            OrderPrices::Legacy => Some(amount.unwrap_or_default()),
        },
        trade["commission_asset"].as_str().filter(|s| !s.is_empty()),
    )
}

fn identifier(value: &Value) -> String {
    match value {
        Value::String(id) => id.clone(),
        Value::Number(id) => id.to_string(),
        _ => String::new(),
    }
}

fn client_order_id(order: &Value, prices: OrderPrices) -> Option<&str> {
    let extra = &order["extra"];
    if matches!(prices, OrderPrices::Legacy) {
        return extra["client_order_id"].as_str();
    }
    [
        &order["client_order_id"],
        &extra["client_order_id"],
        &extra["cl_ord_id"],
    ]
    .into_iter()
    .filter_map(Value::as_str)
    .find(|id| !id.trim().is_empty())
}

fn same_quantity(a: f64, b: f64) -> bool {
    // 容许小数逐笔相加的浮点误差，不能按大单数量放大到一整个单位。
    (a - b).abs() <= (a.abs().max(b.abs()) * 8.0 * f64::EPSILON).min(EPS)
}

fn matches_order(symbol: &str, order: &Value, trade: &Value) -> bool {
    let client = client_order_id(order, OrderPrices::Confirmed);
    let reported = client_order_id(trade, OrderPrices::Confirmed);
    let direction = side(&trade["direction"]);
    !order["symbol"].as_str().is_some_and(|s| s != symbol)
        && !trade["symbol"].as_str().is_some_and(|s| s != symbol)
        && (direction == "none" || direction == side(&order["direction"]))
        && !client.zip(reported).is_some_and(|(a, b)| a != b)
}

// 缺省表示原币计价。有换算记录时，逐笔和委托必须使用同一组币种和冻结汇率。
fn same_price_basis(order: &Value, trade: &Value) -> bool {
    let a = &order["value_conversion"];
    let b = &trade["value_conversion"];
    if a.is_null() && b.is_null() {
        return true;
    }
    ["price_currency", "value_currency"]
        .iter()
        .all(|&key| a[key].as_str().is_some_and(|s| !s.trim().is_empty()) && a[key] == b[key])
        && number(&a["rate"])
            .zip(number(&b["rate"]))
            .is_some_and(|(x, y)| x > 0.0 && x == y)
}

// 持续挂单在收尾后仍可能成交。只用独立、完整的成交补全读取视图。
fn confirmed_fills(order: &Value, trades: &[&Value]) -> Option<(f64, f64)> {
    let mut ids = HashSet::new();
    let (mut quantity, mut total) = (0.0, 0.0);
    for trade in trades {
        let id = identifier(&trade["trade_id"]);
        if id.trim().is_empty()
            || !ids.insert(id)
            || trade["weak_identity"] == true
            || trade["extra"]["weak_identity"] == true
            || trade["conflict"] == true
            || trade["extra"]["conflict"] == true
            || !same_price_basis(order, trade)
        {
            return None;
        }
        let qty = number(&trade["trade_volume"]).filter(|q| *q > 0.0)?;
        let price = number(&trade["trade_price"]).filter(|p| *p > 0.0)?;
        quantity += qty;
        total += price * qty;
    }
    let average = total / quantity;
    (quantity.is_finite() && average.is_finite() && average > 0.0).then_some((quantity, average))
}

fn confirmed_order<'a>(order: &'a Value, trades: &[&Value]) -> (Option<f64>, Option<f64>, &'a str) {
    let filled = number(&order["filled_volume"]);
    let price = number(&order["avg_price"]).filter(|p| *p > 0.0);
    let status = text(&order["status"]);
    let original = (filled, price, status);
    let (Some(recorded), Some(volume), Some((quantity, average))) = (
        filled,
        number(&order["volume"]),
        confirmed_fills(order, trades),
    ) else {
        return original;
    };
    if side(&order["direction"]) == "none" || recorded < 0.0 || volume <= 0.0 {
        return original;
    }
    if same_quantity(recorded, quantity) && (quantity <= volume || same_quantity(quantity, volume))
    {
        // 委托回报的均价可能已截短。逐笔齐全时仅校正读取视图，不改写原回报。
        return (filled, Some(average), status);
    }
    if !activity::active(status) || recorded >= volume || quantity <= recorded {
        return original;
    }
    if same_quantity(quantity, volume) {
        (Some(volume), Some(average), activity::FILLED)
    } else if quantity < volume {
        (Some(quantity), Some(average), activity::PARTIALLY_FILLED)
    } else {
        original
    }
}

fn trade_row(trade: &Value, prices: OrderPrices) -> Value {
    let (fee, asset) = fee(trade, prices);
    let native = number(&trade["trade_value"]);
    let conversion = &trade["value_conversion"];
    json!({
        "price":number(&trade["trade_price"]),"volume":number(&trade["trade_volume"]),
        "value":converted(native,conversion),"native_value":native,
        "price_currency":conversion["price_currency"],"value_currency":conversion["value_currency"],
        "time":trade["trade_time"],"fee":fee,"fee_asset":asset
    })
}

fn orders_tree(symbol: &str, result: &Value, prices: OrderPrices) -> (Vec<Value>, f64) {
    let mut by_order: HashMap<String, Vec<&Value>> = HashMap::new();
    for trade in array(&result["trades"]).iter().filter(|t| t.is_object()) {
        by_order
            .entry(identifier(&trade["order_id"]))
            .or_default()
            .push(trade);
    }
    let mut seen = HashSet::new();
    let mut ambiguous = HashSet::new();
    let orders = array(&result["orders"]);
    for order in orders {
        let id = identifier(&order["order_id"]);
        if !seen.insert(id.clone()) {
            ambiguous.insert(id);
        }
    }
    let mut snapshot_fill = 0.0;
    let tree = orders
        .iter()
        .filter(|o| o.is_object())
        .map(|order| {
            let id = identifier(&order["order_id"]);
            let original = number(&order["filled_volume"]);
            let direction = side(&order["direction"]);
            let sign = if direction == "sell" { -1.0 } else { 1.0 };
            snapshot_fill += sign * original.unwrap_or_default().abs();
            let matches = by_order.get(&id).map(Vec::as_slice).unwrap_or(&[]);
            let unambiguous = !id.trim().is_empty()
                && !ambiguous.contains(&id)
                && matches.iter().all(|t| matches_order(symbol, order, t));
            let rows = if unambiguous || matches!(prices, OrderPrices::Legacy) {
                matches
            } else {
                &[]
            };
            let trades: Vec<_> = rows.iter().map(|trade| trade_row(trade, prices)).collect();
            let (quantity, average, status) = match prices {
                OrderPrices::Confirmed => confirmed_order(order, rows),
                OrderPrices::Legacy => (
                    original,
                    number(&order["avg_price"]),
                    text(&order["status"]),
                ),
            };
            json!({
                "order_id":id,"side":direction,
                "order_type":text(&order["order_type"]).rsplit('.').next().unwrap_or(""),
                "price":number(&order["price"]),"avg_price":average,
                "value_conversion":order["value_conversion"],"volume":number(&order["volume"]),
                "filled_volume":quantity,"status":status,
                "client_order_id":client_order_id(order,prices),
                "trades":trades
            })
        })
        .collect();
    (tree, snapshot_fill)
}

fn liquidity(
    average: Option<f64>,
    bid: Option<f64>,
    ask: Option<f64>,
    sell: bool,
) -> Option<&'static str> {
    let (average, bid, ask) = (
        average?,
        bid.filter(|v| *v > 0.0)?,
        ask.filter(|v| *v > 0.0)?,
    );
    let tolerance = if ask > bid {
        (ask - bid) / 2.0
    } else {
        ask * 1e-4
    };
    if sell && average >= ask - tolerance || !sell && average <= bid + tolerance {
        Some("passive")
    } else if sell && average <= bid + tolerance || !sell && average >= ask - tolerance {
        Some("aggressive")
    } else {
        Some("mixed")
    }
}

// 只读账户逐笔成交本身的标记。市场逐笔的买方是否挂单不能说明本账户的角色。
fn reported_liquidity(trades: &[Value], orders: &[Value], filled: f64) -> Option<&'static str> {
    if trades.is_empty()
        || trades.len()
            != orders
                .iter()
                .map(|o| array(&o["trades"]).len())
                .sum::<usize>()
    {
        return None;
    }
    let mut ids = HashSet::new();
    let (mut maker, mut taker, mut quantity) = (false, false, 0.0);
    for trade in trades {
        let id = identifier(&trade["trade_id"]);
        if id.trim().is_empty() || !ids.insert(id) {
            return None;
        }
        quantity += number(&trade["trade_volume"]).filter(|q| *q > 0.0)?;
        if trade["is_maker"]
            .as_bool()
            .or_else(|| trade["extra"]["is_maker"].as_bool())?
        {
            maker = true;
        } else {
            taker = true;
        }
    }
    same_quantity(quantity, filled).then_some(match (maker, taker) {
        (true, true) => "mixed",
        (true, false) => "passive",
        _ => "aggressive",
    })
}

fn tca(
    result: &Value,
    orders: &[Value],
    average: Option<f64>,
    sell: bool,
    prices: OrderPrices,
) -> Value {
    let orders = match prices {
        OrderPrices::Legacy => array(&result["orders"]),
        OrderPrices::Confirmed => orders,
    };
    let trades = array(&result["trades"]);
    let tick = &result["first_tick"];
    let bid = number(&tick["bids"][0][0]);
    let ask = number(&tick["asks"][0][0]);
    let mid = bid
        .zip(ask)
        .filter(|(b, a)| *b > 0.0 && *a > 0.0)
        .map(|(b, a)| (b + a) / 2.0)
        .or_else(|| number(&tick["last_price"]));
    let slippage = average
        .zip(mid)
        .filter(|(_, m)| *m > 0.0)
        .map(|(a, m)| (a - m) / m * 1e4 * if sell { 1.0 } else { -1.0 });
    let (mut ordered, mut filled) = (0.0, 0.0);
    for order in orders.iter().filter(|o| o.is_object()) {
        ordered += number(&order["volume"]).unwrap_or(0.0).abs();
        filled += number(&order["filled_volume"]).unwrap_or(0.0).abs();
    }
    let (mut fees, mut asset) = (Some(0.0), None);
    for (index, trade) in trades.iter().enumerate() {
        let (amount, currency) = fee(trade, prices);
        if matches!(prices, OrderPrices::Confirmed) && index > 0 && asset != currency {
            fees = None;
            break;
        }
        fees = fees.zip(amount).map(|(total, value)| total + value);
        asset = asset.or(currency);
    }
    let mut view = json!({"n_orders":orders.len(),"n_trades":trades.len(),"arrival_bid":bid,"arrival_ask":ask,
        "arrival_mid":mid,"slippage_bps":slippage,"liquidity":liquidity(average,bid,ask,sell),
        "fill_ratio":(ordered>EPS).then(|| filled/ordered),"fee":fees,"fee_asset":fees.and(asset)});
    if matches!(prices, OrderPrices::Confirmed) {
        if let Some(value) = reported_liquidity(trades, orders, filled) {
            view["liquidity"] = json!(value);
            view["liquidity_source"] = json!("account_trade");
        } else if !view["liquidity"].is_null() {
            view["liquidity_source"] = json!("arrival_quote");
        }
    }
    view
}

fn symbol_row(
    symbol: &str,
    result: &Value,
    before: Option<f64>,
    after: Option<f64>,
    currency: &Value,
    prices: OrderPrices,
) -> Value {
    let target = number(&result["target_volume"]);
    let (orders, snapshot_fill) = orders_tree(symbol, result, prices);
    let (filled, value, native, average) = filled(&orders, prices);
    let moved = after.zip(before).map(|(a, b)| a - b);
    let (ratio, reached) = match target.zip(after) {
        Some((target, after)) if target.abs() <= EPS => {
            let reached = after.abs() <= before.unwrap_or(0.0).abs().max(1.0) * 0.01;
            (reached.then_some(1.0), Some(reached))
        }
        Some((target, after)) => (
            Some(after / target),
            Some((after - target).abs() <= target.abs() * 0.01),
        ),
        None => (None, None),
    };
    let sizing = result["sizing"].as_object();
    let mut conversion = &result["sizing"]["value_conversion"];
    if matches!(prices, OrderPrices::Confirmed) && !conversion.is_object() {
        if let Some(first) = orders
            .first()
            .map(|o| &o["value_conversion"])
            .filter(|c| c.is_object())
        {
            if orders.iter().all(|o| {
                ["price_currency", "value_currency"]
                    .iter()
                    .all(|&key| o["value_conversion"][key] == first[key])
            }) {
                conversion = first;
            }
        }
    }
    let currency_or = |key: &str| {
        conversion[key]
            .as_str()
            .filter(|s| !s.is_empty())
            .map_or_else(|| currency.clone(), |s| json!(s))
    };
    json!({"symbol":symbol,"status":result["status"],"error":result["error"],
        "outcome":result["outcome"],"outcome_reason":result["outcome_reason"],"final_volume":result["final_volume"],
        "start_volume":result["start_volume"],"expected_volume":result["expected_volume"],
        "position_confirmed":result["position_confirmed"],
        "target":target,"filled":filled,"filled_value":value,"value_currency":currency_or("value_currency"),
        "filled_native_value":native,"native_currency":currency_or("price_currency"),"avg_price":average,
        "before":before,"after":after,"moved":moved,"drift":moved.map(|m|m-snapshot_fill),
        "attained_ratio":ratio,"reached":reached,"sizing":sizing,"tca":tca(result,&orders,average,filled<0.0,prices),
        "orders":orders})
}

fn reconciliation(result: &Value, before: &Value, prices: OrderPrices) -> Value {
    let after = &result["account_assets"];
    let before_positions = positions(before);
    let after_positions = positions(after);
    let mut symbols = Vec::new();
    if let Some(results) = result["symbol_results"].as_object() {
        for (symbol, value) in results.iter().filter(|(_, v)| v.is_object()) {
            let before_qty = observed(before, &before_positions, symbol);
            let pending = value["position_confirmed"] == false
                || value["reason_code"] == "COMMON.POSITION.UNCONFIRMED";
            let after_qty = if pending {
                None
            } else {
                observed(after, &after_positions, symbol).or_else(|| number(&value["final_volume"]))
            };
            let mut row = symbol_row(
                symbol,
                value,
                before_qty,
                after_qty,
                &after["currency"],
                prices,
            );
            row["position_observed"] = json!(observed(after, &after_positions, symbol));
            symbols.push(row);
        }
    }
    json!({"account":{"equity_before":equity(before),"equity_after":equity(after),
        "source_before":source(before),"source_after":source(after)},"symbols":symbols})
}

/// 只扩充读取视图，不改写执行结果或历史迁移校验使用的旧口径。
pub(crate) fn from_facts(result: &Value, before: &Value, input: &Value) -> Value {
    let mut view = build(result, before, OrderPrices::Confirmed);
    if let Some(symbols) = view["reconciliation"]["symbols"].as_array_mut() {
        for row in symbols {
            let Some(symbol) = row["symbol"].as_str() else {
                continue;
            };
            let strategy = input["strategy_target"].get(symbol);
            let normalized = input["curr_target"].get(symbol);
            if row["sizing"].is_object() {
                crate::target_view::sizing_weights(
                    &mut row["sizing"],
                    strategy,
                    normalized,
                    &input["sizing_context"]["weight_precision"],
                );
            }
        }
    }
    view
}

pub(crate) fn build(result: &Value, before: &Value, prices: OrderPrices) -> Value {
    let before = if before.is_null() {
        &result["before_account_assets"]
    } else {
        before
    };
    let before = if before.as_object().is_some_and(|o| o.is_empty()) {
        &Value::Null
    } else {
        before
    };
    let mut view = json!({"success":result["success"],"execution_time":result["execution_time"],
        "summary":{},"outcome_symbols":[],"reconciliation":reconciliation(result,before,prices)});
    for key in [
        "status",
        "error",
        "reason_code",
        "outcome",
        "outcome_reason",
        "symbol_results",
    ] {
        if let Some(value) = result.get(key) {
            view[key] = value.clone();
        }
    }
    if let Some(memory) = result["memory"].as_object() {
        let memory: serde_json::Map<String, Value> = memory
            .iter()
            .filter(|(key, v)| {
                matches!(key.as_str(), "message" | "symbol_decision_reason_code") && v.is_string()
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if !memory.is_empty() {
            view["memory"] = json!(memory);
        }
    }
    if let Some(symbols) = result["symbol_results"]
        .as_object()
        .filter(|s| !s.is_empty())
    {
        let (succeeded, failed) = crate::business_facts_ops::result_head::symbol_counts(symbols);
        // 0034 必须按升级前的算法核验已冻结的摘要，不改变新查询的口径。
        let succeeded = match prices {
            OrderPrices::Legacy => symbols.len() - failed,
            OrderPrices::Confirmed => succeeded,
        };
        let noop = symbols.values().filter(|v| v["status"] == "NOOP").count();
        view["summary"] = json!({"symbols_total":symbols.len(),"symbols_succeeded":succeeded,"symbols_failed":failed,"symbols_noop":noop});
        view["outcome_symbols"] = json!(symbols
            .iter()
            .filter(|(_, v)| matches!(text(&v["outcome"]), "not_reached" | "blocked"))
            .map(|(k, _)| k)
            .collect::<Vec<_>>());
    }
    view
}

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
    if conversion.is_null() {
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

fn order_average(order: &Value, trades: &[Value]) -> Option<f64> {
    if let Some(price) = number(&order["avg_price"]).filter(|price| *price > 0.0) {
        return Some(price);
    }

    let filled = number(&order["filled_volume"])?.abs();
    let (mut quantity, mut value) = (0.0, 0.0);
    for trade in trades {
        let volume = number(&trade["volume"])?.abs();
        let price = number(&trade["price"]).filter(|price| *price > 0.0)?;
        quantity += volume;
        value += volume * price;
    }
    // 不完整的成交明细不能代表整笔委托的均价。
    (quantity > EPS && (quantity - filled).abs() <= EPS).then(|| value / quantity)
}

// 净数量用于对账。成交价格与滑点只使用价量积，不乘合约乘数或汇率。
struct Fills {
    net: f64,
    gross: f64,
    signed_cost: Option<f64>,
    native: Option<f64>,
    value: Option<f64>,
    average: Option<f64>,
}

fn multiplier(sizing: &Value, trade: &Value) -> Option<f64> {
    number(&sizing["unit_multiplier"])
        .or_else(|| number(&trade["extra"]["multiplier"]))
        .filter(|m| *m > 0.)
}

pub(crate) fn conversion<'a>(item: &'a Value, sizing: &'a Value, fallback: &'a Value) -> &'a Value {
    [&item["value_conversion"], &sizing["value_conversion"]]
        .into_iter()
        .find(|v| !v.is_null())
        .unwrap_or(fallback)
}

fn native_amount(trade: &Value, sizing: &Value) -> Option<f64> {
    let price = number(&trade["trade_price"])?;
    let volume = number(&trade["trade_volume"])?;
    let amount = price * volume * multiplier(sizing, trade)?;
    (price > 0. && volume > 0. && amount.is_finite()).then_some(amount)
}

pub(crate) fn trade_amount(trade: &Value, sizing: &Value, fx: &Value) -> Option<f64> {
    converted(native_amount(trade, sizing), fx).filter(|v| v.is_finite())
}

fn filled(
    orders: &[Value],
    prices: OrderPrices,
    verified: Option<&HashMap<&str, OrderVolume<'_>>>,
    sizing: &Value,
) -> Fills {
    let legacy = matches!(prices, OrderPrices::Legacy);
    let (mut net, mut gross, mut signed_cost) = (0.0, 0.0, Some(0.0));
    let (mut value, mut native) = (Some(0.0), Some(0.0));
    let mut both = false;
    for order in orders {
        let sign = if order["side"] == "sell" { -1.0 } else { 1.0 };
        let volume = sign * number(&order["filled_volume"]).unwrap_or(0.0).abs();
        if volume == 0.0 && !legacy {
            continue;
        }
        let average = number(&order["avg_price"]);
        let evidence = verified.and_then(|fills| fills.get(text(&order["order_id"])));
        let cost = if legacy {
            Some(volume * average.unwrap_or(0.0))
        } else if order["side"] == "none" {
            None
        } else {
            evidence
                .and_then(|fills| fills.amount)
                .map(|amount| sign * amount)
                .or_else(|| average.filter(|p| *p > 0.).map(|price| volume * price))
        };
        let (amount, converted_amount) = if legacy {
            (cost, converted(cost, &order["value_conversion"]))
        } else if let Some(fills) = evidence {
            (
                fills.native.map(|v| sign * v),
                fills.value.map(|v| sign * v),
            )
        } else {
            let native = cost
                .zip(multiplier(sizing, &Value::Null))
                .map(|(v, m)| v * m);
            (
                native,
                converted(native, conversion(order, sizing, &Value::Null)),
            )
        };
        both |= net * volume < 0.;
        net += volume;
        gross += volume.abs();
        signed_cost = signed_cost.zip(cost).map(|(a, b)| a + b);
        native = native.zip(amount).map(|(a, b)| a + b);
        value = value.zip(converted_amount).map(|(a, b)| a + b);
    }
    let average = signed_cost
        .filter(|_| (legacy || !both) && net.abs() > EPS)
        .map(|amount| amount.abs() / net.abs());
    Fills {
        net,
        gross,
        signed_cost,
        native,
        value,
        average,
    }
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

fn identity(value: &Value) -> String {
    match value {
        Value::String(id) => id.clone(),
        Value::Number(id) => id.to_string(),
        _ => String::new(),
    }
}

fn confirmed_value(trade: &Value, amount: f64, conversion: &Value) -> Option<f64> {
    let value = number(&trade["trade_value"])?;
    (amount.is_finite()
        && amount > 0.0
        && (value - amount).abs() <= amount * 1e-12
        && conversion == &trade["value_conversion"])
        .then_some(amount)
}

// 收尾后限价单可能被改量。超过收尾委托量时，要求柜台时序、逐笔价款和
// 身份都能相互印证，且收尾时的累计成交与当时的逐笔记录一致。
fn confirmed_increase(order: &Value, trades: &[&Value], previous: f64) -> Option<()> {
    let time = |v: &Value| chrono::DateTime::parse_from_rfc3339(text(v)).ok();
    let updated = time(&order["exchange_time"])?;
    let created = time(&order["create_time"])?;
    let client = order["client_order_id"].as_str()?;
    let conversion = &order["value_conversion"];
    if order["order_type"] != activity::LIMIT_ORDER
        || client.trim().is_empty()
        || !matches!(text(&order["direction"]), activity::BUY | activity::SELL)
        || created.timestamp() <= 0
        || created > updated
        || updated != time(&order["update_time"])?
        || number(&conversion["rate"])? <= 0.0
    {
        return None;
    }
    let mut at_update = 0.0;
    for trade in trades {
        let traded = time(&trade["trade_time"])?;
        let reported = trade["client_order_id"].as_str()?;
        // 补查的平仓成交可能没有开平标记。此时必须能与委托核对持仓方向，
        // 任何明确冲突仍然拒绝，不能用空值覆盖原委托。
        let missing_close = trade["offset"] == ""
            && order["offset"] == "CLOSE"
            && !text(&order["position_side"]).trim().is_empty();
        if traded < created
            || (trade["offset"] != order["offset"] && !missing_close)
            || (!reported.is_empty() && reported != client)
            || trade["timestamp"].as_i64()? != traded.timestamp_millis()
            || [
                "exchange_id",
                "exchange_order_id",
                "native_symbol",
                "position_side",
            ]
            .iter()
            .any(|key| trade[*key] != order[*key])
        {
            return None;
        }
        let qty = number(&trade["trade_volume"])?;
        confirmed_value(trade, qty * number(&trade["trade_price"])?, conversion)?;
        if traded <= updated {
            at_update += qty;
        }
    }
    ((at_update - previous).abs() <= previous * 1e-12).then_some(())
}

fn reliable_trade(trade: &Value) -> bool {
    trade["weak_identity"] != true
        && trade["extra"]["weak_identity"] != true
        && trade["conflict"] != true
        && trade["extra"]["conflict"] != true
}

// 收尾时仍在排队的委托可能继续成交。只采用同品种、同方向、身份明确的逐笔成交，
// 与原累计量取较新进度，不把两者相加。历史委托和收尾决策保持原样。
fn later_fills(
    symbol: &str,
    order: &Value,
    trades: &[&Value],
    all: &[Value],
) -> Option<(f64, f64, &'static str)> {
    let volume = number(&order["volume"]).filter(|v| *v > 0.0)?;
    let previous = number(&order["filled_volume"]).filter(|v| *v >= 0.0)?;
    if order["symbol"] != symbol || side(&order["direction"]) == "none" {
        return None;
    }
    let mut ids = HashSet::new();
    let (mut quantity, mut amount) = (0.0, 0.0);
    for trade in trades {
        let id = identity(&trade["trade_id"]);
        if !reliable_trade(trade)
            || trade["symbol"] != symbol
            || client_order_id(order, OrderPrices::Confirmed)
                .zip(client_order_id(trade, OrderPrices::Confirmed))
                .is_some_and(|(a, b)| a != b)
            || trade["direction"] != order["direction"]
            || id.trim().is_empty()
            || !ids.insert(id)
        {
            return None;
        }
        let qty = number(&trade["trade_volume"]).filter(|q| *q > 0.0)?;
        let price = number(&trade["trade_price"]).filter(|p| *p > 0.0)?;
        quantity += qty;
        amount += qty * price;
    }
    let tolerance = volume * 1e-12;
    if quantity <= previous + tolerance || !quantity.is_finite() || !amount.is_finite() {
        return None;
    }
    let average = amount / quantity;
    if quantity > volume + tolerance {
        if previous >= volume
            || all
                .iter()
                .filter(|t| ids.contains(&identity(&t["trade_id"])))
                .count()
                != ids.len()
        {
            return None;
        }
        confirmed_increase(order, trades, previous)?;
        // 逐笔能证明已成交的数量，不能证明改量后的最终委托量或终态。
        Some((quantity, average, activity::UNKNOWN))
    } else if (quantity - volume).abs() <= tolerance {
        Some((volume, average, activity::FILLED))
    } else {
        Some((quantity, average, activity::PARTIALLY_FILLED))
    }
}

fn trade_view(trade: &Value, prices: OrderPrices, sizing: &Value, fallback: &Value) -> Value {
    let (fee, asset) = fee(trade, prices);
    let (native, conversion) = match prices {
        OrderPrices::Legacy => (number(&trade["trade_value"]), &trade["value_conversion"]),
        OrderPrices::Confirmed => (
            native_amount(trade, sizing),
            conversion(trade, sizing, fallback),
        ),
    };
    json!({
        "price":number(&trade["trade_price"]),"volume":number(&trade["trade_volume"]),
        "value":converted(native,conversion),"native_value":native,
        "price_currency":conversion["price_currency"],"value_currency":conversion["value_currency"],
        "time":trade["trade_time"],"fee":fee,"fee_asset":asset
    })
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

fn orders_tree(symbol: &str, result: &Value, prices: OrderPrices) -> Vec<Value> {
    let mut by_order: HashMap<String, Vec<&Value>> = HashMap::new();
    for trade in array(&result["trades"]).iter().filter(|t| t.is_object()) {
        by_order
            .entry(identity(&trade["order_id"]))
            .or_default()
            .push(trade);
    }
    let mut counts = HashMap::<String, usize>::new();
    for order in array(&result["orders"]) {
        *counts.entry(identity(&order["order_id"])).or_default() += 1;
    }
    array(&result["orders"])
        .iter()
        .filter(|o| o.is_object())
        .map(|order| {
            let id = identity(&order["order_id"]);
            let raw = by_order.get(&id).map(Vec::as_slice).unwrap_or(&[]);
            let trades: Vec<_> = raw
                .iter()
                .map(|t| trade_view(t, prices, &result["sizing"], &order["value_conversion"]))
                .collect();
            let mut status = text(&order["status"]);
            let mut filled = number(&order["filled_volume"]);
            let mut average = match prices {
                OrderPrices::Confirmed => {
                    order_average(order, if id.is_empty() { &[] } else { &trades })
                }
                OrderPrices::Legacy => number(&order["avg_price"]),
            };
            if matches!(prices, OrderPrices::Confirmed)
                && activity::active(status)
                && !id.trim().is_empty()
                && counts[&id] == 1
            {
                if let Some((qty, avg, state)) =
                    later_fills(symbol, order, raw, array(&result["trades"]))
                {
                    filled = Some(qty);
                    average = Some(avg);
                    status = state;
                }
            }
            json!({
                "order_id":id,"side":side(&order["direction"]),
                "order_type":text(&order["order_type"]).rsplit('.').next().unwrap_or(""),
                "price":number(&order["price"]),"avg_price":average,
                "value_conversion":order["value_conversion"],"volume":number(&order["volume"]),
                "filled_volume":filled,"status":status,
                "client_order_id":client_order_id(order, prices),
                "trades":trades
            })
        })
        .collect()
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

// 不同委托上的多报与漏报可能抵消。逐单核对，避免把总量相同当作证据完整。
struct OrderVolume<'a> {
    side: &'a str,
    filled: f64,
    reported: f64,
    amount: Option<f64>,
    native: Option<f64>,
    value: Option<f64>,
    conversion: &'a Value,
}

fn order_volumes<'a>(
    symbol: &str,
    raw: &[Value],
    orders: &'a [Value],
) -> Option<HashMap<&'a str, OrderVolume<'a>>> {
    if raw.len() != orders.len() {
        return None;
    }
    let mut volumes = HashMap::new();
    for (order, source) in orders.iter().zip(raw) {
        let id = text(&order["order_id"]);
        let side = text(&order["side"]);
        let filled = number(&order["filled_volume"]).filter(|n| *n >= 0.0)?;
        let volume = number(&order["volume"]).filter(|n| *n > 0.0)?;
        if source["symbol"] != symbol
            || id.trim().is_empty()
            || side == "none"
            || (filled > volume * (1.0 + 1e-12)
                && !(activity::active(text(&source["status"]))
                    && order["status"] == activity::UNKNOWN))
            || volumes
                .insert(
                    id,
                    OrderVolume {
                        side,
                        filled,
                        reported: 0.0,
                        amount: Some(0.0),
                        native: Some(0.0),
                        value: Some(0.0),
                        conversion: &order["value_conversion"],
                    },
                )
                .is_some()
        {
            return None;
        }
    }
    Some(volumes)
}

fn verified_fills<'a>(
    symbol: &str,
    result: &Value,
    orders: &'a [Value],
) -> Option<HashMap<&'a str, OrderVolume<'a>>> {
    let trades = array(&result["trades"]);
    trades.first()?;
    let mut volumes = order_volumes(symbol, array(&result["orders"]), orders)?;
    let mut ids = HashSet::new();
    for trade in trades {
        let id = identity(&trade["trade_id"]);
        let order = volumes.get_mut(identity(&trade["order_id"]).as_str())?;
        if !reliable_trade(trade)
            || id.trim().is_empty()
            || !ids.insert(id)
            || trade["symbol"] != symbol
            || side(&trade["direction"]) != order.side
        {
            return None;
        }
        let price = number(&trade["trade_price"]).filter(|p| *p > 0.0)?;
        let quantity = number(&trade["trade_volume"]).filter(|q| *q > 0.0)?;
        order.reported += quantity;
        let native = native_amount(trade, &result["sizing"]);
        let fx = conversion(trade, &result["sizing"], order.conversion);
        let value = converted(native, fx);
        order.native = order.native.zip(native).map(|(sum, v)| sum + v);
        order.value = order.value.zip(value).map(|(sum, v)| sum + v);
        // 委托回报的均价可能已舍入。只在逐笔价款和冻结换算均匹配时，
        // 以同一计量口径累加成交额，保留委托原始均价。
        order.amount = order.amount.and_then(|sum| {
            let total = sum + confirmed_value(trade, price * quantity, order.conversion)?;
            total.is_finite().then_some(total)
        });
    }
    if volumes
        .values()
        .any(|o| (o.reported - o.filled).abs() > 1e-12 * o.filled)
    {
        return None;
    }
    Some(volumes)
}

fn reported_liquidity(trades: &[Value]) -> Option<&'static str> {
    let (mut maker, mut taker) = (false, false);
    for trade in trades {
        if trade["is_maker"].as_bool()? {
            maker = true;
        } else {
            taker = true;
        }
    }
    match (maker, taker) {
        (true, true) => Some("mixed"),
        (true, false) => Some("passive"),
        (false, true) => Some("aggressive"),
        _ => None,
    }
}

fn tca(
    reported: Option<&'static str>,
    result: &Value,
    orders: &[Value],
    fills: &Fills,
    prices: OrderPrices,
) -> Value {
    let trades = array(&result["trades"]);
    let tick = &result["first_tick"];
    let bid = number(&tick["bids"][0][0]);
    let ask = number(&tick["asks"][0][0]);
    let mid = bid
        .zip(ask)
        .filter(|(b, a)| *b > 0.0 && *a > 0.0)
        .map(|(b, a)| (b + a) / 2.0)
        .or_else(|| number(&tick["last_price"]));
    let sell = fills.net < 0.;
    let average = fills.average;
    let slippage = mid.filter(|m| *m > 0.).and_then(|m| match prices {
        OrderPrices::Legacy => average.map(|a| (a - m) / m * 1e4 * if sell { 1.0 } else { -1.0 }),
        OrderPrices::Confirmed if fills.gross > 0. => {
            // 买卖各自相对同一到达中价的改善，按绝对成交量加权。
            Some((fills.net * m - fills.signed_cost?) / (fills.gross * m) * 1e4)
        }
        _ => None,
    });
    let (mut ordered, mut filled) = (0.0, 0.0);
    let mut volume_known = true;
    for order in orders.iter().filter(|o| o.is_object()) {
        let volume = number(&order["volume"]).unwrap_or(0.0).abs();
        let quantity = number(&order["filled_volume"]).unwrap_or(0.0).abs();
        if matches!(prices, OrderPrices::Confirmed)
            && order["status"] == activity::UNKNOWN
            && quantity > volume * (1.0 + 1e-12)
        {
            volume_known = false;
        }
        ordered += volume;
        filled += quantity;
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
    let role = reported.or_else(|| liquidity(average, bid, ask, sell));
    let mut view = json!({"n_orders":array(&result["orders"]).len(),"n_trades":trades.len(),"arrival_bid":bid,"arrival_ask":ask,
        "arrival_mid":mid,"slippage_bps":slippage,"liquidity":role,
        "fill_ratio":(volume_known && ordered>EPS).then(|| filled/ordered),"fee":fees,"fee_asset":fees.and(asset)});
    if matches!(prices, OrderPrices::Confirmed) && role.is_some() {
        view["liquidity_source"] = json!(if reported.is_some() {
            "exchange"
        } else {
            "estimate"
        });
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
    let orders = orders_tree(symbol, result, prices);
    // 持仓变动只覆盖收尾时刻，后续成交不能倒算成收尾时的持仓偏差。
    let at_close: f64 = array(&result["orders"])
        .iter()
        .map(|o| {
            let qty = number(&o["filled_volume"]).unwrap_or_default().abs();
            if side(&o["direction"]) == "sell" {
                -qty
            } else {
                qty
            }
        })
        .sum();
    let verified = match prices {
        OrderPrices::Confirmed => verified_fills(symbol, result, &orders),
        OrderPrices::Legacy => None,
    };
    let reported = verified
        .as_ref()
        .and_then(|_| reported_liquidity(array(&result["trades"])));
    let fills = filled(&orders, prices, verified.as_ref(), &result["sizing"]);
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
    if conversion.is_null() && matches!(prices, OrderPrices::Confirmed) {
        conversion = array(&result["trades"])
            .iter()
            .chain(&orders)
            .map(|item| &item["value_conversion"])
            .find(|v| v.is_object())
            .unwrap_or(conversion);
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
        "target":target,"filled":fills.net,"filled_value":fills.value,"value_currency":currency_or("value_currency"),
        "filled_native_value":fills.native,"native_currency":currency_or("price_currency"),"avg_price":fills.average,
        "before":before,"after":after,"moved":moved,"drift":moved.map(|m|m-at_close),
        "attained_ratio":ratio,"reached":reached,"sizing":sizing,"tca":tca(reported,result,&orders,&fills,prices),
        "orders":orders})
}

// 显式清仓核对实际剩仓。净仓为零仍可能同时持有多空两侧。
type Remaining<'a> = HashMap<&'a str, Option<(f64, f64)>>;

fn remaining(assets: &Value) -> Option<Remaining<'_>> {
    if degraded(assets) || assets["positions_known"] == false {
        return None;
    }
    let mut positions = Remaining::new();
    for p in assets["positions"].as_array()? {
        // 缺少品种会使整份快照不可信。已知品种的异常只影响该品种。
        let symbol = p["symbol"].as_str().filter(|s| !s.is_empty())?;
        let entry = positions.entry(symbol).or_insert(Some((0., 0.)));
        *entry = entry.and_then(|(mut long, mut short)| {
            let qty = number(&p["volume"])?;
            if qty != 0. {
                match text(&p["direction"]).to_uppercase().as_str() {
                    "空头" | "SHORT" => short += qty.abs(),
                    "多头" | "LONG" => long += qty.abs(),
                    "净" | "NET" if qty < 0. => short -= qty,
                    "净" | "NET" => long += qty,
                    _ => return None,
                }
            }
            Some((long, short))
        });
    }
    Some(positions)
}

fn reconciliation(result: &Value, before: &Value, prices: OrderPrices) -> Value {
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
    let after = &result["account_assets"];
    let before_positions = positions(before);
    let after_positions = positions(after);
    let balances = std::cell::LazyCell::new(|| remaining(after));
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
            if matches!(prices, OrderPrices::Confirmed)
                && result["execution_kind"] == "clear_positions"
            {
                let legs = if pending {
                    None
                } else {
                    balances.as_ref().and_then(|values| {
                        values
                            .get(symbol.as_str())
                            .copied()
                            .unwrap_or(Some((0., 0.)))
                    })
                };
                let reached = legs.map(|(long, short)| long == 0. && short == 0.);
                row["reached"] = json!(reached);
                row["attained_ratio"] = json!((reached == Some(true)).then_some(1.0));
                row["remaining_long"] = json!(legs.map(|p| p.0));
                row["remaining_short"] = json!(legs.map(|p| p.1));
                if legs.is_none() {
                    row["after"] = Value::Null;
                    row["moved"] = Value::Null;
                    row["drift"] = Value::Null;
                }
            }
            symbols.push(row);
        }
    }
    json!({"account":{"equity_before":equity(before),"equity_after":equity(after),
        "source_before":source(before),"source_after":source(after)},"symbols":symbols})
}

/// 只用同一次执行的冻结输入补充换算依据，不把当前账户配置套到历史记录上。
pub(crate) fn from_facts(result: &Value, before: &Value, input: &Value) -> Value {
    let mut view = build(result, before, OrderPrices::Confirmed);
    let stop = &result["termination"];
    if result["task_status"] == "TERMINATED" && stop["cancel_unconfirmed"].is_boolean() {
        view["termination"] = json!({
            "cancel_unconfirmed": stop["cancel_unconfirmed"],
            "forced": stop["forced"].as_bool(),
        });
    }
    sizing_weights(&mut view["reconciliation"], input);
    view
}

#[cfg(feature = "python")]
pub fn evidence_reconciliation(result: &Value, before: &Value, input: &Value) -> Value {
    let mut report = reconciliation(result, before, OrderPrices::Confirmed);
    sizing_weights(&mut report, input);
    report
}

fn sizing_weights(report: &mut Value, input: &Value) {
    if let Some(symbols) = report["symbols"].as_array_mut() {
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
}

pub(crate) fn build(result: &Value, before: &Value, prices: OrderPrices) -> Value {
    let mut view = json!({"success":result["success"],"execution_time":result["execution_time"],
        "summary":{},"outcome_symbols":[]});
    view["reconciliation"] = reconciliation(result, before, prices);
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

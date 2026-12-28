//! 只读核对损益归档，金额不直接改变权益。确认采用仍由账户进程按预览版本提交。
use std::collections::{HashMap, HashSet};

use axile_storage::server::income_statement;
use chrono::{DateTime, FixedOffset};
use serde_json::{json, Value};

use super::{current, now, App, Error, Result, QUERY_TIMEOUT};
use crate::pb::{Income, IncomeStatement, StatementDate};

pub(in crate::supervisor::server) async fn income_operation(
    app: &App,
    id: i64,
    config_key: &str,
    op: &str,
    mut fields: Value,
) -> Result<Value> {
    fields["op"] = json!(op);
    fields["account_id"] = json!(id);
    fields["config_key"] = json!(config_key);
    app.db(move |path| Ok(income_statement(path, &fields)))
        .await?
        .map_err(|e| {
            let status = match e.code.as_str() {
                "ACCOUNT_CONFLICT" | "ANALYSIS_VERSION_CHANGED" | "ANALYSIS_PENDING" => 409,
                _ => 503,
            };
            Error::new(status, e.error)
        })
}

async fn download(app: &App, id: i64, key: &str, day: &str) -> Result<Vec<Income>> {
    let owner = app.manager()?;
    let failed = || Error::new(502, "未能取得完整的当日损益流水，原归档已保留");
    let response: IncomeStatement = async {
        owner
            .existing((id, key.to_owned()))?
            .call(
                "GetIncomeStatement",
                StatementDate {
                    day: day.to_owned(),
                },
                QUERY_TIMEOUT,
            )
            .await
    }
    .await
    .map_err(|e| {
        if Error::disconnected(&e).is_some() {
            Error::new(503, "请先连接账户，再查询损益流水")
        } else {
            failed()
        }
    })?;
    if response.rows.len() > 10_000 {
        return Err(failed());
    }
    let mut seen = HashSet::new();
    let zone = FixedOffset::east_opt(8 * 3600).unwrap();
    let expected = super::date(day)?;
    for row in &response.rows {
        let time = DateTime::parse_from_rfc3339(&row.occurred_at).map_err(|_| failed())?;
        if time.with_timezone(&zone).date_naive() != expected
            || !seen.insert(&row.external_id)
            || !row.amount.is_finite()
        {
            return Err(failed());
        }
    }
    Ok(response.rows)
}

pub(in crate::supervisor::server) async fn preview_income(
    app: &App,
    account: &Value,
    config_key: &str,
    currency: &str,
    body: &Value,
) -> Result<Value> {
    let day = body["day"].as_str().unwrap();
    let id = account["id"].as_i64().unwrap();
    let refresh = body["refresh"] == true;
    let mut query = json!({"day":day,"version":body["version"],"range":body["range"]});
    let mut data = if refresh {
        Value::Null
    } else {
        income_operation(app, id, config_key, "read", query.clone()).await?
    };
    if data.is_null() {
        current(account)?;
        let entries = download(app, id, config_key, day).await?;
        if entries.is_empty() {
            if refresh {
                return Err(Error::new(409, "当日无流水，保留原归档"));
            }
            return Ok(json!({"found":false,"items":[],"conflicts":0}));
        }
        query["entries"] = json!(entries);
        query["now"] = json!(now());
        data = income_operation(app, id, config_key, "save", query).await?;
    }
    let mut items = compare(&data, currency, day);
    if body["automatic"] == true && items.iter().any(|item| item["needs_rate"] == true) {
        super::super::analysis::supplement_rates(app, account, &mut items, currency).await?;
    }
    let conflicts = items.iter().filter(|item| item["conflict"] == true).count();
    Ok(json!({"found":true,"items":items,"excluded":data["excluded"],"conflicts":conflicts}))
}

fn text<'a>(row: &'a Value, key: &str) -> &'a str {
    row[key].as_str().unwrap_or_default()
}

fn compare(data: &Value, currency: &str, day: &str) -> Vec<Value> {
    let mut fills = HashMap::<_, Vec<_>>::new();
    let mut rates = HashMap::<_, Vec<_>>::new();
    for fill in data["fills"].as_array().unwrap() {
        let trade = text(fill, "trade_id");
        if !trade.is_empty() {
            fills
                .entry((text(fill, "symbol"), trade))
                .or_default()
                .push(fill);
        }
        if fill["value_currency"] == currency && fill["rate"].as_f64().is_some_and(|rate| rate > 0.)
        {
            rates
                .entry(text(fill, "price_currency"))
                .or_default()
                .push(fill);
        }
    }
    let mut known: HashMap<_, _> = data["known"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| (text(row, "external_id"), row))
        .collect();
    let entries = data["entries"].as_array().unwrap();
    let mut counts = HashMap::new();
    for row in entries {
        *counts
            .entry((
                text(row, "kind"),
                text(row, "symbol"),
                text(row, "trade_id"),
            ))
            .or_insert(0) += 1;
    }
    let mut items = Vec::with_capacity(entries.len());
    for row in entries {
        let mut item = row.clone();
        item["kind"] = json!("income");
        item["entry_type"] = row["kind"].clone();
        item["day"] = json!(day);
        item["key"] = row["external_id"].clone();
        item["downloaded_at_us"] = data["downloaded_at_us"].clone();
        item["value_currency"] = json!(currency);
        item["rate"] = json!(1.);
        item["rate_source"] = Value::Null;
        item["previous"] = Value::Null;
        let kind = text(row, "kind");
        let symbol = text(row, "symbol");
        let trade = text(row, "trade_id");
        let matches = fills.get(&(symbol, trade)).map_or(&[][..], Vec::as_slice);
        let duplicate = counts[&(kind, symbol, trade)] > 1;
        let status = if let Some(saved) = known.remove(text(row, "external_id")) {
            Some(saved_status(&mut item, saved, matches, duplicate))
        } else {
            match kind {
                "fee" | "realized" => trade_status(&mut item, matches, duplicate),
                "flow" => (item["currency"] != currency || item["amount"].as_f64() == Some(0.))
                    .then_some("无法计入本金"),
                "funding" | "rebate" if item["currency"] != currency => rate_status(
                    &mut item,
                    rates.get(text(row, "currency")).map_or(&[], Vec::as_slice),
                ),
                "funding" | "rebate" => None,
                _ => Some("仅供核对"),
            }
        }
        .or_else(|| {
            let rate = item["rate"].as_f64().unwrap_or_default();
            let amount = item["amount"].as_f64().unwrap();
            (rate <= 0. || !(rate * amount).is_finite()).then_some("缺少有效汇率")
        });
        item["status"] = json!(status.unwrap_or("可采用"));
        item["selectable"] = json!(status.is_none());
        item["conflict"] = json!(!matches!(
            status,
            None | Some("一致" | "已采用" | "已撤销" | "仅供核对")
        ));
        items.push(item);
    }
    // Missing from the refreshed archive, or intentionally transferred without it.
    for saved in data["known"].as_array().unwrap() {
        if saved["kind"] == "flow" || !known.contains_key(text(saved, "external_id")) {
            continue;
        }
        items.push(json!({"kind":"income","entry_type":saved["kind"],"key":saved["external_id"],"day":day,
            "symbol":saved["symbol"],"trade_id":text(saved,"trade_id"),"occurred_at":saved["occurred_at"],
            "currency":saved["currency"],"value_currency":saved["value_currency"],"rate":saved["rate"],
            "rate_at_us":saved["rate_at_us"],"rate_source":saved["rate_source"],"amount":saved["amount"],"previous":saved["amount"],
            "saved":saved,"undo":true,"local_only":true,"conflict":true,"selectable":false,"status":"仅有本地修正"}));
    }
    items
}

fn saved_status(
    item: &mut Value,
    saved: &Value,
    matches: &[&Value],
    duplicate: bool,
) -> &'static str {
    item["previous"] = saved["amount"].clone();
    if saved["kind"] != "flow" {
        item["undo"] = json!(true);
        item["saved"] = saved.clone();
        item["rate"] = saved["rate"].clone();
        item["rate_source"] = saved["rate_source"].clone();
        item["rate_at_us"] = saved["rate_at_us"].clone();
    }
    if saved["status"] != "active" {
        return if saved["status"] == "void" {
            "已撤销"
        } else {
            "出入金待核对"
        };
    }
    if saved["kind"] == "fee"
        && (duplicate
            || !matches!(matches,[fill] if fill["trade_key"]==saved["trade_key"] && saved["trade_key"].is_string()))
    {
        item["saved_trade_id"] = json!(saved["trade_id"]
            .as_str()
            .unwrap_or_else(|| text(saved, "trade_key")));
        return "原关联成交需核对";
    }
    if saved["kind"] != item["entry_type"]
        || saved["amount"].as_f64() != item["amount"].as_f64()
        || saved["occurred_at_us"] != item["time_us"]
        || (saved["kind"] != "flow"
            && (saved["symbol"] != item["symbol"] || saved["currency"] != item["currency"]))
    {
        return "已记账流水不一致";
    }
    "已采用"
}

fn trade_status(item: &mut Value, matches: &[&Value], duplicate: bool) -> Option<&'static str> {
    let [fill] = matches else {
        return Some("成交无法唯一匹配");
    };
    if duplicate {
        return Some("成交无法唯一匹配");
    }
    if item["entry_type"] == "realized" {
        // 逐笔计价币种只能用来核对盈亏，不能据此补造冻结汇率。
        let price = text(fill, "price_currency").trim();
        let quote = text(fill, "quote_asset").trim();
        let currency = match (price, quote) {
            ("", "") => return Some("缺少成交计价币种"),
            ("", quote) => quote,
            (price, "") => price,
            _ if price == quote => price,
            _ => return Some("成交计价币种冲突"),
        };
        if text(item, "currency").trim().is_empty() {
            return Some("缺少流水币种");
        }
        if item["currency"] != currency {
            return Some("盈亏币种不符");
        }
        item["previous"] = fill["realized"].clone();
        return Some(match (item["amount"].as_f64(), fill["realized"].as_f64()) {
            (Some(a), Some(b)) if a == b => "一致",
            (Some(_), Some(_)) => "盈亏待核对",
            _ => "缺少盈亏金额",
        });
    }
    if !text(fill, "adjustment").is_empty() {
        return Some("该成交已采用其他流水");
    }
    let currency = text(fill, "fee_currency");
    if !currency.is_empty() && item["currency"] != currency {
        return Some("手续费币种不符");
    }
    item["previous"] = json!(fill["fee"].as_f64().map(|fee| -fee));
    if !currency.is_empty() && item["amount"].as_f64() == item["previous"].as_f64() {
        return Some("一致");
    }
    if fill["external"] == true {
        return Some("补录成交手续费待核对");
    }
    item["trade_key"] = fill["trade_key"].clone();
    if item["currency"] != item["value_currency"] {
        if fill["price_currency"] != item["currency"]
            || fill["value_currency"] != item["value_currency"]
        {
            return Some("缺少成交汇率");
        }
        item["rate"] = fill["rate"].clone();
        item["rate_source"] = json!("fill");
    }
    None
}

fn rate_status(item: &mut Value, rates: &[&Value]) -> Option<&'static str> {
    // 归档已按成交时间升序排列，只接受入账时已发生的最后一笔冻结汇率。
    let end = rates.partition_point(|r| r["trade_time_us"].as_i64() <= item["time_us"].as_i64());
    let Some(rate) = rates[..end].last() else {
        item["needs_rate"] = json!(true);
        return Some("缺少历史汇率");
    };
    item["rate_source"] = json!("trade");
    item["rate_at_us"] = rate["trade_time_us"].clone();
    item["rate"] = rate["rate"].clone();
    None
}

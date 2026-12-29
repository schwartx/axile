//! Frozen cash-flow P&L at the same observations as the account curve.
use crate::analysis::sql as sql_error;
use crate::error::AnalysisError;
fn finite(v: Option<f64>) -> Option<f64> {
    v.filter(|v| v.is_finite())
}
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Position {
    pub(crate) quantity: f64,
    pub(crate) value: Option<f64>,
    pub(crate) product: String,
}

pub(crate) fn product(broker_type: &str, symbol: &str, extra: &Value) -> String {
    if !matches!(broker_type, "tq" | "ctp") {
        return symbol.into();
    }
    let exchange = extra
        .pointer("/position_attributes/exchange_id")
        .or_else(|| extra.get("exchange_id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    match axile_accounting::futures::contract_prefix(symbol) {
        Some(code) if !exchange.is_empty() && code.bytes().all(|c| c.is_ascii_alphabetic()) => {
            format!("{exchange}.{code}")
        }
        _ => symbol.into(),
    }
}

pub(crate) fn positions(
    connection: &Connection,
    account: i64,
    record: Option<i64>,
    at: i64,
    broker_type: &str,
) -> Result<(Option<String>, Option<BTreeMap<String, Position>>), AnalysisError> {
    let root = connection.query_row(
        &format!("SELECT a.asset_id,a.currency,a.positions_kind,a.positions_count,a.observation_valid,a.source,a.extra
         FROM business_asset_snapshot a WHERE a.asset_id={}", crate::performance::observation_asset_id()),
         rusqlite::params![account,record,at], |r| Ok((
            r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?,r.get::<_,String>(2)?,
            r.get::<_,Option<usize>>(3)?,r.get::<_,bool>(4)?,r.get::<_,Option<String>>(5)?,r.get::<_,Option<String>>(6)?)))
        .optional().map_err(sql_error)?;
    let Some((asset, currency, kind, count, valid, source, metadata)) = root else {
        return Ok((None, None));
    };
    if !valid
        || kind != "array"
        || matches!(source.as_deref(), Some("assumed" | "error" | "unavailable"))
    {
        return Ok((currency, None));
    }
    let metadata: Value =
        serde_json::from_str(metadata.as_deref().unwrap_or("")).unwrap_or_default();
    let index = |asset: &str| {
        metadata["asset_indices"][asset]["index"]
            .as_f64()
            .filter(|v| v.is_finite() && *v > 0.0)
    };
    let mut statement=connection.prepare("SELECT symbol,volume,direction,market_value,extra,volume_state,market_value_state,avg_price,avg_price_state FROM business_asset_position WHERE asset_id=?1 ORDER BY ordinal").map_err(sql_error)?;
    let mut rows = statement.query([asset]).map_err(sql_error)?;
    let mut output = BTreeMap::<String, Position>::new();
    let mut seen = 0;
    while let Some(row) = rows.next().map_err(sql_error)? {
        seen += 1;
        let symbol: Option<String> = row.get(0).map_err(sql_error)?;
        let quantity: Option<f64> = row.get(1).map_err(sql_error)?;
        let direction: Option<String> = row.get(2).map_err(sql_error)?;
        let (Some(symbol), Some(quantity)) = (symbol, finite(quantity)) else {
            return Ok((currency, None));
        };
        let quantity_state: String = row.get(5).map_err(sql_error)?;
        if quantity_state != "value" || quantity < 0.0 || symbol.is_empty() {
            return Ok((currency, None));
        }
        let sign = match direction.as_deref() {
            Some("多头" | "LONG" | "long") => 1.0,
            Some("空头" | "SHORT" | "short") => -1.0,
            _ => return Ok((currency, None)),
        };
        let extra: Value = serde_json::from_str(
            &row.get::<_, Option<String>>(4)
                .map_err(sql_error)?
                .unwrap_or_default(),
        )
        .unwrap_or(Value::Null);
        let state: String = row.get(6).map_err(sql_error)?;
        let value = if quantity == 0.0 {
            Some(0.0)
        } else if state == "value" {
            let market = finite(row.get(3).map_err(sql_error)?);
            // A linear wallet contract has no funded principal. Mark only its
            // floating P&L, using the same snapshot indices as its exposure.
            if let Some(quote) = extra["quote_asset"]
                .as_str()
                .filter(|q| !q.is_empty() && Some(*q) != currency.as_deref())
            {
                let average = finite(row.get(7).map_err(sql_error)?);
                let average_state: String = row.get(8).map_err(sql_error)?;
                let floating = || {
                    let fx = index(quote)? / index(currency.as_deref()?)?;
                    let unit = extra
                        .get("volume_multiple")
                        .map_or(Some(1.0), Value::as_f64)?;
                    let cost =
                        average.filter(|p| *p > 0.0 && average_state == "value" && unit > 0.0)?;
                    finite(Some(sign * (market? - cost * quantity * unit * fx)))
                };
                floating()
            } else {
                market.map(|v| v * sign)
            }
        } else {
            None
        };
        let p = output.entry(symbol.clone()).or_insert_with(|| Position {
            quantity: 0.0,
            value: Some(0.0),
            product: product(broker_type, &symbol, &extra),
        });
        p.quantity += quantity * sign;
        p.value = p.value.zip(value).map(|(a, b)| a + b);
    }
    Ok((currency, (count == Some(seen)).then_some(output)))
}

#[derive(Clone)]
pub(crate) struct Fill {
    pub(crate) symbol: String,
    pub(crate) quantity: Option<f64>,
    pub(crate) amount: Option<f64>,
    pub(crate) opening_only: bool,
    pub(crate) fee: Option<f64>,
    pub(crate) currency: Option<String>,
    pub(crate) product: String,
    pub(crate) converted_currency: Option<String>,
}

pub(crate) fn fill(
    row: &rusqlite::Row<'_>,
    broker_type: &str,
    account_currency: Option<&str>,
) -> rusqlite::Result<Fill> {
    let symbol: String = row.get(1)?;
    let extra: Value = serde_json::from_str(&row.get::<_, Option<String>>(6)?.unwrap_or_default())
        .unwrap_or(Value::Null);
    let direction = extra
        .get("direction")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let order_direction: Option<String> = row.get(13)?;
    let direction = if matches!(direction.as_str(), "buy" | "sell" | "0" | "1") {
        direction
    } else {
        order_direction.unwrap_or_default().to_ascii_lowercase()
    };
    let raw_quantity: Option<f64> = row.get(3)?;
    let quantity =
        finite(raw_quantity)
            .filter(|v| *v > 0.0)
            .and_then(|v| match direction.as_str() {
                "buy" | "0" => Some(v),
                "sell" | "1" => Some(-v),
                _ => None,
            });
    let price: Option<f64> = row.get(4)?;
    let multiplier: Option<f64> = row.get(5)?;
    let conversion_recorded: bool = row.get(10)?;
    let rate: Option<f64> = row.get(11)?;
    let rate = if conversion_recorded {
        finite(rate).filter(|v| *v > 0.0)
    } else {
        Some(1.0)
    };
    let price_currency: Option<String> = row.get(16)?;
    let value_currency: Option<String> = row.get(12)?;
    // Older contract fills can carry a frozen price currency but no quote field.
    let side = extra["position_side"].as_str();
    let quote = extra["quote_asset"]
        .as_str()
        .filter(|q| !q.is_empty())
        .or_else(|| {
            if matches!(side, Some("LONG" | "SHORT" | "BOTH")) {
                price_currency.as_deref()
            } else {
                None
            }
        });
    let (amount, opening_only) = if quote.is_some() && quote != account_currency {
        let realized: Option<f64> = row.get(18)?;
        let fx = rate.filter(|_| {
            quote == price_currency.as_deref()
                && account_currency.is_some()
                && account_currency == value_currency.as_deref()
        });
        // Without an explicit realized amount only an increase in exposure
        // is known to realize zero. A reduction needs the actual fill P&L.
        let (pnl, opening_only) = match (realized, extra["offset"].as_str()) {
            (Some(v), _) => (Some(v), false),
            (None, Some("CLOSE")) => (None, false),
            (None, Some("OPEN")) => (Some(0.0), false),
            _ => (Some(0.0), true),
        };
        (
            fx.zip(pnl).and_then(|(r, v)| finite(Some(v * r))),
            opening_only,
        )
    } else {
        let amount = quantity
            .zip(finite(price))
            .zip(finite(multiplier).filter(|v| *v > 0.0))
            .zip(rate)
            .and_then(|(((q, p), m), fx)| finite(Some(-q * p * m * fx)));
        (amount, false)
    };
    let fee_state: String = row.get(8)?;
    let fee = if fee_state == "value" {
        finite(row.get(7)?)
    } else {
        None
    };
    let currency: Option<String> = row.get(9)?;
    // Only the price currency is convertible with this fill's frozen rate.
    let (fee, currency) = if conversion_recorded
        && currency.is_some()
        && currency == price_currency
        && currency != value_currency
    {
        (
            fee.zip(rate).and_then(|(f, fx)| finite(Some(f * fx))),
            value_currency.clone(),
        )
    } else {
        (fee, currency)
    };
    Ok(Fill {
        symbol: symbol.clone(),
        quantity,
        amount,
        opening_only,
        fee,
        currency,
        product: product(broker_type, &symbol, &extra),
        converted_currency: if conversion_recorded {
            Some(value_currency.unwrap_or_else(|| "[unknown]".into()))
        } else {
            None
        },
    })
}

// 柜台时间决定成交归属区间。仅无时间的旧审计行沿用执行时间。
pub(crate) const FILLS:&str="SELECT coalesce(t.trade_time_us,r.created_at_us),COALESCE(NULLIF(t.symbol,''),'[unknown]'),t.trade_id,t.trade_volume,t.trade_price,
        COALESCE(z.unit_multiplier, json_extract(t.extra,'$.multiplier'),(
            SELECT previous.unit_multiplier FROM execution_symbol_sizing previous
            JOIN executerecord pr ON pr.id=previous.record_id
            JOIN execution_symbol_result sr ON sr.record_id=pr.id AND previous.path=sr.path || '/sizing'
            WHERE pr.account_id=t.account_id AND sr.map_key=t.symbol AND previous.unit_multiplier>0
              AND pr.result_staged=0 AND (pr.created_at_us,pr.id)<=(r.created_at_us,r.id)
            ORDER BY pr.created_at_us DESC,pr.id DESC LIMIT 1
        )),t.extra,coalesce(-f.amount,t.fee),CASE WHEN f.amount IS NOT NULL OR t.fee IS NOT NULL THEN 'value' ELSE 'absent' END,coalesce(f.currency,t.fee_currency),
        t.rate IS NOT NULL OR t.price_currency IS NOT NULL OR t.value_currency IS NOT NULL,
        t.rate,t.value_currency,
        (SELECT CASE WHEN count(DISTINCT lower(o.direction))=1 THEN min(lower(o.direction)) END
         FROM execution_order o WHERE o.record_id=s.record_id AND o.path=s.path || '/orders'
         AND o.order_id=t.order_id),r.id,t.trade_key,
        t.price_currency,t.trade_key,t.realized_pnl
        FROM account_trade t LEFT JOIN executerecord r ON t.account_id=r.account_id AND t.execution_id=r.execution_id
        LEFT JOIN execution_symbol_result s ON s.record_id=r.id AND s.map_key=t.symbol
        LEFT JOIN execution_symbol_sizing z ON z.record_id=r.id AND z.path=s.path||'/sizing'
        LEFT JOIN account_income_adjustment f ON t.account_id=f.account_id AND t.trade_key=f.trade_key
        WHERE t.account_id=?1 AND t.supplement IS NULL
          AND coalesce(t.trade_time_us,r.created_at_us)>?2 AND coalesce(t.trade_time_us,r.created_at_us)<=?3
        ORDER BY 1,r.id,t.trade_key";

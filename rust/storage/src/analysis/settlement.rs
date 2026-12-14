//! Match immutable statement rows. Only reviewed day-level repairs may add missing fills.
use super::{failure, sql};
use crate::{
    ctp_settlement::{self, Trade},
    error::AnalysisError,
    writer_scope,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

// SHFE pads numeric trade IDs with spaces in CTP and zeros in statements.
// Only normalize comparisons. Stored keys remain usable for audit and removal.
pub(crate) fn trade_key(key: &str) -> String {
    let Some((prefix, id)) = key.rsplit_once(':') else {
        return key.into();
    };
    if !key.starts_with("SHFE:") || id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return key.into();
    }
    let digits = id.trim_start_matches('0');
    format!("{prefix}:{}", if digits.is_empty() { "0" } else { digits })
}

pub(crate) fn register_trade_key(c: &Connection) -> rusqlite::Result<()> {
    use rusqlite::functions::FunctionFlags;
    c.create_scalar_function(
        "ctp_trade_key",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| Ok(ctx.get::<Option<String>>(0)?.map(|key| trade_key(&key))),
    )
}

fn stored_fee(c: &Connection, account: i64, key: &str) -> rusqlite::Result<Option<(String, f64)>> {
    let query = if key.starts_with("SHFE:") {
        "SELECT trade_key,amount FROM account_settlement_fee WHERE account_id=?1
         AND trade_key GLOB ?3 AND ctp_trade_key(trade_key)=?2 ORDER BY trade_key LIMIT 1"
    } else {
        "SELECT trade_key,amount FROM account_settlement_fee WHERE account_id=?1 AND trade_key=?2"
    };
    let mut stmt = c.prepare_cached(query)?;
    let read = |r: &rusqlite::Row| Ok((r.get(0)?, r.get(1)?));
    if key.starts_with("SHFE:") {
        let prefix = key.rsplit_once(':').unwrap().0;
        stmt.query_row(
            params![account, trade_key(key), format!("{prefix}:*")],
            read,
        )
        .optional()
    } else {
        stmt.query_row((account, key), read).optional()
    }
}

pub(crate) fn amount(c: &Connection, account: i64, key: &str) -> rusqlite::Result<Option<f64>> {
    Ok(stored_fee(c, account, key)?.map(|(_, amount)| amount))
}

// A night session's calendar date can differ from its trading day.
const FILLS: &str = "SELECT ctp_trade_key(json_extract(t.extra,'$.exchange_id') || ':' || ?2 || ':' || t.symbol || ':' || trim(json_extract(t.trade_id,'$'))),
 t.trade_price,t.trade_volume,json_extract(t.extra,'$.direction'),json_extract(t.extra,'$.offset_flag')
 FROM business_trade t JOIN executerecord e ON t.record_id=e.id
 WHERE e.account_id=?1 AND e.result_staged=0 AND e.channel_type='ctp'
 AND json_extract(t.extra,'$.trading_day')=?2 AND t.trade_id IS NOT NULL
 UNION
 SELECT ctp_trade_key(trade_key),json_extract(payload,'$.price'),json_extract(payload,'$.volume'),
 CASE json_extract(payload,'$.direction') WHEN 'BUY' THEN '0' WHEN 'SELL' THEN '1' END,
 json_extract(payload,'$.offset') FROM account_external_trade WHERE account_id=?1
 AND trade_key LIKE '%:' || ?2 || ':%'";

struct Matches {
    fees: BTreeMap<String, f64>,
    known: BTreeSet<String>,
    total: usize,
}

fn compare(
    c: &Connection,
    account: i64,
    day: &str,
    fees: &[Trade],
) -> Result<Matches, AnalysisError> {
    let mut candidates = BTreeMap::new();
    for fee in fees {
        if candidates.insert(trade_key(&fee.key), fee).is_some() {
            return Err(failure("INVALID_REQUEST", "结算单成交编号重复"));
        }
    }
    let mut stmt = c.prepare(FILLS).map_err(sql)?;
    let mut rows = stmt.query((account, day)).map_err(sql)?;
    let mut matched = BTreeMap::new();
    let mut total = 0;
    let mut seen = BTreeSet::new();
    while let Some(row) = rows.next().map_err(sql)? {
        total += 1;
        let Some(key) = row.get::<_, Option<String>>(0).map_err(sql)? else {
            continue;
        };

        // UNION removes identical copies. A repeated key here has conflicting fill facts.
        if !seen.insert(key.clone()) {
            return Err(failure(
                "INVALID_REQUEST",
                "本地成交编号对应多条不同成交，未更新手续费",
            ));
        }
        let Some(fee) = candidates.get(key.as_str()) else {
            continue;
        };
        let offset = row.get::<_, Option<String>>(4).map_err(sql)?;
        let open = match offset.as_deref() {
            Some("0") => true,
            Some("1" | "3" | "4") => false,
            _ => continue,
        };
        if row.get::<_, Option<f64>>(1).map_err(sql)? == Some(fee.price)
            && row.get::<_, Option<f64>>(2).map_err(sql)? == Some(fee.volume)
            && row.get::<_, Option<String>>(3).map_err(sql)?.as_deref() == Some(fee.direction)
            && (fee.offset == "0") == open
        {
            matched.insert(fee.key.clone(), fee.amount);
        }
    }
    Ok(Matches {
        fees: matched,
        known: seen,
        total,
    })
}

fn write_fee(c: &Connection, account: i64, key: &str, value: f64) -> Result<usize, AnalysisError> {
    let stored = if key.starts_with("SHFE:") {
        stored_fee(c, account, key).map_err(sql)?
    } else {
        None
    };
    let key = stored.as_ref().map_or(key, |(k, _)| k.as_str());
    c.execute("INSERT INTO account_settlement_fee(account_id,trade_key,amount) VALUES(?1,?2,?3)
            ON CONFLICT(account_id,trade_key) DO UPDATE SET amount=excluded.amount WHERE amount!=excluded.amount",
            params![account,key,value]).map_err(sql)
}

fn reconcile(
    c: &Connection,
    account: i64,
    day: &str,
    fees: &[Trade],
) -> Result<Value, AnalysisError> {
    let Matches {
        fees: matched,
        total,
        ..
    } = compare(c, account, day, fees)?;
    let mut updated = 0;
    for (key, value) in &matched {
        updated += write_fee(c, account, key, *value)?;
    }
    if updated > 0 {
        c.execute("UPDATE account_analysis SET source_version=source_version+1,dirty_record=0,requested=1,failures=0,retry_at_us=0,error=NULL WHERE account_id=?1",[account]).map_err(sql)?;
    }
    Ok(
        json!({"trading_day":day,"matched":matched.len(),"updated":updated,"unmatched":total-matched.len(),"statement_only":fees.len()-matched.len()}),
    )
}

fn statement_fields(q: &Value) -> Result<(&str, &str), AnalysisError> {
    let currency = q["currency"]
        .as_str()
        .ok_or_else(|| failure("INVALID_REQUEST", "结算单币种无效"))?;
    let content = q["content"]
        .as_str()
        .ok_or_else(|| failure("INVALID_REQUEST", "结算单正文无效"))?;
    Ok((currency, content))
}

pub(crate) fn save(path: &str, q: &Value) -> Result<Value, AnalysisError> {
    let account = q["account_id"]
        .as_i64()
        .ok_or_else(|| failure("INVALID_REQUEST", "账户无效"))?;
    let day = q["trading_day"]
        .as_str()
        .ok_or_else(|| failure("INVALID_REQUEST", "交易日无效"))?;
    let (currency, content) = statement_fields(q)?;
    let fees = ctp_settlement::trades(day, currency, content)?;
    if fees.is_empty() {
        return Ok(json!({"matched":0,"updated":0}));
    }
    let c = writer_scope::open_writer(Path::new(path))?;
    writer_scope::immediate(&c, || {
        if crate::connection_state::saved_key(&c, account)?.as_deref() != q["config_key"].as_str() {
            return Err(failure("ACCOUNT_CONFLICT", "账户配置已变化，请重新查询"));
        }
        reconcile(&c, account, day, &fees)
    })
}

pub(super) fn days(
    c: &Connection,
    s: &super::State,
    start: i64,
) -> Result<Vec<String>, AnalysisError> {
    let mut stmt=c.prepare("SELECT day FROM analysis_calendar_day WHERE channel='ctp' AND status='available_open'
      AND day BETWEEN date(?1/1000000,'unixepoch','+8 hours') AND date(?2/1000000,'unixepoch','+8 hours') ORDER BY day DESC").map_err(sql)?;
    let rows = stmt
        .query_map((start, s.last_time), |r| r.get(0))
        .map_err(sql)?;
    rows.collect::<rusqlite::Result<_>>().map_err(sql)
}

pub(super) fn preview(c: &Connection, s: &super::State, q: &Value) -> Result<Value, AnalysisError> {
    let account = s.account_id;
    let day = q["day"].as_str().unwrap_or_default();
    let trading_day = day.replace('-', "");
    let (currency, content) = statement_fields(q)?;
    let fees = ctp_settlement::trades(&trading_day, currency, content)?;
    let equity = ctp_settlement::equity(content)?;
    let net = ctp_settlement::net_transfer(content);
    if fees.is_empty() && equity.is_none() && net.is_none() {
        return Err(failure(
            "INVALID_REQUEST",
            "未识别到日终权益、出入金或成交明细",
        ));
    }
    let matched = compare(c, account, &trading_day, &fees)?;
    let mut items = Vec::new();
    let mut conflicts = 0;
    for fee in fees {
        let key = fee.key.as_str();
        let previous = amount(c, account, key).map_err(sql)?;
        let kind = if let Some(value) = matched.fees.get(key) {
            if previous == Some(*value) {
                continue;
            }
            "fee"
        } else if matched.known.contains(&trade_key(key))
            || !fee.multiplier.is_some_and(|m| m > 0.0)
        {
            conflicts += 1;
            continue;
        } else {
            "trade"
        };
        items.push(json!({"kind":kind,"day":day,"key":key,"amount":fee.amount,"previous":previous,"price":fee.price,"volume":fee.volume,"direction":fee.direction,"offset":fee.offset,"multiplier":fee.multiplier}));
    }
    if let Some(equity) = equity {
        let previous = c
            .query_row(
                "SELECT equity FROM account_settlement_equity WHERE account_id=?1 AND day=?2",
                (account, day),
                |r| r.get::<_, f64>(0),
            )
            .optional()
            .map_err(sql)?;
        if previous != Some(equity) {
            items.push(
                json!({"kind":"asset","day":day,"key":day,"amount":equity,"previous":previous}),
            );
        }
    }
    if let Some(amount) = net {
        items.extend(crate::cash_flows::statement_item(c, account, day, amount)?);
    }
    for item in &mut items {
        item["downloaded_at_us"] = q["downloaded_at_us"].clone();
    }
    Ok(json!({"items":items,"conflicts":conflicts}))
}

pub(super) fn apply(
    c: &Connection,
    s: &super::State,
    items: &[Value],
    q: &Value,
) -> Result<(), AnalysisError> {
    let account = s.account_id;
    if s.trade_channel != "ctp" {
        return Err(failure("INVALID_REQUEST", "账户配置已变化，请重新查询"));
    }
    let mut trades = Vec::new();
    let archive = crate::ctp_statements::Archive::open(c, q)?;
    let mut verified = std::collections::HashSet::new();
    for item in items {
        let day = item["day"].as_str().unwrap();
        let version = item["downloaded_at_us"].as_i64();
        if verified.insert((day, version)) {
            archive.verify(c, day, version)?;
        }
        if item["kind"] == "flow" {
            let now = crate::time_us::parse(q["now"].as_str().unwrap_or_default())
                .map_err(|e| failure("INVALID_REQUEST", e))?;
            crate::cash_flows::apply_statement(c, account, item, now)?;
            continue;
        }
        let key = item["key"].as_str().unwrap();
        let value = item["amount"].as_f64().unwrap();
        // 15:15 is a daily accounting boundary, never a broker-reported execution time.
        let cutoff = format!("{day}T15:15:00+08:00");
        if item["kind"] == "asset" {
            let at = crate::time_us::parse(&cutoff).map_err(|e| failure("INVALID_REQUEST", e))?;
            c.execute(
                "INSERT INTO account_settlement_equity VALUES(?1,?2,?3,?4)
            ON CONFLICT(account_id,day) DO UPDATE SET equity=excluded.equity",
                params![account, day, at, value],
            )
            .map_err(sql)?;
            continue;
        }
        if item["kind"] == "trade" {
            let mut fields = key.split(':');
            trades.push(json!({"key":key,"exchange":fields.next(),"symbol":fields.nth(1),
              "settlement_day":day,"time":cutoff,"price":item["price"],"volume":item["volume"],
              "direction":if item["direction"]=="0" {"BUY"}else{"SELL"},"offset":item["offset"],"multiplier":item["multiplier"]}));
        }
        write_fee(c, account, key, value)?;
    }
    if !trades.is_empty() {
        super::external::save(c, s, &json!({"trades":trades}))?;
    }
    Ok(())
}

//! Daily broker_type ledger. Downloading never changes returns or execution facts.
use super::{failure, read, rows, sql, State};
use crate::{cash_flows, connection_state, error::AnalysisError, time_us, writer_scope};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{collections::BTreeSet, path::Path};

fn invalid(message: impl Into<String>) -> AnalysisError {
    failure("INVALID_REQUEST", message)
}

pub(super) fn check_config(c: &Connection, account: i64, key: &str) -> Result<(), AnalysisError> {
    if connection_state::saved_key(c, account)?.as_deref() != Some(key) {
        return Err(failure(
            "ACCOUNT_CONFLICT",
            "账户配置已变化，请重新核对流水",
        ));
    }
    Ok(())
}

fn guard(c: &Connection, account: i64, key: &str, q: &Value) -> Result<State, AnalysisError> {
    check_config(c, account, key)?;
    read::guard(
        c,
        account,
        q["version"].as_str().unwrap_or_default(),
        q["range"].as_str().unwrap_or_default(),
    )
}

fn entry_time(item: &Value) -> Result<i64, AnalysisError> {
    time_us::parse(item["occurred_at"].as_str().unwrap_or_default()).map_err(invalid)
}

// The baseline equity already includes entries through that instant.
fn in_window(s: &State, at: i64) -> bool {
    matches!((s.baseline_time, s.last_time), (Some(start), Some(end)) if start < at && at <= end)
}

fn preview(c: &Connection, account: i64, key: &str, q: &Value) -> Result<Value, AnalysisError> {
    let state = guard(c, account, key, q)?;
    let day = q["day"].as_str().unwrap_or_default();
    let start = time_us::parse(&format!("{day}T00:00:00+08:00")).map_err(invalid)?;
    let end = start + 86_400_000_000_i64;
    let archive = c
        .query_row(
            "SELECT entries,downloaded_at_us FROM account_income_statement
        WHERE account_id=?1 AND config_key=?2 AND day=?3",
            params![account, key, day],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )
        .optional()
        .map_err(sql)?;
    // Accepted adjustments outlive downloads, including on a transferred account.
    let mut known = rows(c, "SELECT a.external_id,a.kind,a.amount,a.currency,a.occurred_at_us,a.symbol,'active' status,
        a.rate,a.rate_at_us,a.rate_source,a.trade_key,a.value_currency,CAST(json_extract(t.trade_id,'$') AS TEXT) trade_id
        FROM account_income_adjustment a LEFT JOIN account_trade t
        ON t.account_id=a.account_id AND t.trade_key=a.trade_key
        WHERE a.account_id=?1 AND a.occurred_at_us>=?2 AND a.occurred_at_us<?3
        AND a.occurred_at_us>?4 AND a.occurred_at_us<=?5
        ORDER BY a.occurred_at_us,a.external_id", &[&account,&start,&end,&state.baseline_time,&state.last_time])?;
    if archive.is_none() && known.is_empty() {
        return Ok(Value::Null);
    }
    for row in &mut known {
        row["occurred_at"] =
            json!(time_us::format(row["occurred_at_us"].as_i64().unwrap()).map_err(invalid)?);
    }
    known.extend(rows(c,"SELECT external_id,'flow' kind,CASE direction WHEN 'deposit' THEN amount ELSE -amount END amount,
        occurred_at_us,status FROM account_cash_flow WHERE account_id=?1 AND occurred_at_us>=?2
        AND occurred_at_us<?3 AND source='broker'", &[&account,&start,&end])?);
    let version = archive.as_ref().map(|(_, v)| *v);
    let archive: Vec<Value> = match archive {
        Some((entries, _)) => serde_json::from_str(&entries).map_err(|e| invalid(e.to_string()))?,
        None => vec![],
    };
    let count = archive.len();
    let mut entries = Vec::new();
    for mut item in archive {
        let at = entry_time(&item)?;
        if in_window(&state, at) {
            item["time_us"] = json!(at);
            entries.push(item);
        }
    }
    let excluded = count - entries.len();
    let mut fills = rows(c, "SELECT t.trade_key,t.symbol,CAST(json_extract(t.trade_id,'$') AS TEXT) trade_id,
        t.trade_time_us,f.external_id AS adjustment,coalesce(-f.amount,t.fee) fee,coalesce(f.currency,t.fee_currency) fee_currency,
        t.realized_pnl AS realized,
        json_extract(CASE WHEN json_valid(t.extra) THEN t.extra END,'$.quote_asset') AS quote_asset,
        t.rate AS rate,t.price_currency AS price_currency,t.value_currency AS value_currency,0 AS external
        FROM account_trade t JOIN account a ON a.id=t.account_id
        LEFT JOIN account_income_adjustment f ON t.account_id=f.account_id AND t.trade_key=f.trade_key
        WHERE t.account_id=?1 AND a.broker_type=?2 AND t.supplement IS NULL
        AND t.trade_time_us>=?3 AND t.trade_time_us<?4 ORDER BY t.trade_time_us,t.trade_key",
        &[&account,&state.broker_type,&start,&end])?;
    for trade in super::external::saved(c, account, start - 1, end - 1)? {
        if let Some(history) = trade.history {
            let mut row = json!(history);
            row["symbol"] = json!(trade.symbol);
            row["trade_time_us"] = json!(time_us::parse(&trade.time).map_err(invalid)?);
            row["adjustment"] = Value::Null;
            row["external"] = json!(true);
            fills.push(row);
        }
    }
    fills.sort_by_key(|row| row["trade_time_us"].as_i64());
    Ok(
        json!({"entries":entries,"excluded":excluded,"downloaded_at_us":version,"fills":fills,"known":known}),
    )
}

pub fn operation(path: &str, q: &Value) -> Result<Value, AnalysisError> {
    let path = Path::new(path);
    let account = q["account_id"]
        .as_i64()
        .ok_or_else(|| invalid("账户无效"))?;
    let key = q["config_key"]
        .as_str()
        .ok_or_else(|| invalid("缺少配置版本"))?;
    if q["op"] == "scope" {
        return crate::with_read_snapshot(path, |c| {
            let s = guard(c, account, key, q)?;
            let (Some(start), Some(end)) = (s.baseline_time, s.last_time) else {
                return Ok(Value::Null);
            };
            if start >= end {
                return Ok(Value::Null);
            }
            let first = time_us::local_datetime(start + 1)
                .map_err(invalid)?
                .date()
                .to_string();
            let last = time_us::local_datetime(end)
                .map_err(invalid)?
                .date()
                .to_string();
            let days = rows(
                c,
                "SELECT day FROM account_income_statement WHERE account_id=?1 AND config_key=?2
                AND day BETWEEN ?3 AND ?4
                UNION SELECT date(occurred_at_us / 1000000,'unixepoch','+8 hours') AS day
                FROM account_income_adjustment WHERE account_id=?1 AND occurred_at_us>?5 AND occurred_at_us<=?6
                ORDER BY day DESC",
                &[&account, &key, &first, &last,&start,&end],
            )?;
            Ok(json!({"first":first,"last":last,"days":days}))
        });
    }
    if let Some(entries) = q["entries"].as_array() {
        let day = q["day"].as_str().ok_or_else(|| invalid("缺少日期"))?;
        let now = time_us::parse(q["now"].as_str().unwrap_or_default()).map_err(invalid)?;
        let c = writer_scope::open_writer(path)?;
        writer_scope::immediate(&c, || {
            guard(&c, account, key, q)?;
            crate::accounts::ensure_current_on(&c, account)?;
            c.execute("INSERT INTO account_income_statement VALUES(?1,?2,?3,?4,?5)
                ON CONFLICT(account_id,config_key,day) DO UPDATE SET entries=excluded.entries,downloaded_at_us=excluded.downloaded_at_us",
                params![account,key,day,json!(entries).to_string(),now]).map_err(sql)?;
            Ok(())
        })?;
    }
    crate::with_read_snapshot(path, |c| preview(c, account, key, q))
}

pub(super) fn apply(
    c: &Connection,
    s: &State,
    items: &[Value],
    q: &Value,
) -> Result<(), AnalysisError> {
    let account = s.account_id;
    let key = q["config_key"]
        .as_str()
        .ok_or_else(|| invalid("缺少配置版本"))?;
    check_config(c, account, key)?;
    crate::accounts::ensure_current_on(c, account)?;
    let now = time_us::parse(q["now"].as_str().unwrap_or_default()).map_err(invalid)?;
    let mut checked = BTreeSet::new();
    for item in items {
        let at = entry_time(item)?;
        if !in_window(s, at) {
            return Err(invalid("损益流水不在当前绩效范围"));
        }
        if item["undo"] == true {
            let saved = &item["saved"];
            let original = saved["occurred_at_us"]
                .as_i64()
                .filter(|t| in_window(s, *t))
                .ok_or_else(|| invalid("修正不在当前绩效范围"))?;
            let removed=c.execute("DELETE FROM account_income_adjustment WHERE account_id=?1 AND external_id=?2
                AND kind=?3 AND occurred_at_us=?4 AND symbol=?5 AND amount=?6 AND currency=?7 AND rate=?8
                AND value_currency=?9 AND trade_key IS ?10 AND rate_at_us IS ?11 AND rate_source IS ?12",
                params![account,item["key"].as_str(),saved["kind"].as_str(),original,saved["symbol"].as_str(),
                saved["amount"].as_f64(),saved["currency"].as_str(),saved["rate"].as_f64(),saved["value_currency"].as_str(),
                saved["trade_key"].as_str(),saved["rate_at_us"].as_i64(),saved["rate_source"].as_str()]).map_err(sql)?;
            if removed != 1 {
                return Err(invalid("修正已变化，请重新核对"));
            }
            crate::transfer_ops::corrections::record(
                c,
                "account_income_adjustment",
                json!([account, item["key"]]),
                original,
                true,
            )?;
            continue;
        }
        let day = item["day"].as_str().ok_or_else(|| invalid("缺少日期"))?;
        let version = item["downloaded_at_us"]
            .as_i64()
            .ok_or_else(|| invalid("缺少归档版本"))?;
        if checked.insert((day, version)) {
            let current: bool = c
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM account_income_statement
                WHERE account_id=?1 AND config_key=?2 AND day=?3 AND downloaded_at_us=?4)",
                    params![account, key, day, version],
                    |r| r.get(0),
                )
                .map_err(sql)?;
            if !current {
                return Err(failure("ACCOUNT_CONFLICT", "损益流水已更新，请重新核对"));
            }
        }
        let amount = item["amount"].as_f64().ok_or_else(|| invalid("金额无效"))?;
        if item["entry_type"] == "flow" {
            let flow = json!({"direction":if amount>0.0 {"deposit"}else{"withdraw"},"amount":amount.abs(),
                "external_id":item["key"],"occurred_at":item["occurred_at"]});
            if !cash_flows::sync_one(c, account, &flow, now)? {
                return Err(invalid("出入金已处理，请重新核对"));
            }
        } else {
            crate::transfer_ops::corrections::record(
                c,
                "account_income_adjustment",
                json!([account, item["key"]]),
                at,
                false,
            )?;
            insert_adjustment(c, account, item, at, amount)?;
        }
    }
    Ok(())
}

fn insert_adjustment(
    c: &Connection,
    account: i64,
    item: &Value,
    at: i64,
    amount: f64,
) -> Result<(), AnalysisError> {
    let key = item["trade_key"].as_str();
    let inserted = c
        .execute(
            "INSERT INTO account_income_adjustment
        SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12
        WHERE ?3!='fee' OR EXISTS(SELECT 1 FROM account_trade t
        WHERE t.account_id=?1 AND t.trade_key=?10 AND t.symbol=?5
        AND CAST(json_extract(t.trade_id,'$') AS TEXT)=?13)
        ON CONFLICT DO NOTHING",
            params![
                account,
                item["key"].as_str(),
                item["entry_type"].as_str(),
                at,
                item["symbol"].as_str(),
                amount,
                item["currency"].as_str(),
                item["rate"].as_f64(),
                item["value_currency"].as_str(),
                key,
                item["rate_at_us"].as_i64(),
                item["rate_source"].as_str(),
                item["trade_id"].as_str()
            ],
        )
        .map_err(sql)?;
    if inserted != 1 {
        return Err(invalid("流水或成交已变化，请重新核对"));
    }
    Ok(())
}

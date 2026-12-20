use super::{invalid, sql, AnalysisError, Connection};
use rusqlite::functions::FunctionFlags;

const COLUMNS: &str = "record_id,path,collection_path,ordinal,state,malformed_value,symbol,trade_time_us,trade_id,order_id,trade_volume,trade_price,trade_value,extra,trade_id_state,order_id_state,conversion_recorded,fee,fee_state,fee_currency,audit_evidence";

pub(super) fn check(c: &Connection) -> Result<(), AnalysisError> {
    if c.query_row(
        "SELECT EXISTS(SELECT 1 FROM account_trade WHERE record_id IS NULL AND supplement IS NULL)",
        [],
        |r| r.get::<_, bool>(0),
    )
    .map_err(sql)?
    {
        return Err(invalid("存在旧版本无法表示的独立账户成交，禁止降级"));
    }
    Ok(())
}

pub(super) fn migrate(c: &Connection, upgrade: bool) -> Result<(), AnalysisError> {
    let (from, to) = if upgrade {
        ("business_trade", "account_trade")
    } else {
        ("account_trade", "business_trade")
    };
    let triggers=c.prepare("SELECT sql FROM sqlite_schema WHERE type='trigger' AND tbl_name=?1 AND (name LIKE 'business_facts_0034_%' OR name LIKE 'incremental_%')").map_err(sql)?
        .query_map([from],|r|r.get::<_,String>(0)).map_err(sql)?.collect::<Result<Vec<_>,_>>().map_err(sql)?;
    let retain: String = c
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name='business_facts_0034_record_retain_assets'",
            [],
            |r| r.get(0),
        )
        .map_err(sql)?;
    let remove = "DELETE FROM \"business_trade\" WHERE record_id=OLD.id;";
    let detach = "UPDATE account_trade SET record_id=NULL WHERE record_id=OLD.id;";
    let retain = if upgrade {
        retain.replace(remove, detach)
    } else {
        retain.replace(detach, remove)
    };
    c.execute_batch("DROP TRIGGER business_facts_0034_record_retain_assets")
        .map_err(sql)?;
    let script = if upgrade {
        c.create_scalar_function(
            "account_trade_key",
            3,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
            |ctx| {
                let symbol = ctx.get::<Option<String>>(0)?;
                let id = ctx.get::<Option<String>>(1)?;
                let extra = ctx.get::<Option<String>>(2)?;
                Ok((|| {
                    crate::business_facts_ops::result_trades::key(
                        symbol.as_deref()?,
                        &serde_json::from_str(id.as_deref()?).ok()?,
                        &serde_json::from_str(extra.as_deref().unwrap_or("null"))
                            .unwrap_or_default(),
                    )
                })())
            },
        )
        .map_err(sql)?;
        include_str!("account_trades.sql")
    } else {
        check(c)?;
        c.execute_batch(include_str!("external_trades.sql"))
            .map_err(sql)?;
        c.execute_batch(include_str!("order_recovery.sql"))
            .map_err(sql)?;
        include_str!("restore_trades.sql")
    };
    let (copy, cleanup) = script.split_once("-- 清理旧表").unwrap();
    c.execute_batch(&copy.replace("TRADE_COLUMNS", COLUMNS))
        .map_err(sql)?;
    crate::transfer_ops::migrate_trade_hashes(c, upgrade)?;
    c.execute_batch(cleanup).map_err(sql)?;
    c.execute_batch(&retain).map_err(sql)?;
    for trigger in triggers {
        c.execute_batch(
            &trigger
                .replace(&format!("\"{from}\""), &format!("\"{to}\""))
                .replace(&format!(" ON {from} "), &format!(" ON {to} ")),
        )
        .map_err(sql)?;
    }
    Ok(())
}

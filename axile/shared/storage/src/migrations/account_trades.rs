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

pub(super) fn check_ownership(c: &Connection, target: u32) -> Result<(), AnalysisError> {
    let blocked:bool=c.query_row(
        "WITH old AS (SELECT e.account_id,m.value->>'trade_key' AS trade_key
          FROM execution_extension x JOIN executerecord e ON e.id=x.record_id, json_each(x.legacy_trades,'$.items') m)
         SELECT EXISTS(SELECT 1 FROM account_trade t LEFT JOIN old USING(account_id,trade_key)
           WHERE t.supplement IS NULL AND old.trade_key IS NULL AND
           (?1 OR (t.rate IS NOT NULL AND json_extract(t.extra,'$.conversion.rate') IS NOT t.rate)
            OR EXISTS(SELECT 1 FROM account_income_adjustment a WHERE a.account_id=t.account_id AND a.trade_key=t.trade_key)))",
        [target < super::TRADE_REVISION],|r|r.get(0)).map_err(sql)?;
    if blocked {
        return Err(invalid(
            "旧版本无法无损表示独立成交或其费用、换算，禁止降级",
        ));
    }
    Ok(())
}

// 0052 移除旧执行格式。旧表的写入约束与触发器仅在降级时从已发布的建库代码恢复。
pub(super) fn ownership(c: &Connection, upgrade: bool) -> Result<(), AnalysisError> {
    let retain = "business_facts_0034_record_retain_assets";
    crate::transfer_ops::ownership_hashes(c, true)?;
    if upgrade {
        let missing: bool = c.query_row("SELECT
            EXISTS(SELECT 1 FROM business_trade_collection b LEFT JOIN execution_extension x USING(record_id) WHERE x.record_id IS NULL)
            OR EXISTS(SELECT 1 FROM account_trade t LEFT JOIN execution_extension x USING(record_id) WHERE t.record_id IS NOT NULL AND x.record_id IS NULL)
            OR EXISTS(SELECT 1 FROM business_trade_conversion v LEFT JOIN account_trade t ON t.record_id=v.record_id AND t.path=v.trade_path WHERE t.trade_key IS NULL)",[],|r|r.get(0)).map_err(sql)?;
        if missing {
            return Err(invalid("旧成交审计证据缺少所属记录，无法无损迁移"));
        }
        let trigger: String = c
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE name=?1",
                [retain],
                |r| r.get(0),
            )
            .map_err(sql)?;
        c.execute_batch(&format!("DROP TRIGGER {retain}"))
            .map_err(sql)?;
        c.execute_batch(include_str!("trade_ownership.sql"))
            .map_err(sql)?;
        c.execute_batch(
            &trigger
                .replace(
                    "UPDATE account_trade SET record_id=NULL WHERE record_id=OLD.id;",
                    "",
                )
                .replace(
                    "DELETE FROM \"business_trade_collection\" WHERE record_id=OLD.id;",
                    "",
                )
                .replace(
                    "DELETE FROM \"business_trade_conversion\" WHERE record_id=OLD.id;",
                    "",
                ),
        )
        .map_err(sql)?;
    } else {
        let template = Connection::open_in_memory().map_err(sql)?;
        crate::calendar::register_time_function(&template).map_err(sql)?;
        super::move_public(
            &template,
            &mut super::State::default(),
            super::TRADE_REVISION,
            true,
            &serde_json::Value::Null,
        )?;
        c.execute_batch("DROP TRIGGER business_facts_0034_record_retain_assets;
            DROP INDEX account_trade_time; DROP INDEX account_trade_execution; DROP INDEX account_trade_identity;
            ALTER TABLE account_trade RENAME TO current_trades;
            ALTER TABLE account_income_adjustment RENAME TO current_adjustments;").map_err(sql)?;
        let mut ddl=template.prepare("SELECT type,sql FROM sqlite_schema WHERE sql IS NOT NULL AND (
            tbl_name IN ('account_trade','business_trade_collection','business_trade_conversion','account_income_adjustment')
            OR name IN ('business_facts_0034_record_retain_assets','business_facts_0034_executerecord_cleanup_business_trade_collection',
                'business_facts_0034_executerecord_cleanup_business_trade_conversion')) ORDER BY rowid").map_err(sql)?;
        let mut triggers = Vec::new();
        let mut rows = ddl.query([]).map_err(sql)?;
        while let Some(row) = rows.next().map_err(sql)? {
            let statement: String = row.get(1).map_err(sql)?;
            if row.get::<_, String>(0).map_err(sql)? == "trigger" {
                triggers.push(statement);
            } else {
                c.execute_batch(&statement).map_err(sql)?;
            }
        }
        c.execute_batch(&include_str!("restore_ownership.sql").replace("TRADE_COLUMNS", COLUMNS))
            .map_err(sql)?;
        for trigger in triggers {
            c.execute_batch(&trigger).map_err(sql)?;
        }
    }
    crate::transfer_ops::ownership_hashes(c, false)
}

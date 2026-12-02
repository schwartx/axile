use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::error::AnalysisError;

use super::{invalid, sql};

fn migrate_reference(reference: &mut Value) -> bool {
    if reference["method"] != "TARGET-POS-TASK" {
        return false;
    }
    reference["method"] = json!("SINGLE-MAKER");
    let params = &mut reference["params"];
    if params.is_null() {
        *params = json!({});
    }
    if let Some(params) = params.as_object_mut() {
        params.entry("price_strategy").or_insert(json!("PASSIVE"));
        params.entry("on_missing_book").or_insert(json!("last"));
    }
    true
}

fn migrate_profile(profile: &mut Value) -> bool {
    let mut changed = profile.get_mut("algorithm").is_some_and(migrate_reference);
    if let Some(schedule) = profile
        .get_mut("algorithm_schedule")
        .and_then(Value::as_array_mut)
    {
        for period in schedule {
            changed |= period.get_mut("algorithm").is_some_and(migrate_reference);
        }
    }
    changed
}

pub(super) fn upgrade(connection: &Connection) -> Result<(), AnalysisError> {
    let mut select = connection
        .prepare("SELECT account_id,execution FROM account_settings WHERE execution LIKE '%TARGET-POS-TASK%'")
        .map_err(sql)?;
    let accounts = select
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(sql)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql)?;
    for (id, execution) in accounts {
        let mut profile: Value =
            serde_json::from_str(&execution).map_err(|error| invalid(error.to_string()))?;
        let mut changed = migrate_profile(&mut profile);
        changed |= profile
            .get_mut("empty_positions_algorithm")
            .is_some_and(migrate_reference);
        if let Some(products) = profile
            .get_mut("product_algorithms")
            .and_then(Value::as_object_mut)
        {
            for product in products.values_mut() {
                changed |= migrate_profile(product);
            }
        }
        if changed {
            // 旧期货账户未单设清仓算法时，也沿用原渠道清仓报价。
            if profile["empty_positions_algorithm"].is_null() {
                let mut clear = json!({"method":"TARGET-POS-TASK"});
                migrate_reference(&mut clear);
                profile["empty_positions_algorithm"] = clear;
            }
            connection
                .execute(
                    "UPDATE account_settings SET execution=? WHERE account_id=?",
                    params![profile.to_string(), id],
                )
                .map_err(sql)?;
        }
    }
    Ok(())
}

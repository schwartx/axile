//! Account-scoped structural checks before deriving analysis from business facts.

use rusqlite::{Connection, OptionalExtension};

pub(crate) fn validate(connection: &Connection, account: i64) -> Result<(), String> {
    validate_since(connection, account, i64::MIN)
}

pub(crate) fn validate_since(
    connection: &Connection,
    account: i64,
    after: i64,
) -> Result<(), String> {
    check(connection, account, after, i64::MIN, i64::MAX)
}
pub(crate) fn validate_window(
    connection: &Connection,
    account: i64,
    after: i64,
    until: i64,
) -> Result<(), String> {
    check(connection, account, i64::MIN, after, until)
}
fn check(
    connection: &Connection,
    account: i64,
    id: i64,
    after: i64,
    until: i64,
) -> Result<(), String> {
    let invalid = connection.query_row(
        "SELECT e.id FROM executerecord e
         WHERE e.account_id=?1 AND e.id>?2 AND e.created_at_us>?3 AND e.created_at_us<=?4 AND e.result_staged=0 AND (
             e.facts_complete IS NOT 1
             OR (e.input_id IS NOT NULL AND NOT EXISTS (
                 SELECT 1 FROM execution_input i WHERE i.id=e.input_id AND i.account_id=e.account_id))
             OR (e.result_input_id IS NOT NULL AND NOT EXISTS (
                 SELECT 1 FROM execution_input i WHERE i.id=e.result_input_id AND i.account_id=e.account_id))
             OR EXISTS (SELECT 1 FROM execution_symbol_collection c
                 WHERE c.record_id=e.id AND c.path='/symbol_results' AND c.node_kind='object'
                 AND c.member_count IS NOT (SELECT COUNT(*) FROM execution_symbol_result s WHERE s.record_id=e.id))
             OR EXISTS (SELECT 1 FROM execution_symbol_result s
                 WHERE s.record_id=e.id AND (
                     (s.tick_recorded=1 AND NOT EXISTS (SELECT 1 FROM execution_symbol_tick t
                         WHERE t.record_id=e.id AND t.path=s.path || '/first_tick'))
                     OR (s.sizing_recorded=1 AND NOT EXISTS (SELECT 1 FROM execution_symbol_sizing z
                         WHERE z.record_id=e.id AND z.path=s.path || '/sizing'))))
             OR EXISTS (SELECT 1 FROM business_trade_collection c
                 WHERE c.record_id=e.id AND c.state='array' AND c.member_count IS NOT
                     (SELECT COUNT(*) FROM business_trade t WHERE t.record_id=e.id AND t.collection_path=c.path))
         ) ORDER BY e.created_at_us,e.id LIMIT 1",
        [account,id,after,until], |row| row.get::<_, i64>(0),
    ).optional().map_err(|error| format!("SOURCE_FACTS_READ: {error}"))?;
    match invalid {
        Some(id) => Err(format!(
            "SOURCE_FACTS_INCOMPLETE: record {id}: incomplete or cross-account business facts"
        )),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_and_cross_account_inputs_are_rejected() {
        let db = crate::migrations::test_database();
        db.execute_batch(
            "INSERT INTO executerecord(id,account_id,is_success,created_at_us) VALUES(1,1,1,0)",
        )
        .unwrap();
        assert!(validate(&db, 1).is_err());
        db.execute_batch(
            "INSERT INTO account(id,name,market,trade_channel,brokerage,portfolio_id,created_at_us,updated_at_us)
             VALUES(2,'other','期货','ctp','',1,0,0)"
        ).unwrap();
        let now = "2026-10-23T09:00:00Z";
        let payload = serde_json::json!({});
        for (account, key) in [(1, "local"), (2, "foreign")] {
            crate::business_facts_ops::persist_input(&db, account, None, key, &payload, now, None)
                .unwrap();
        }
        let bind = "UPDATE executerecord SET facts_complete=1,input_id=?1";
        let error = db.execute(bind, ["foreign"]).unwrap_err();
        assert!(error.to_string().contains("Execution input owner mismatch"));
        db.execute(bind, ["local"]).unwrap();
        validate(&db, 1).unwrap();
    }
}

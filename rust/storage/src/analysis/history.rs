//! A batch owns only the prefix it read. A later append stays queued.
use super::*;
use crate::performance::incremental::Batch;
use rusqlite::OptionalExtension;

pub(super) fn scratch() -> Result<Connection, AnalysisError> {
    let c = Connection::open_in_memory().map_err(sql)?;
    c.execute_batch("PRAGMA foreign_keys=OFF").map_err(sql)?;
    c.execute_batch(include_str!("schema.sql")).map_err(sql)?;
    c.execute_batch(include_str!("history.sql")).map_err(sql)?;
    Ok(c)
}

fn append_only(c: &Connection, batch: &Batch) -> Result<bool, AnalysisError> {
    let s = &batch.state;
    let Some(end) = s.last_time else {
        return Ok(false);
    };
    c.query_row("SELECT dirty_record IS NOT NULL AND dirty_record>?2
        AND NOT EXISTS(SELECT 1 FROM executerecord WHERE account_id=?1 AND id>=dirty_record AND created_at_us<=?3)
        AND EXISTS(SELECT 1 FROM executerecord WHERE account_id=?1 AND id=dirty_record AND created_at_us>?3)
        AND NOT EXISTS(SELECT 1 FROM account_asset_snapshot
            WHERE account_id=?1 AND id>?4 AND source='manual' AND created_at_us<=?3)
        FROM account_analysis WHERE account_id=?1",
        params![s.account_id,s.max_id,end,batch.snapshot_id],|r|r.get(0)).map_err(sql)
}

pub(super) fn save_flows(
    source: &Connection,
    stage: &Connection,
    account: i64,
) -> Result<(), AnalysisError> {
    let flows = serde_json::to_string(&crate::cash_flows::load(source, account)?)
        .map_err(|e| failure("ANALYSIS_STATE", e.to_string()))?;
    let pending: i64 = source
        .query_row(
            "SELECT count(*) FROM account_cash_flow WHERE account_id=?1 AND status='pending'",
            [account],
            |r| r.get(0),
        )
        .map_err(sql)?;
    stage
        .execute(
            "INSERT INTO analysis_flows VALUES(?,?,?)",
            params![account, pending, flows],
        )
        .map_err(sql)?;
    Ok(())
}

pub(super) fn publish(
    writer: &Connection,
    stage: &Connection,
    batch: &Batch,
    claimed: i64,
    token: &str,
) -> Result<Value, AnalysisError> {
    let s = &batch.state;
    let id = s.account_id;
    let version = s.version;
    let current: Option<i64> = writer
        .query_row(
            "SELECT source_version FROM account_analysis
        WHERE account_id=?1 AND running_version=?2 AND running_token=?3",
            params![id, claimed, token],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql)?;
    if current.is_none() || (current != Some(version) && !append_only(writer, batch)?) {
        return Ok(json!({"updated":false,"version":version,"account_id":id}));
    }
    if batch.rebuild {
        // Older development builds of 0047 did not have the multiplier cache.
        writer
            .execute_batch(include_str!("history.sql"))
            .map_err(sql)?;
    }
    for table in TABLES.into_iter().chain([
        "analysis_observation",
        "analysis_flows",
        "analysis_multiplier",
    ]) {
        if batch.rebuild
            || matches!(
                table,
                "analysis_replay_position" | "analysis_contribution_state"
            )
        {
            writer
                .execute(&format!("DELETE FROM {table} WHERE account_id=?1"), [id])
                .map_err(sql)?;
        }
        // Bind SQLite values directly and prepare once per table while holding the write lock.
        let mut select = stage
            .prepare(&format!("SELECT * FROM {table}"))
            .map_err(sql)?;
        let columns = select
            .column_names()
            .iter()
            .map(|name| format!("\"{name}\""))
            .collect::<Vec<_>>()
            .join(",");
        let n = select.column_count();
        let placeholders = vec!["?"; n].join(",");
        let mut insert = writer
            .prepare(&format!(
                "INSERT OR REPLACE INTO {table} ({columns}) VALUES ({placeholders})"
            ))
            .map_err(sql)?;
        let mut data = select.query([]).map_err(sql)?;
        while let Some(row) = data.next().map_err(sql)? {
            let values = (0..n)
                .map(|i| row.get::<_, SqlValue>(i))
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(sql)?;
            insert
                .execute(rusqlite::params_from_iter(values))
                .map_err(sql)?;
        }
    }
    // Reserve a distinct public version for every committed prefix. Do not
    // erase any dirty_record written after pin_claim separated the two sets.
    writer.execute("UPDATE account_analysis SET requested=(source_version!=?2 OR ?3),
        source_version=source_version+(source_version=?2 AND ?3), running_version=NULL,
        running_token=NULL,claimed_dirty=NULL,dirty_record=CASE WHEN source_version!=?2 THEN dirty_record END,failures=0,retry_at_us=0,error=NULL WHERE account_id=?1",
        params![id,version,batch.more]).map_err(sql)?;
    Ok(
        json!({"updated":true,"version":version,"account_id":id,"processed_observations":batch.processed,
        "more":batch.more||current!=Some(version),"through":s.last_time}),
    )
}

#[test]
fn publish_accepts_later_append_but_rejects_historical_change() {
    let insert = "INSERT INTO executerecord(account_id,is_success,created_at_us,facts_complete)";
    let append = format!("{insert} VALUES(1,1,1767312000000003,1)");
    let edit = "UPDATE executerecord SET is_success=0 WHERE id=1";
    let manual = "INSERT INTO account_asset_snapshot(account_id,source,created_at_us)";
    let mixed = format!("{append}; {manual} VALUES(1,'manual',1767312000000000)");
    for (change, allowed) in [(&append[..], true), (edit, false), (&mixed, false)] {
        let db = crate::migrations::test_database();
        db.execute_batch(&format!(
            "INSERT INTO account_analysis(account_id,source_version,running_version,running_token)
             VALUES(1,1,1,'a'); {insert} VALUES(1,1,1767312000000001,1);"
        ))
        .unwrap();
        let observed = pin_claim(&db, &db, 1, 1, "a").unwrap().unwrap();
        let stage = scratch().unwrap();
        let batch = crate::performance::incremental::compute(&db, &stage, 1, observed, 1).unwrap();
        assert_eq!(batch.processed, 1);
        db.execute_batch(change).unwrap();
        let result = publish(&db, &stage, &batch, 1, "a").unwrap();
        assert_eq!(result["updated"], allowed);
        assert_eq!(result["more"] == true, allowed);
    }
}

#[test]
fn settlement_changes_window_equity_only_at_cutoff() -> Result<(), Box<dyn std::error::Error>> {
    let db = crate::migrations::test_database();
    let day = 86_400_000_000_i64;
    let cutoff = crate::time_us::parse("2026-01-03T15:15:00+08:00")?;
    db.execute_batch(&format!(
        "INSERT INTO executerecord(account_id,is_success,created_at_us,facts_complete)
         VALUES(1,1,{cutoff}-26100000000,1);
         INSERT INTO account_settlement_equity VALUES(1,'2026-01-03',{cutoff},150000)"
    ))?;
    let stage = scratch()?;
    let mut s = crate::performance::incremental::compute(&db, &stage, 1, 1, 1)?.state;
    stage.execute_batch(
        "UPDATE analysis_observation SET asset=100002,executable=110000,target=120000 WHERE record_id=1"
    )?;
    assert_eq!(s.baseline_time, Some(cutoff));
    s.baseline_time = Some(cutoff - day);
    for (days, delta, expected) in [(30, -1, 100002.), (30, 0, 150000.), (90, 1, 150000.)] {
        s.last_time = Some(cutoff + days * day + delta);
        let result = super::window::project(&stage, s.clone(), &days.to_string())?;
        assert_eq!(result.baseline_asset, Some(expected));
        assert_eq!(result.anchor, Some([Some(110000.), Some(120000.)]));
    }
    Ok(())
}

#[test]
fn fee_trial_rebases_each_ledger_at_its_own_opening() {
    let mut s = State::default();
    s.initial_equity = Some(100000.);
    super::window::set_anchor(&mut s, 0, Some(100000.), Some(80000.));
    let mut points = [json!({"portfolio_return":0.5,"target_portfolio_return":0.0})];
    super::window::rebase(&s, &mut points);
    assert_eq!(points[0]["portfolio_return"], 0.5);
    assert_eq!(points[0]["target_portfolio_return"], 0.25);
}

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

// One replaceable checkpoint per batch-ending day. Only the open day's rows
// and current holdings are needed to continue, never raw execution documents.
const SEED: [&str; 4] = [
    "analysis_state",
    "analysis_replay_position",
    "analysis_contribution_state",
    "analysis_day",
];

pub(crate) fn restore(
    c: &Connection,
    id: i64,
    before: i64,
    dirty: Option<i64>,
) -> Result<Option<Connection>, AnalysisError> {
    let payload: Option<String> = c
        .query_row(
            "SELECT payload FROM analysis_checkpoint WHERE account_id=?1 AND through_us<?2
         AND max_id<?3 ORDER BY through_us DESC LIMIT 1",
            params![id, before, dirty.unwrap_or(i64::MAX)],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql)?;
    let Some(payload) = payload else {
        return Ok(None);
    };
    let seed: Vec<Vec<Value>> =
        serde_json::from_str(&payload).map_err(|e| failure("ANALYSIS_STATE", e.to_string()))?;
    let db = scratch()?;
    for (table, data) in SEED.iter().zip(seed) {
        for row in data {
            put(&db, table, &row)?;
        }
    }
    Ok(Some(db))
}

fn checkpoint(stage: &Connection, s: &State) -> Result<(), AnalysisError> {
    let (Some(day), Some(time)) = (&s.current_day, s.last_time) else {
        return Ok(());
    };
    let mut seed = Vec::new();
    for table in SEED {
        let data = if table == "analysis_day" {
            rows(stage, "SELECT * FROM analysis_day WHERE day=?1", &[day])?
        } else {
            rows(stage, &format!("SELECT * FROM {table}"), &[])?
        };
        seed.push(data);
    }
    let payload =
        serde_json::to_string(&seed).map_err(|e| failure("ANALYSIS_STATE", e.to_string()))?;
    stage
        .execute(
            "INSERT INTO analysis_checkpoint VALUES(?,?,?,?,?)",
            params![s.account_id, time, s.max_id, day, payload],
        )
        .map_err(sql)?;
    Ok(())
}

fn truncate(c: &Connection, id: i64, time: i64) -> Result<(), AnalysisError> {
    if time == i64::MIN {
        for table in TABLES {
            c.execute(&format!("DELETE FROM {table} WHERE account_id=?1"), [id])
                .map_err(sql)?;
        }
    } else {
        let day = crate::time_us::local_datetime(time)
            .map_err(|e| failure("ANALYSIS_TIME", e))?
            .date()
            .to_string();
        for table in ["analysis_day", "analysis_contribution_day"] {
            c.execute(
                &format!("DELETE FROM {table} WHERE account_id=?1 AND day>?2"),
                params![id, day],
            )
            .map_err(sql)?;
        }
    }
    c.execute(
        "DELETE FROM analysis_checkpoint WHERE account_id=?1 AND through_us>?2",
        [id, time],
    )
    .map_err(sql)?;
    c.execute(
        "DELETE FROM analysis_observation WHERE account_id=?1 AND observed_at_us>?2",
        [id, time],
    )
    .map_err(sql)?;
    Ok(())
}

fn append_only(c: &Connection, s: &State) -> Result<bool, AnalysisError> {
    let Some(end) = s.last_time else {
        return Ok(false);
    };
    c.query_row("SELECT dirty_record IS NOT NULL AND dirty_record>?2
        AND NOT EXISTS(SELECT 1 FROM executerecord WHERE account_id=?1 AND id>=dirty_record AND created_at_us<=?3)
        AND EXISTS(SELECT 1 FROM executerecord WHERE account_id=?1 AND id=dirty_record AND created_at_us>?3)
        FROM account_analysis WHERE account_id=?1",
        params![s.account_id,s.max_id,end],|r|r.get(0)).map_err(sql)
}

pub(super) fn prepare(
    source: &Connection,
    stage: &Connection,
    batch: &Batch,
) -> Result<(), AnalysisError> {
    let account = batch.state.account_id;
    if batch.more && batch.rewind.is_some() {
        super::read::retain_curves(source, stage, account)?;
    }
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
    checkpoint(stage, &batch.state)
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
    if current.is_none() || (current != Some(version) && !append_only(writer, s)?) {
        return Ok(json!({"updated":false,"version":version,"account_id":id}));
    }
    if !batch.more {
        writer
            .execute("DELETE FROM analysis_previous WHERE account_id=?1", [id])
            .map_err(sql)?;
    }
    if let Some(time) = batch.rewind {
        truncate(writer, id, time)?;
    }
    for table in ["analysis_replay_position", "analysis_contribution_state"] {
        writer
            .execute(&format!("DELETE FROM {table} WHERE account_id=?1"), [id])
            .map_err(sql)?;
    }
    for table in TABLES.into_iter().chain([
        "analysis_observation",
        "analysis_checkpoint",
        "analysis_flows",
        "analysis_previous",
    ]) {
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
    let append = "INSERT INTO executerecord(account_id,is_success,created_at_us,facts_complete)
                  VALUES(1,1,1767312000000003,1)";
    let edit = "UPDATE executerecord SET is_success=0 WHERE id=1";
    for (change, allowed) in [(append, true), (edit, false)] {
        let db = crate::migrations::test_database();
        let claim = 1;
        db.execute_batch(
            "INSERT INTO account_analysis(account_id,source_version,running_version,running_token)
             VALUES(1,1,1,'a');
             INSERT INTO executerecord(account_id,is_success,created_at_us,facts_complete)
             VALUES(1,1,1767312000000001,1);",
        )
        .unwrap();
        let observed = pin_claim(&db, &db, 1, claim, "a").unwrap().unwrap();
        let stage = scratch().unwrap();
        let batch = crate::performance::incremental::compute(&db, &stage, 1, observed, 1).unwrap();
        assert_eq!(batch.processed, 1);
        db.execute(change, []).unwrap();
        let result = publish(&db, &stage, &batch, claim, "a").unwrap();
        assert_eq!(result["updated"], allowed);
        assert_eq!(result["more"] == true, allowed);
    }
}

#[test]
fn settlement_changes_window_equity_only_at_cutoff() -> Result<(), Box<dyn std::error::Error>> {
    let db = crate::migrations::test_database();
    let day = 86_400_000_000_i64;
    let cutoff = crate::time_us::parse("2026-01-03T15:15:00+08:00")?;
    db.execute(
        "INSERT INTO executerecord(account_id,is_success,created_at_us,facts_complete)
        VALUES(1,1,?1,1)",
        [cutoff - 26_100_000_000],
    )?;
    db.execute(
        "INSERT INTO account_settlement_equity VALUES(1,'2026-01-03',?1,150000)",
        [cutoff],
    )?;
    let stage = scratch()?;
    let mut s = crate::performance::incremental::compute(&db, &stage, 1, 1, 1)?.state;
    stage.execute_batch(
        "UPDATE analysis_observation SET asset=100002,executable=110000,target=120000
         WHERE record_id=1",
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

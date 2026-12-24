//! Only the last positive sizing per account and exact path survives publication.
//! Within a batch, retain changes so duplicate fills can use the original execution time.
use rusqlite::{params, Connection, Row};
use std::collections::BTreeMap;

type Key = (i64, i64);
type Changes = BTreeMap<String, Vec<(Key, f64)>>;

pub(super) struct Multipliers<'a> {
    db: &'a Connection,
    account: i64,
    after: i64,
    batch: Changes,
    earlier: Option<Changes>,
    window: bool,
}

fn changes(db: &Connection, account: i64, after: i64, until: i64) -> rusqlite::Result<Changes> {
    // Include sizing decisions without trades. An execution at the same timestamp
    // is earlier only when its id is lower.
    let mut stmt = db.prepare(
        "SELECT z.path,r.created_at_us,r.id,z.unit_multiplier
        FROM executerecord r CROSS JOIN execution_symbol_sizing z ON z.record_id=r.id
        WHERE r.account_id=?1 AND r.result_staged=0 AND r.created_at_us>?2
          AND r.created_at_us<=?3 AND z.unit_multiplier>0
        ORDER BY r.created_at_us,r.id",
    )?;
    let mut rows = stmt.query(params![account, after, until])?;
    let mut map = Changes::new();
    while let Some(row) = rows.next()? {
        let values = map.entry(row.get(0)?).or_default();
        let value: f64 = row.get(3)?;
        if values.last().is_none_or(|v| v.1 != value) {
            values.push(((row.get(1)?, row.get(2)?), value));
        }
    }
    Ok(map)
}

impl<'a> Multipliers<'a> {
    pub(super) fn load(
        db: &'a Connection,
        account: i64,
        after: Option<i64>,
        until: i64,
        window: bool,
    ) -> rusqlite::Result<Self> {
        let start = after.unwrap_or(i64::MIN);
        let mut batch = changes(db, account, start, until)?;
        if after.is_some() && !window {
            let mut stmt =
                db.prepare("SELECT path,multiplier FROM analysis_multiplier WHERE account_id=?1")?;
            let mut rows = stmt.query([account])?;
            while let Some(row) = rows.next()? {
                batch
                    .entry(row.get(0)?)
                    .or_default()
                    .insert(0, ((start, i64::MIN), row.get(1)?));
            }
        }
        Ok(Self {
            db,
            account,
            after: start,
            batch,
            earlier: None,
            window,
        })
    }

    pub(super) fn resolve(&mut self, row: &Row<'_>) -> rusqlite::Result<Option<f64>> {
        if let Some(value) = row.get(5)? {
            return Ok(Some(value));
        }
        let key = (row.get::<_, i64>(0)?, row.get::<_, i64>(14)?);
        let path: String = row.get(17)?;
        let lookup = |map: &Changes| {
            let values = map.get(&path)?;
            let n = values.partition_point(|v| v.0 < key);
            values[..n].last().map(|v| v.1)
        };
        if key.0 > self.after {
            let value = lookup(&self.batch);
            if !self.window || value.is_some() {
                return Ok(value);
            }
        }
        // An older duplicate or a window opening may predate the checkpoint.
        // Read the prefix at most once, and only if the fill needs a fallback.
        if let Some(earlier) = &self.earlier {
            return Ok(lookup(earlier));
        }
        let earlier = changes(self.db, self.account, i64::MIN, self.after)?;
        let value = lookup(&earlier);
        self.earlier = Some(earlier);
        Ok(value)
    }

    pub(super) fn save(&self, stage: &Connection) -> rusqlite::Result<()> {
        let mut stmt = stage.prepare("INSERT INTO analysis_multiplier VALUES(?1,?2,?3)")?;
        for (path, values) in &self.batch {
            if let Some((key, value)) = values.last() {
                if key.0 > self.after {
                    stmt.execute(params![self.account, path, value])?;
                }
            }
        }
        Ok(())
    }
}

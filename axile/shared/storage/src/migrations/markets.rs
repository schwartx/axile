//! 0054 账户和组合统一保存市场 ID。历史执行事实与审计记录保留原值。
use super::{invalid, sql, AnalysisError, Connection, Value};
use crate::transfer_ops::migration_hashes;

const TABLES: &[(&str, &str)] = &[("account", "id"), ("portfolio", "id")];

pub(super) fn migrate(db: &Connection, up: bool, labels: &Value) -> Result<(), AnalysisError> {
    convert(db, up, labels, true)?;
    calendar(db, up)
}

// 已跨过 0054 的库可能是在未提供发行版映射时升级的。只补确知的旧名称。
pub(super) fn repair(db: &Connection, labels: &Value) -> Result<(), AnalysisError> {
    let Some(names) = labels.as_object() else {
        return Ok(());
    };
    for label in names.values() {
        let label = label.as_str().ok_or_else(|| invalid("无效的市场名称"))?;
        let found: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM account WHERE market=?1 UNION ALL SELECT 1 FROM portfolio WHERE market=?1)",
            [label], |r| r.get(0)).map_err(sql)?;
        if found {
            return convert(db, true, labels, false);
        }
    }
    Ok(())
}

fn convert(db: &Connection, up: bool, labels: &Value, public: bool) -> Result<(), AnalysisError> {
    migration_hashes(db, true, TABLES)?;
    for (table, _) in TABLES {
        let update = |old: &str, new: &str| {
            db.execute(
                &format!("UPDATE {table} SET market=?2 WHERE market=?1"),
                [old, new],
            )
            .map_err(sql)
        };
        if public {
            // 旧版向导写入名称，部分调用方保存的是当时的市场代码。
            for (code, label, id) in [("ctp", "期货", "cn_futures"), ("ashare", "A股", "cn_stock")]
            {
                if up {
                    update(code, id)?;
                    update(label, id)?;
                } else {
                    update(id, label)?;
                }
            }
        }
        if let Some(extra) = labels.as_object() {
            for (id, label) in extra {
                let label = label.as_str().ok_or_else(|| invalid("无效的市场名称"))?;
                if up {
                    update(label, id)?;
                } else {
                    update(id, label)?;
                }
            }
        }
    }
    migration_hashes(db, false, TABLES)
}

fn calendar(db: &Connection, up: bool) -> Result<(), AnalysisError> {
    if up {
        db.execute_batch("DROP TABLE analysis_calendar_day")
            .map_err(sql)
    } else {
        db.execute_batch(
            "CREATE TABLE analysis_calendar_day(broker_type TEXT NOT NULL,day TEXT NOT NULL,
            status TEXT NOT NULL,calendar_id TEXT,label TEXT,PRIMARY KEY(broker_type,day));
            UPDATE account_analysis SET requested=1;",
        )
        .map_err(sql)
    }
}

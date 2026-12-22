//! 0054 账户和组合统一保存市场 ID。历史执行事实与审计记录保留原值。
use super::{invalid, sql, AnalysisError, Connection, Value};
use crate::transfer_ops::migration_hashes;

const TABLES: &[(&str, &str)] = &[("account", "id"), ("portfolio", "id")];

pub(super) fn migrate(db: &Connection, up: bool, labels: &Value) -> Result<(), AnalysisError> {
    migration_hashes(db, true, TABLES)?;
    for (table, _) in TABLES {
        let update = |old: &str, new: &str| {
            db.execute(
                &format!("UPDATE {table} SET market=?2 WHERE market=?1"),
                [old, new],
            )
            .map_err(sql)
        };
        // 旧版向导写入名称，部分调用方保存的是当时的市场代码。
        for (code, label, id) in [("ctp", "期货", "cn_futures"), ("ashare", "A股", "cn_stock")] {
            if up {
                update(code, id)?;
                update(label, id)?;
            } else {
                update(id, label)?;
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
    migration_hashes(db, false, TABLES)?;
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

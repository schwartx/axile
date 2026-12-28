//! 0053 统一交易接口字段。0034 的回填与还原也复用当前执行事实编解码器。
use super::{sql, AnalysisError, Connection};

// 旧库在迁移预检、回退和私有错误修复期间仍需按原列名读写。
pub(crate) fn column(
    db: &Connection,
    table: &str,
    legacy: &'static str,
) -> rusqlite::Result<&'static str> {
    let current: bool = db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name='broker_type')",
        )?
        .query_row([table], |row| row.get(0))?;
    Ok(if current { "broker_type" } else { legacy })
}

fn rename(db: &Connection, table: &str, old: &str, up: bool) -> Result<(), AnalysisError> {
    let (from, to) = if up {
        (old, "broker_type")
    } else {
        ("broker_type", old)
    };
    db.execute_batch(&format!("ALTER TABLE {table} RENAME COLUMN {from} TO {to}"))
        .map_err(sql)
}

pub(super) fn execution_columns(db: &Connection, up: bool) -> Result<(), AnalysisError> {
    for table in ["execution_input", "executerecord"] {
        rename(db, table, "channel_type", up)?;
    }
    Ok(())
}

pub(super) fn migrate(db: &Connection, up: bool) -> Result<(), AnalysisError> {
    let tables = &[
        ("account_settings", "account_id"),
        ("account_change", "id"),
        ("account_cash_flow", "id"),
        ("account_cash_flow_revision", "id"),
    ];
    crate::transfer_ops::migration_hashes(db, true, tables)?;
    execution_columns(db, up)?;
    for table in ["account", "analysis_state"] {
        rename(db, table, "trade_channel", up)?;
    }
    for table in [
        "analysis_calendar_day",
        "account_control_event",
        "execution_event",
        "schedule_skip",
        "execution_receipt",
    ] {
        rename(db, table, "channel", up)?;
    }
    let pair = |old, new| if up { (old, new) } else { (new, old) };
    let (old, new) = pair("channel", "broker");
    let (key, value) = pair("channel", "broker_type");
    let (field, next_field) = pair("trade_channel", "broker_type");
    let (options, next_options) = pair("channel_options", "broker_options");
    db.execute_batch(&format!("
        UPDATE account_settings SET schedule=json_remove(json_set(schedule,'$.{next_options}',json_extract(schedule,'$.{options}')),'$.{options}')
        WHERE json_type(schedule,'$.{options}') IS NOT NULL;
        UPDATE account_settings SET connection=json_remove(json_set(connection,'$.quote_source.{value}',json_extract(connection,'$.quote_source.{key}')),'$.quote_source.{key}')
        WHERE json_type(connection,'$.quote_source.{key}') IS NOT NULL;
        UPDATE account_settings SET connection=json_set(connection,'$.quote_source.kind','{new}') WHERE json_extract(connection,'$.quote_source.kind')='{old}';
        UPDATE account_change SET field='{next_field}' WHERE field='{field}';
        UPDATE account_change SET field='{next_options}' || substr(field,length('{options}')+1) WHERE field='{options}' OR field GLOB '{options}.*';
    ")).map_err(sql)?;
    // 来源枚举有 CHECK 约束，同时迁移引用流水的修订记录。
    let schema = include_str!("cash_flows.sql").replace("'channel'", &format!("'{new}'"));
    db.execute_batch(&format!("
        DROP INDEX ix_account_cash_flow_time;
        ALTER TABLE account_cash_flow_revision RENAME TO old_revision;
        ALTER TABLE account_cash_flow RENAME TO old_flow;
        {schema}
        INSERT INTO account_cash_flow SELECT id,account_id,direction,amount,occurred_at_us,
          CASE source WHEN '{old}' THEN '{new}' ELSE source END,external_id,status,note,revision,created_at_us,updated_at_us FROM old_flow;
        INSERT INTO account_cash_flow_revision SELECT id,cash_flow_id,
          CASE WHEN json_extract(before_json,'$.source')='{old}' THEN json_set(before_json,'$.source','{new}') ELSE before_json END,changed_at_us FROM old_revision;
        DROP TABLE old_revision;
        DROP TABLE old_flow;
    ")).map_err(sql)?;
    crate::transfer_ops::migration_hashes(db, false, tables)
}

//! 只兼容已发布的建库和迁移差异。无法验证原始接收行时保留冲突。
use serde_json::Value;
use sha2::{Digest, Sha256};

pub(super) fn same_schema(table: &str, left: &str, right: &str) -> bool {
    left == right || normalized(table, left) == normalized(table, right)
}

fn normalized(table: &str, ddl: &str) -> String {
    // 0033 的生成器在逗号后保留行尾空格。拒绝改写跨行字面值或注释。
    if ddl.contains('`')
        || ddl.contains('[')
        || ddl.contains("--")
        || ddl.contains("/*")
        || ddl.lines().any(|line| {
            ['\'', '"']
                .iter()
                .any(|&q| line.matches(q).count() % 2 != 0)
        })
    {
        return ddl.to_owned();
    }
    let sql = ddl.replace(", \n", ",\n");
    match table {
        "executerecord" => sql.replace(
            ", \"result_staged\" INTEGER NOT NULL DEFAULT 0,",
            ", result_staged INTEGER NOT NULL DEFAULT 0,",
        ),
        "account_settings" | "alembic_version" => sql
            .replace(
                "CREATE TABLE \"alembic_version\"",
                "CREATE TABLE alembic_version",
            )
            .replace(
                "CONSTRAINT \"alembic_version_pkc\"",
                "CONSTRAINT alembic_version_pkc",
            )
            .replace("(\n\t", "(")
            .replace(",\n\t", ", ")
            .replace("\n)", ")"),
        "account_notification_state" => {
            const PREFIX: &str =
                "CREATE TABLE \"account_notification_state\" (\n\taccount_id INTEGER NOT NULL,\n\t";
            const SUFFIX: &str = ",\n\tPRIMARY KEY (account_id),\n\tFOREIGN KEY(account_id) REFERENCES account (id) ON DELETE CASCADE\n)";
            if let Some(columns) = sql
                .strip_prefix(PREFIX)
                .and_then(|body| body.strip_suffix(SUFFIX))
            {
                format!("CREATE TABLE \"account_notification_state\"(account_id INTEGER NOT NULL PRIMARY KEY REFERENCES account(id) ON DELETE CASCADE,{})", columns.replace(",\n\t", ","))
            } else {
                sql
            }
        }
        _ => sql,
    }
}

// 只尝试已发布变换的逆像。必须用整行（含全部未改动列）重现原摘要。
// 未保存的格式、重复键、无法核实的新增列一律不推断。
pub(super) fn verified_previous(table: &str, current: &str, expected: &str) -> bool {
    let Ok(mut row) = serde_json::from_str::<Vec<Value>>(current) else {
        return false;
    };
    let matches = |values: &[Value]| {
        serde_json::to_vec(values).is_ok_and(|v| format!("{:x}", Sha256::digest(v)) == expected)
    };
    match (table, row.len()) {
        ("account_trade", 19) => {
            let pnl = row.pop().unwrap();
            let extra = row[16]
                .as_str()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(Value::Null);
            if (!pnl.is_null() && !pnl.is_number())
                || pnl.as_f64() != crate::migrations::realized_pnl(&extra)
            {
                return false;
            }
        }
        ("account_income_adjustment", 12) if row[11].is_null() => {
            row.pop();
        }
        ("account_cash_flow", 12) if row[5] == "broker" => row[5] = "channel".into(),
        ("account_cash_flow_revision", 4) => {
            let Some(mut before) = object(&row[2]) else {
                return false;
            };
            if before["source"] != "broker" {
                return false;
            }
            before["source"] = "channel".into();
            row[2] = before.to_string().into();
        }
        ("account_change", 7) => {
            let Some(field) = row[3].as_str() else {
                return false;
            };
            row[3] = match field {
                "broker_type" => "trade_channel".into(),
                "broker_options" => "channel_options".into(),
                name if name.starts_with("broker_options.") => name
                    .replacen("broker_options.", "channel_options.", 1)
                    .into(),
                _ => return false,
            };
        }
        ("account_settings", 6) => {
            if let Some(mut conn) = object(&row[1]) {
                if let Some(quote) = conn.get_mut("quote_source") {
                    let changed = rename(quote, "broker_type", "channel");
                    let kind = quote["kind"] == "broker";
                    if kind {
                        quote["kind"] = "channel".into();
                    }
                    if changed || kind {
                        row[1] = conn.to_string().into();
                    }
                }
            }
            if let Some(mut schedule) = object(&row[3]) {
                if rename(&mut schedule, "broker_options", "channel_options") {
                    row[3] = schedule.to_string().into();
                    if matches(&row) {
                        return true;
                    }
                    // 旧接收端在原调度配置末尾补入暂停开关。
                    if schedule["is_started"] == false {
                        schedule.as_object_mut().unwrap().shift_remove("is_started");
                        schedule["is_started"] = false.into();
                        row[3] = schedule.to_string().into();
                    }
                }
            }
        }
        _ => return false,
    }
    matches(&row)
}

fn object(field: &Value) -> Option<Value> {
    let value: Value = serde_json::from_str(field.as_str()?).ok()?;
    (value.is_object() && value.to_string() == field.as_str()?).then_some(value)
}

fn rename(value: &mut Value, from: &str, to: &str) -> bool {
    let Some(fields) = value.as_object_mut() else {
        return false;
    };
    if fields.contains_key(to) {
        return false;
    }
    let Some(v) = fields.shift_remove(from) else {
        return false;
    };
    fields.insert(to.to_owned(), v);
    true
}

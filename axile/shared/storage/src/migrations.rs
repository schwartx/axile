//! 公共和发行版私有迁移共用一个 SQLite 事务。

use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use serde_json::{json, Value};

use crate::error::AnalysisError;
use crate::transfer_ops::migration_hashes;

mod account_trades;
mod archival;
pub(crate) mod brokers;
mod ctp_multiplier;
mod error_patch;
mod execution_views;
pub(crate) mod legacy_result;
mod markets;
mod private;
mod quantity_targets;
mod single_maker;
mod structured;

pub const PUBLIC_HEAD: &str = "0063";
pub const PRIVATE_HEAD: &str = "axon_0001";

const PUBLIC_VERSION_TABLE: &str = "alembic_version";
const PRIVATE_VERSION_TABLE: &str = "axon_alembic_version";
const PRIVATE_BACKUP_TABLE: &str = "axon_0001_error_backup";
const BASELINE_REVISION: u32 = 33;
const STRUCTURED_REVISION: u32 = 34;
const QUANTITY_REVISION: u32 = 35;
const ARCHIVAL_REVISION: u32 = 36;
const CASH_FLOW_REVISION: u32 = 37;
const MULTIPLIER_REVISION: u32 = 38;
const QUOTE_REVISION: u32 = 39;
const ASSET_REVISION: u32 = 40;
const FEE_REVISION: u32 = 41;
const EXTERNAL_REVISION: u32 = 42;
const SETTLEMENT_REVISION: u32 = 43;
const EQUITY_REVISION: u32 = 44;
const CTP_STATEMENT_REVISION: u32 = 45;
const INCOME_REVISION: u32 = 46;
const CONTROL_REVISION: u32 = 47;
const RECOVERY_REVISION: u32 = 48;
const RECEIPT_REVISION: u32 = 49;
const CHANGE_REVISION: u32 = 50;
const TRADE_REVISION: u32 = 51;
const OWNERSHIP_REVISION: u32 = 52;
const BROKER_REVISION: u32 = 53;
const MARKET_REVISION: u32 = 54;
const REALIZED_REVISION: u32 = 55;
const RATE_SOURCE_REVISION: u32 = 56;
const ANALYSIS_SAMPLE_REVISION: u32 = 57;
const CASH_INDEX_REVISION: u32 = 58;
const GROUP_SNAPSHOT_REVISION: u32 = 61;
const ALLOCATION_REVISION: u32 = 62;
const PUBLIC_HEAD_NUMBER: u32 = 63;
const TRADE_ROWS: &[(&str, &str)] = &[("account_trade", "account_id,trade_key")];
const INCOME_ROWS: &[(&str, &str)] = &[("account_income_adjustment", "account_id,external_id")];

fn invalid(message: impl Into<String>) -> AnalysisError {
    AnalysisError::new("MIGRATION_VALUE", message)
}

fn sql(error: rusqlite::Error) -> AnalysisError {
    AnalysisError::new("MIGRATION_SQL", error.to_string())
}

#[derive(Clone, Copy, Debug, Default)]
struct State {
    public: u32,
    private: bool,
}

struct Policy<'a> {
    codes: Option<&'a Value>,
    market_labels: &'a Value,
}

#[derive(Clone, Copy)]
struct Targets {
    public: u32,
    private: Option<bool>,
}

impl<'a> Policy<'a> {
    fn parse(request: &'a Value) -> Result<Self, AnalysisError> {
        if !request.is_object() && !request.is_null() {
            return Err(invalid("migration request must be an object"));
        }
        let Some(profile) = request
            .get("private_rules")
            .filter(|value| !value.is_null())
        else {
            return Ok(Self {
                codes: None,
                market_labels: &Value::Null,
            });
        };
        for (field, expected) in [
            ("revision", PRIVATE_HEAD),
            ("version_table", PRIVATE_VERSION_TABLE),
            ("backup_table", PRIVATE_BACKUP_TABLE),
            ("dependency", "0013"),
        ] {
            if profile.get(field).and_then(Value::as_str) != Some(expected) {
                return Err(invalid(format!("unsupported private migration {field}")));
            }
        }
        let codes = profile
            .get("codes")
            .filter(|value| value.is_object())
            .ok_or_else(|| invalid("private migration codes must be an object"))?;
        for mappings in codes.as_object().expect("checked object").values() {
            let mappings = mappings
                .as_object()
                .ok_or_else(|| invalid("private migration broker codes must be an object"))?;
            if mappings.values().any(|message| !message.is_string()) {
                return Err(invalid("private migration messages must be strings"));
            }
        }
        Ok(Self {
            codes: Some(codes),
            market_labels: &profile["market_labels"],
        })
    }

    fn targets(&self, request: &Value, explicit: bool) -> Result<Targets, AnalysisError> {
        let public = target_string(request, "public", explicit)?;
        let public = match public {
            "head" => PUBLIC_HEAD_NUMBER,

            revision => revision_number(revision)
                .filter(|n| {
                    matches!(
                        *n,
                        BASELINE_REVISION
                            | STRUCTURED_REVISION
                            | QUANTITY_REVISION
                            | ARCHIVAL_REVISION
                            | CASH_FLOW_REVISION
                            | MULTIPLIER_REVISION
                            | QUOTE_REVISION
                            | ASSET_REVISION
                            | FEE_REVISION
                            | EXTERNAL_REVISION
                            | SETTLEMENT_REVISION
                            | EQUITY_REVISION
                            | CTP_STATEMENT_REVISION
                            | INCOME_REVISION
                            | CONTROL_REVISION
                            | RECOVERY_REVISION
                            | RECEIPT_REVISION
                            | CHANGE_REVISION
                            | TRADE_REVISION
                            | OWNERSHIP_REVISION
                            | BROKER_REVISION
                            | MARKET_REVISION
                            | REALIZED_REVISION
                            | RATE_SOURCE_REVISION
                            | ANALYSIS_SAMPLE_REVISION
                            | CASH_INDEX_REVISION
                            | PUBLIC_HEAD_NUMBER
                    )
                })
                .ok_or_else(|| self.target_error())?,
        };
        let private = if self.codes.is_some() {
            Some(match target_string(request, "private", explicit)? {
                "head" | PRIVATE_HEAD => true,
                "base" => false,
                _ => return Err(self.target_error()),
            })
        } else {
            if request.get("private").is_some_and(|value| !value.is_null()) {
                return Err(invalid("private migration targets require private_rules"));
            }
            None
        };
        Ok(Targets { public, private })
    }

    fn target_error(&self) -> AnalysisError {
        if self.codes.is_some() {
            invalid(
                "supported targets: public 0033/0034/0035/0036/0037/0038/0039/0040/0041/0042/0043/0044/0045/0046/0047/0048/0049/0050/0051/0052/0053/0054/0055/0056/0057/0058/0063, private base/axon_0001",
            )
        } else {
            invalid(
                "supported targets: public 0033/0034/0035/0036/0037/0038/0039/0040/0041/0042/0043/0044/0045/0046/0047/0048/0049/0050/0051/0052/0053/0054/0055/0056/0057/0058/0063",
            )
        }
    }
}

fn target_string<'a>(
    request: &'a Value,
    field: &str,
    explicit: bool,
) -> Result<&'a str, AnalysisError> {
    match request.get(field) {
        Some(value) => value
            .as_str()
            .ok_or_else(|| invalid(format!("migration {field} target must be a string"))),
        None if !explicit => Ok("head"),
        None => Err(invalid(format!(
            "downgrade requires an explicit {field} target"
        ))),
    }
}

fn revision_number(revision: &str) -> Option<u32> {
    if revision.len() != 4 || !revision.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let number = revision.parse::<u32>().ok()?;
    (1..=9999).contains(&number).then_some(number)
}

fn database_path(path: &str) -> Result<&Path, AnalysisError> {
    if path.is_empty()
        || path == ":memory:"
        || path.starts_with("file:")
        || path.starts_with("sqlite:")
        || path.starts_with("sqlite+")
    {
        return Err(invalid("migration commands require a SQLite file database"));
    }
    Ok(Path::new(path))
}

fn configure(connection: &Connection) -> Result<(), AnalysisError> {
    connection
        .busy_timeout(Duration::from_secs(30))
        .map_err(sql)?;
    let mode: String = connection
        .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
        .map_err(sql)?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(AnalysisError::new(
            "MIGRATION_SQL",
            format!("migration requires WAL journal mode, got {mode}"),
        ));
    }
    // 历史重建表沿用旧迁移关闭外键的连接配置。
    connection
        .execute_batch("PRAGMA foreign_keys=OFF; PRAGMA synchronous=FULL;")
        .map_err(sql)
}

fn read_scope<T>(
    path: &str,
    work: impl FnOnce(Option<&Connection>) -> Result<T, AnalysisError>,
) -> Result<T, AnalysisError> {
    let database = database_path(path)?;
    if !database
        .try_exists()
        .map_err(|error| AnalysisError::new("DATABASE_OPEN", error.to_string()))?
    {
        return work(None);
    }
    let mut connection = crate::storage_connection::open_reader(database)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Deferred)
        .map_err(sql)?;
    let result = work(Some(&transaction));
    let close = transaction.rollback().map_err(sql);
    match result {
        Ok(value) => close.map(|_| value),
        Err(error) => Err(error),
    }
}

fn write_scope<T>(
    path: &str,
    create: bool,
    work: impl FnOnce(&Connection) -> Result<T, AnalysisError>,
) -> Result<T, AnalysisError> {
    let database = database_path(path)?;
    let _migration = crate::storage_connection::migration_guard(database)?;
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    if create {
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
    }
    let mut connection = Connection::open_with_flags(database, flags)
        .map_err(|error| AnalysisError::new("DATABASE_OPEN", error.to_string()))?;
    configure(&connection)?;
    crate::calendar::register_time_function(&connection).map_err(sql)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;
    let value = work(&transaction)?;
    transaction.commit().map_err(sql)?;
    Ok(value)
}

fn version(
    connection: &Connection,
    table: &str,
    chain: &str,
) -> Result<Option<String>, AnalysisError> {
    let exists: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            [table],
            |row| row.get(0),
        )
        .map_err(sql)?;
    if !exists {
        return Ok(None);
    }
    let mut statement = connection
        .prepare(&format!("SELECT version_num FROM \"{table}\""))
        .map_err(sql)?;
    let heads = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(sql)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql)?;
    if heads.len() > 1 {
        return Err(invalid(format!("multiple {chain} migration heads")));
    }
    Ok(heads.into_iter().next())
}

fn state(connection: Option<&Connection>) -> Result<State, AnalysisError> {
    let Some(connection) = connection else {
        return Ok(State::default());
    };
    let public = match version(connection, PUBLIC_VERSION_TABLE, "public")? {
        None => {
            let populated: bool = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%')",
                    [],
                    |row| row.get(0),
                )
                .map_err(sql)?;
            if populated {
                return Err(invalid("unversioned nonempty database cannot be migrated"));
            }
            0
        }
        Some(revision) => {
            let number =
                revision_number(&revision).ok_or_else(|| invalid("unknown database revision"))?;
            if number < BASELINE_REVISION {
                return Err(invalid(format!("当前数据库版本为 {revision}，本版本仅支持从 0033 升级。请先安装 Axile v0.23.1 并完成数据库升级，再安装本版本。")));
            }
            if number > CASH_INDEX_REVISION
                && !matches!(
                    number,
                    GROUP_SNAPSHOT_REVISION | ALLOCATION_REVISION | PUBLIC_HEAD_NUMBER
                )
            {
                return Err(invalid(format!(
                    "unsupported development database revision: {revision}"
                )));
            }
            if number >= STRUCTURED_REVISION {
                validate_final_schema(connection, number)?;
            }
            if number >= CHANGE_REVISION {
                connection.prepare("SELECT id,change_id,account_id,field,old_value,new_value,created_at_us FROM account_change LIMIT 0").map_err(sql)?;
            }
            if number >= QUANTITY_REVISION {
                quantity_targets::validate(connection)?;
            }
            if number >= ARCHIVAL_REVISION {
                archival::validate(connection)?;
            }
            if number >= CASH_FLOW_REVISION {
                connection
                    .prepare("SELECT id FROM account_cash_flow_revision LIMIT 0")
                    .map_err(sql)?;
                connection
                    .prepare("SELECT external_id,status,revision FROM account_cash_flow LIMIT 0")
                    .map_err(sql)?;
            }
            if number >= TRADE_REVISION {
                connection.prepare("SELECT account_id,trade_key,execution_id,trade_time_us FROM account_trade LIMIT 0").map_err(sql)?;
            } else if number >= RECOVERY_REVISION {
                connection.prepare("SELECT id,account_id,execution_id,algorithm,symbol,order_id,kind,details,occurred_at_us FROM order_recovery_history LIMIT 0").map_err(sql)?;
            }
            if number >= CONTROL_REVISION {
                connection
                    .prepare("SELECT last_allowed_us FROM account_control_counter_delta LIMIT 0")
                    .map_err(sql)?;
            }
            if number >= ANALYSIS_SAMPLE_REVISION {
                connection
                    .prepare("SELECT observed_at_us FROM analysis_sample LIMIT 0")
                    .map_err(sql)?;
            }
            if number >= RATE_SOURCE_REVISION {
                connection
                    .prepare("SELECT rate_source FROM account_income_adjustment LIMIT 0")
                    .map_err(sql)?;
            }
            if number >= INCOME_REVISION {
                connection.prepare("SELECT account_id,config_key,day,entries,downloaded_at_us FROM account_income_statement LIMIT 0").map_err(sql)?;
                if number >= OWNERSHIP_REVISION {
                    connection
                        .prepare(
                            "SELECT trade_key,rate_at_us FROM account_income_adjustment LIMIT 0",
                        )
                        .map_err(sql)?;
                    connection
                        .prepare("SELECT price_currency,value_currency,rate,reference FROM account_trade LIMIT 0")
                        .map_err(sql)?;
                } else {
                    connection.prepare("SELECT record_id,trade_path,rate_at_us FROM account_income_adjustment LIMIT 0").map_err(sql)?;
                }
            }
            if number >= CTP_STATEMENT_REVISION {
                connection.prepare("SELECT broker_id,investor_id,trading_day,settlement_id,content,downloaded_at_us FROM ctp_settlement_statement LIMIT 0").map_err(sql)?;
            }
            if number >= EQUITY_REVISION {
                connection.prepare("SELECT account_id,day,cutoff_us,equity FROM account_settlement_equity LIMIT 0").map_err(sql)?;
            }
            if number >= SETTLEMENT_REVISION {
                connection
                    .prepare(
                        "SELECT account_id,trade_key,amount FROM account_settlement_fee LIMIT 0",
                    )
                    .map_err(sql)?;
            }
            if (EXTERNAL_REVISION..TRADE_REVISION).contains(&number) {
                connection.prepare("SELECT account_id,trade_key,traded_at_us,payload FROM account_external_trade LIMIT 0").map_err(sql)?;
            }
            if number >= FEE_REVISION {
                connection
                    .prepare("SELECT record_id,fee_key,amount FROM account_manual_fee LIMIT 0")
                    .map_err(sql)?;
            }
            if number >= ASSET_REVISION {
                connection
                    .prepare("SELECT record_id,snapshot_id FROM execution_asset_reference LIMIT 0")
                    .map_err(sql)?;
                connection.prepare("SELECT account_id,observed_at_us,total_asset FROM account_manual_asset LIMIT 0").map_err(sql)?;
            }
            if number >= QUOTE_REVISION {
                connection.prepare("SELECT account_id,observed_at_us,symbol,price FROM account_manual_quote LIMIT 0").map_err(sql)?;
            }
            number
        }
    };
    let private = match version(connection, PRIVATE_VERSION_TABLE, "private")?.as_deref() {
        None => false,
        Some(PRIVATE_HEAD) => true,
        _ => return Err(invalid("unknown database revision")),
    };
    if private && public < BASELINE_REVISION {
        return Err(invalid("axon_0001 requires public 0033 or later"));
    }
    Ok(State { public, private })
}

fn stamp(
    connection: &Connection,
    table: &str,
    revision: Option<&str>,
) -> Result<(), AnalysisError> {
    connection
        .execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS \"{table}\" (version_num VARCHAR(32) NOT NULL, \
             CONSTRAINT \"{table}_pkc\" PRIMARY KEY (version_num));"
        ))
        .map_err(sql)?;
    match revision {
        Some(revision) => {
            let updated = connection
                .execute(
                    &format!("UPDATE \"{table}\" SET version_num=?1"),
                    [revision],
                )
                .map_err(sql)?;
            if updated == 0 {
                connection
                    .execute(
                        &format!("INSERT INTO \"{table}\" (version_num) VALUES (?1)"),
                        [revision],
                    )
                    .map_err(sql)?;
            }
        }
        None => {
            connection
                .execute(&format!("DELETE FROM \"{table}\""), [])
                .map_err(sql)?;
        }
    }
    Ok(())
}

fn validate_final_schema(connection: &Connection, number: u32) -> Result<(), AnalysisError> {
    let final_layout: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='analysis_state')
        AND EXISTS(SELECT 1 FROM pragma_table_info('account_analysis') WHERE name='dirty_record')
        AND EXISTS(SELECT 1 FROM pragma_table_info('executerecord') WHERE name='result_staged')
        AND NOT EXISTS(SELECT 1 FROM pragma_table_info('executerecord') WHERE name IN ('raw_result','history_visible'))
        AND NOT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='performance_snapshot')
        AND EXISTS(SELECT 1 FROM pragma_table_info('execution_symbol_tick') WHERE name='bids' AND upper(type)='JSON')
        AND EXISTS(SELECT 1 FROM pragma_table_info('execution_symbol_tick') WHERE name='asks' AND upper(type)='JSON')
        AND NOT EXISTS(SELECT 1 FROM pragma_table_info('execution_symbol_tick') WHERE name IN ('bid_price','ask_price'))",
        [], |row| row.get(0),
    ).map_err(sql)?;
    if !final_layout {
        return Err(invalid("database revision 0034 has an unsupported development schema; use the final 0034 schema or a published 0033 database"));
    }
    for table in crate::time_us::TABLES {
        let table = if *table == "business_trade" && number >= TRADE_REVISION {
            &"account_trade"
        } else if *table == "execution_intent" && number >= RECEIPT_REVISION {
            &"execution_receipt"
        } else if *table == "portfolioaccount" && number >= CHANGE_REVISION {
            &"account_change"
        } else {
            table
        };
        for column in crate::time_us::columns(table) {
            let canonical: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2 AND upper(type)='INTEGER') AND NOT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?3)",
                [*table,column.storage,column.name], |row|row.get(0),
            ).map_err(sql)?;
            if !canonical {
                return Err(invalid(format!("database revision 0034 has an unsupported development time schema: {table}.{} must be INTEGER microseconds; restore a published 0033 database", column.storage)));
            }
        }
    }
    Ok(())
}

fn check_change_downgrade(
    connection: &Connection,
    current: u32,
    target: u32,
) -> Result<(), AnalysisError> {
    if current < CHANGE_REVISION || target >= CHANGE_REVISION {
        return Ok(());
    }
    let loss: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM account_change WHERE field!='portfolio_id'
         OR (new_value!='null' AND NOT EXISTS(SELECT 1 FROM portfolio WHERE id=json_extract(new_value,'$'))))",
        [], |row| row.get(0),
    ).map_err(sql)?;
    if loss {
        return Err(invalid("旧版本无法保留账户配置历史或已删除组合的绑定记录"));
    }
    Ok(())
}
pub(crate) fn realized_pnl(extra: &Value) -> Option<f64> {
    let amount = |v: &Value| {
        v.as_f64()
            .or_else(|| v.as_str()?.parse().ok())
            .filter(|n| n.is_finite())
    };
    amount(&extra["realized_pnl"]).or_else(|| {
        let raw = &extra["raw"];
        if let Some(text) = raw.as_str() {
            amount(&serde_json::from_str::<Value>(text).ok()?["realized_pnl"])
        } else {
            amount(&raw["realized_pnl"])
        }
    })
}

fn move_public(
    connection: &Connection,
    current: &mut State,
    target: u32,
    upgrade: bool,
    market_labels: &Value,
) -> Result<Option<Value>, AnalysisError> {
    let mut report = None;
    if current.public == target {
        return Ok(None);
    }
    if upgrade {
        if target >= STRUCTURED_REVISION && current.public < STRUCTURED_REVISION {
            match current.public {
                0 => structured::create(connection)?,
                BASELINE_REVISION => structured::upgrade(connection)?,
                _ => return Err(invalid("unsupported public migration source")),
            }
            current.public = STRUCTURED_REVISION;
        }
        if current.public == STRUCTURED_REVISION && target >= QUANTITY_REVISION {
            quantity_targets::upgrade(connection)?;
            current.public = QUANTITY_REVISION;
        }
        if current.public == QUANTITY_REVISION && target >= ARCHIVAL_REVISION {
            archival::upgrade(connection)?;
            current.public = ARCHIVAL_REVISION;
        }
        if current.public == ARCHIVAL_REVISION && target >= CASH_FLOW_REVISION {
            connection
                .execute_batch(include_str!("migrations/cash_flows.sql"))
                .map_err(sql)?;
            current.public = CASH_FLOW_REVISION;
        }
        if current.public == CASH_FLOW_REVISION && target >= MULTIPLIER_REVISION {
            report = Some(ctp_multiplier::backfill(connection)?);
            current.public = MULTIPLIER_REVISION;
        }
        if current.public == MULTIPLIER_REVISION && target >= QUOTE_REVISION {
            connection
                .execute_batch(include_str!("migrations/manual_quotes.sql"))
                .map_err(sql)?;
            current.public = QUOTE_REVISION;
        }
        if current.public == QUOTE_REVISION && target >= ASSET_REVISION {
            connection
                .execute_batch(include_str!("migrations/manual_assets.sql"))
                .map_err(sql)?;
            connection
                .execute_batch(include_str!("migrations/closed_assets.sql"))
                .map_err(sql)?;
            current.public = ASSET_REVISION;
        }
        if current.public == ASSET_REVISION && target >= FEE_REVISION {
            connection
                .execute_batch(include_str!("migrations/manual_fees.sql"))
                .map_err(sql)?;
            current.public = FEE_REVISION;
        }
        if current.public == FEE_REVISION && target >= EXTERNAL_REVISION {
            connection
                .execute_batch(include_str!("migrations/external_trades.sql"))
                .map_err(sql)?;
            current.public = EXTERNAL_REVISION;
        }
        if current.public == EXTERNAL_REVISION && target >= SETTLEMENT_REVISION {
            connection
                .execute_batch(include_str!("migrations/settlement_fees.sql"))
                .map_err(sql)?;
            current.public = SETTLEMENT_REVISION;
        }
        if current.public == SETTLEMENT_REVISION && target >= EQUITY_REVISION {
            connection
                .execute_batch(include_str!("migrations/settlement_equity.sql"))
                .map_err(sql)?;
            current.public = EQUITY_REVISION;
        }
        if current.public == EQUITY_REVISION && target >= CTP_STATEMENT_REVISION {
            connection
                .execute_batch(include_str!("migrations/ctp_statements.sql"))
                .map_err(sql)?;
            current.public = CTP_STATEMENT_REVISION;
        }
        if current.public == CTP_STATEMENT_REVISION && target >= INCOME_REVISION {
            connection
                .execute_batch(include_str!("migrations/income_statement.sql"))
                .map_err(sql)?;
            current.public = INCOME_REVISION;
        }
        if current.public == INCOME_REVISION && target >= CONTROL_REVISION {
            connection.execute_batch(
                "ALTER TABLE account_control_counter_delta ADD COLUMN last_allowed_us INTEGER;
                 CREATE INDEX ix_control_last ON account_control_counter_delta(account_id,operation,symbol,last_allowed_us) WHERE last_allowed_us IS NOT NULL;"
            ).map_err(sql)?;
            current.public = CONTROL_REVISION;
        }
        if current.public == CONTROL_REVISION && target >= RECOVERY_REVISION {
            connection
                .execute_batch(include_str!("migrations/order_recovery.sql"))
                .map_err(sql)?;
            current.public = RECOVERY_REVISION;
        }
        if current.public == RECOVERY_REVISION && target >= RECEIPT_REVISION {
            connection
                .execute_batch(include_str!("migrations/receipts.sql"))
                .map_err(sql)?;
            current.public = RECEIPT_REVISION;
        }
        if current.public == RECEIPT_REVISION && target >= CHANGE_REVISION {
            connection
                .execute_batch(include_str!("migrations/account_change.sql"))
                .map_err(sql)?;
            crate::transfer_ops::migrate_binding_hashes(connection, true)?;
            connection
                .execute_batch("DROP TABLE portfolioaccount")
                .map_err(sql)?;
            structured::analysis_triggers(connection, "account_change")?;
            current.public = CHANGE_REVISION;
        }
        if current.public == CHANGE_REVISION && target >= TRADE_REVISION {
            account_trades::migrate(connection, true)?;
            current.public = TRADE_REVISION;
        }
        if current.public == TRADE_REVISION && target >= OWNERSHIP_REVISION {
            account_trades::ownership(connection, true)?;
            current.public = OWNERSHIP_REVISION;
        }
        if current.public == OWNERSHIP_REVISION && target >= BROKER_REVISION {
            brokers::migrate(connection, true)?;
            current.public = BROKER_REVISION;
        }
        if current.public == BROKER_REVISION && target >= MARKET_REVISION {
            markets::migrate(connection, true, market_labels)?;
            current.public = MARKET_REVISION;
        }
        if current.public == MARKET_REVISION && target >= REALIZED_REVISION {
            migration_hashes(connection, true, TRADE_ROWS)?;
            connection
                .execute_batch("ALTER TABLE account_trade ADD COLUMN realized_pnl REAL")
                .map_err(sql)?;
            // 已发布的成交可能把盈亏放在扩展字段或旧凭据中。只在升级时解码。
            let mut query = connection
                .prepare("SELECT rowid, extra FROM account_trade WHERE extra IS NOT NULL")
                .map_err(sql)?;
            let mut rows = query.query([]).map_err(sql)?;
            let mut update = connection
                .prepare("UPDATE account_trade SET realized_pnl=?1 WHERE rowid=?2")
                .map_err(sql)?;
            while let Some(row) = rows.next().map_err(sql)? {
                let extra: Value = serde_json::from_str(
                    row.get_ref(1)
                        .map_err(sql)?
                        .as_str()
                        .map_err(|_| invalid("invalid trade fields"))?,
                )
                .map_err(|_| invalid("invalid trade fields"))?;
                let pnl = realized_pnl(&extra);
                if let Some(pnl) = pnl {
                    update
                        .execute((pnl, row.get::<_, i64>(0).map_err(sql)?))
                        .map_err(sql)?;
                }
            }
            migration_hashes(connection, false, TRADE_ROWS)?;
            current.public = REALIZED_REVISION;
        }
        if current.public == REALIZED_REVISION && target >= RATE_SOURCE_REVISION {
            migration_hashes(connection, true, INCOME_ROWS)?;
            // 旧估算只有时间，没有区分成交与收盘价的依据。
            connection
                .execute_batch(
                    "ALTER TABLE account_income_adjustment ADD COLUMN rate_source TEXT
                CHECK(rate_source IN ('trade','spot_close','fill'))",
                )
                .map_err(sql)?;
            migration_hashes(connection, false, INCOME_ROWS)?;
            current.public = RATE_SOURCE_REVISION;
        }
        if current.public == RATE_SOURCE_REVISION && target >= ANALYSIS_SAMPLE_REVISION {
            connection
                .execute_batch(include_str!("analysis/sample.sql"))
                .map_err(sql)?;
            connection.execute_batch("ALTER TABLE account_analysis ADD COLUMN running_dirty INTEGER;
                UPDATE account_analysis SET dirty_record=0, requested=1, source_version=source_version+1;").map_err(sql)?;
            current.public = ANALYSIS_SAMPLE_REVISION;
        }
        if current.public == ANALYSIS_SAMPLE_REVISION && target >= CASH_INDEX_REVISION {
            connection
                .execute_batch(
                    "CREATE INDEX ix_account_cash_flow_manual_match
                 ON account_cash_flow(account_id, direction, amount, occurred_at_us)
                 WHERE source='manual' AND status='active';",
                )
                .map_err(sql)?;
            current.public = CASH_INDEX_REVISION;
        }
        if current.public == CASH_INDEX_REVISION && target == PUBLIC_HEAD_NUMBER {
            connection
                .execute_batch(crate::conditional::SCHEMA)
                .map_err(sql)?;
            connection
                .execute_batch(crate::resident::SCHEMA)
                .map_err(sql)?;
            connection
                .execute_batch(crate::conditional::ALLOCATIONS)
                .map_err(sql)?;
            current.public = PUBLIC_HEAD_NUMBER;
        }
        // 开发库只可带事件策略的活动保护升级。旧组合必须先按原有规则完成退出或撤销。
        if matches!(
            current.public,
            GROUP_SNAPSHOT_REVISION | ALLOCATION_REVISION
        ) && target == PUBLIC_HEAD_NUMBER
        {
            if connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM conditional_group g WHERE NOT EXISTS (
                    SELECT 1 FROM resident_state s WHERE s.account_id=g.account_id
                    AND s.owner=g.execution_id AND s.symbol=''))",
                    [],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(sql)?
            {
                return Err(invalid(
                    "仍有组合或增强算法的条件单，请先用原版本核清或撤销保护再升级",
                ));
            }
            if current.public == GROUP_SNAPSHOT_REVISION {
                connection
                    .execute_batch(crate::conditional::ALLOCATIONS)
                    .map_err(sql)?;
                connection
                    .execute_batch(
                        "
                    INSERT INTO conditional_allocation(account_id,symbol,long,revision,floor)
                    SELECT DISTINCT account_id,symbol,json_extract(document,'$.long'),1,
                        json_extract(document,'$.floor') FROM conditional_group;
                ",
                    )
                    .map_err(sql)?;
            } else {
                connection
                    .execute_batch("ALTER TABLE conditional_allocation DROP COLUMN credits;")
                    .map_err(sql)?;
            }
            connection
                .execute_batch(
                    "
                DROP VIEW conditional_takeover;
                DROP INDEX ix_conditional_taken;
                DROP INDEX ix_conditional_audit_taken;
                ALTER TABLE conditional_group DROP COLUMN takeover;
                ALTER TABLE conditional_group DROP COLUMN taken;
                ALTER TABLE conditional_audit DROP COLUMN takeover;
                ALTER TABLE conditional_audit DROP COLUMN taken;
            ",
                )
                .map_err(sql)?;
            current.public = PUBLIC_HEAD_NUMBER;
        }
    } else {
        if current.public == PUBLIC_HEAD_NUMBER && target < PUBLIC_HEAD_NUMBER {
            if connection.query_row("SELECT EXISTS(SELECT 1 FROM resident_state UNION ALL SELECT 1 FROM resident_order UNION ALL SELECT 1 FROM account_settings WHERE json_extract(execution,'$.decision.mode')='strategy' OR json_extract(execution,'$.decision.instances')<>'{}')", [], |r| r.get::<_,bool>(0)).map_err(sql)? {
                return Err(invalid("存在常驻策略配置或委托记录，不能降级"));
            }
            connection
                .execute_batch("DROP TABLE resident_order; DROP TABLE resident_state;")
                .map_err(sql)?;
            if connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM conditional_group UNION ALL SELECT 1 FROM conditional_audit)",
                    [],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(sql)?
            {
                return Err(invalid("旧版本无法保留条件单和执行审计"));
            }
            connection
                .execute_batch("DROP TABLE conditional_audit; DROP TABLE conditional_group; DROP TABLE conditional_allocation;")
                .map_err(sql)?;
            current.public = CASH_INDEX_REVISION;
        }
        if current.public == CASH_INDEX_REVISION && target < CASH_INDEX_REVISION {
            connection
                .execute_batch("DROP INDEX ix_account_cash_flow_manual_match;")
                .map_err(sql)?;
            current.public = ANALYSIS_SAMPLE_REVISION;
        }
        if current.public == ANALYSIS_SAMPLE_REVISION && target < ANALYSIS_SAMPLE_REVISION {
            connection.execute_batch("DROP TABLE analysis_sample; ALTER TABLE account_analysis DROP COLUMN running_dirty;
                UPDATE account_analysis SET dirty_record=0, requested=1, source_version=source_version+1;").map_err(sql)?;
            current.public = RATE_SOURCE_REVISION;
        }
        if current.public == RATE_SOURCE_REVISION && target < RATE_SOURCE_REVISION {
            migration_hashes(connection, true, INCOME_ROWS)?;
            let has_sources: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM account_income_adjustment WHERE rate_source IS NOT NULL)",
                [], |r| r.get(0)).map_err(sql)?;
            if has_sources {
                return Err(invalid("旧版本无法保留汇率来源，请先撤销相应的损益修正"));
            }
            connection
                .execute_batch("ALTER TABLE account_income_adjustment DROP COLUMN rate_source")
                .map_err(sql)?;
            migration_hashes(connection, false, INCOME_ROWS)?;
            current.public = REALIZED_REVISION;
        }
        if current.public == REALIZED_REVISION && target < REALIZED_REVISION {
            migration_hashes(connection, true, TRADE_ROWS)?;
            connection.execute_batch("UPDATE account_trade SET extra=json_set(coalesce(extra,'{}'),'$.realized_pnl',realized_pnl)
                WHERE realized_pnl IS NOT NULL AND json_extract(extra,'$.realized_pnl') IS NULL;
                ALTER TABLE account_trade DROP COLUMN realized_pnl;").map_err(sql)?;
            migration_hashes(connection, false, TRADE_ROWS)?;
            current.public = MARKET_REVISION;
        }
        if current.public == MARKET_REVISION && target < MARKET_REVISION {
            markets::migrate(connection, false, market_labels)?;
            current.public = BROKER_REVISION;
        }
        if current.public == BROKER_REVISION && target < BROKER_REVISION {
            brokers::migrate(connection, false)?;
            current.public = OWNERSHIP_REVISION;
        }
        if current.public == OWNERSHIP_REVISION && target < OWNERSHIP_REVISION {
            account_trades::check_ownership(connection, target)?;
            account_trades::ownership(connection, false)?;
            current.public = TRADE_REVISION;
        }
        if current.public == TRADE_REVISION && target < TRADE_REVISION {
            account_trades::migrate(connection, false)?;
            current.public = CHANGE_REVISION;
        }
        // 0037 already supports the repaired values; retain verified facts on downgrade.
        if current.public == CHANGE_REVISION && target < CHANGE_REVISION {
            check_change_downgrade(connection, current.public, target)?;
            connection
                .execute_batch(include_str!("migrations/restore_bindings.sql"))
                .map_err(sql)?;
            crate::transfer_ops::migrate_binding_hashes(connection, false)?;
            connection
                .execute_batch("DROP TABLE account_change")
                .map_err(sql)?;
            structured::analysis_triggers(connection, "portfolioaccount")?;
            current.public = RECEIPT_REVISION;
        }
        if current.public == RECEIPT_REVISION && target < RECEIPT_REVISION {
            check_closed(connection)?;
            connection
                .execute_batch(include_str!("migrations/restore_intents.sql"))
                .map_err(sql)?;
            current.public = RECOVERY_REVISION;
        }
        if current.public == RECOVERY_REVISION && target < RECOVERY_REVISION {
            check_recovery_empty(connection)?;
            connection
                .execute_batch("DROP VIEW order_recovery_history; DROP TABLE order_recovery")
                .map_err(sql)?;
            current.public = CONTROL_REVISION;
        }
        if current.public == CONTROL_REVISION && target < CONTROL_REVISION {
            check_control_empty(connection)?;
            connection.execute_batch("DROP INDEX ix_control_last; ALTER TABLE account_control_counter_delta DROP COLUMN last_allowed_us").map_err(sql)?;
            current.public = INCOME_REVISION;
        }
        if current.public == INCOME_REVISION && target < INCOME_REVISION {
            check_income_empty(connection)?;
            connection
                .execute_batch(
                    "DROP TABLE account_income_adjustment; DROP TABLE account_income_statement",
                )
                .map_err(sql)?;
            current.public = CTP_STATEMENT_REVISION;
        }
        if current.public == CTP_STATEMENT_REVISION && target < CTP_STATEMENT_REVISION {
            check_settlement_empty(connection, "ctp_settlement_statement")?;
            connection
                .execute_batch("DROP TABLE ctp_settlement_statement")
                .map_err(sql)?;
            current.public = EQUITY_REVISION;
        }
        if current.public == EQUITY_REVISION && target < EQUITY_REVISION {
            check_settlement_empty(connection, "account_settlement_equity")?;
            connection
                .execute_batch("DROP TABLE account_settlement_equity")
                .map_err(sql)?;
            current.public = SETTLEMENT_REVISION;
        }
        if current.public == SETTLEMENT_REVISION && target < SETTLEMENT_REVISION {
            check_settlement_empty(connection, "account_settlement_fee")?;
            connection
                .execute_batch("DROP TABLE account_settlement_fee")
                .map_err(sql)?;
            current.public = EXTERNAL_REVISION;
        }
        if current.public == EXTERNAL_REVISION && target < EXTERNAL_REVISION {
            check_external_trades_empty(connection)?;
            connection
                .execute_batch("DROP TABLE account_external_trade")
                .map_err(sql)?;
            current.public = FEE_REVISION;
        }
        if current.public == FEE_REVISION && target < FEE_REVISION {
            check_manual_fees_empty(connection)?;
            connection
                .execute_batch("DROP TABLE account_manual_fee")
                .map_err(sql)?;
            current.public = ASSET_REVISION;
        }
        if current.public == ASSET_REVISION && target < ASSET_REVISION {
            check_manual_assets_empty(connection)?;
            connection
                .execute_batch(
                    "DROP TABLE execution_asset_reference; DROP TABLE account_manual_asset",
                )
                .map_err(sql)?;
            current.public = QUOTE_REVISION;
        }
        if current.public == QUOTE_REVISION && target < QUOTE_REVISION {
            check_manual_quotes_empty(connection)?;
            connection
                .execute_batch("DROP TABLE account_manual_quote")
                .map_err(sql)?;
            current.public = MULTIPLIER_REVISION;
        }
        if current.public == MULTIPLIER_REVISION && target < MULTIPLIER_REVISION {
            current.public = CASH_FLOW_REVISION;
        }
        if current.public == CASH_FLOW_REVISION && target < CASH_FLOW_REVISION {
            cash_flow_downgrade_check(connection)?;
            connection
                .execute_batch(
                    "DROP TABLE IF EXISTS instrument_catalog;
                     DROP TABLE account_cash_flow_revision; DROP TABLE account_cash_flow;",
                )
                .map_err(sql)?;
            current.public = ARCHIVAL_REVISION;
        }
        if current.public == ARCHIVAL_REVISION && target < ARCHIVAL_REVISION {
            archival::downgrade(connection)?;
            current.public = QUANTITY_REVISION;
        }
        if current.public == QUANTITY_REVISION && target < QUANTITY_REVISION {
            quantity_targets::downgrade(connection)?;
            current.public = STRUCTURED_REVISION;
        }
        if current.public == STRUCTURED_REVISION && target == BASELINE_REVISION {
            structured::downgrade(connection)?;
            current.public = BASELINE_REVISION;
        }
    }
    if current.public != target {
        return Err(invalid("supported migration paths: 0033 through 0063"));
    }
    current.public = target;
    stamp(
        connection,
        PUBLIC_VERSION_TABLE,
        Some(&format!("{target:04}")),
    )?;
    Ok(report)
}

fn state_json(current: State) -> Value {
    json!({
        "public": (current.public != 0).then(|| format!("{:04}", current.public)),
        "private": current.private.then_some(PRIVATE_HEAD),
    })
}

fn result_json(current: State, targets: Targets) -> Value {
    let mut result = state_json(current);
    result["public_target"] = json!(format!("{:04}", targets.public));
    result["private_target"] = json!(targets.private.map(|installed| {
        if installed {
            PRIVATE_HEAD
        } else {
            "base"
        }
    }));
    result
}

/// 只读识别双链版本；缺失的数据库保持缺失。
pub fn migration_current(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let policy = Policy::parse(request)?;
    read_scope(path, |connection| {
        let mut result = result_json(
            state(connection)?,
            Targets {
                public: PUBLIC_HEAD_NUMBER,
                private: policy.codes.map(|_| true),
            },
        );
        result["dependency_satisfied"] = json!(true);
        Ok(result)
    })
}

/// 只读扫描错误字段补丁和无损恢复冲突。
pub fn migration_check(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let policy = Policy::parse(request)?;
    let targets = policy.targets(request, false)?;
    read_scope(path, |connection| {
        let current = state(connection)?;
        let mut result = result_json(current, targets);
        result["public_fields"] = json!(0);
        result["private_fields"] = json!(0);
        result["public_scan"] = json!({});
        result["private_scan"] = json!({});
        if let Some(connection) = connection.filter(|_| current.public >= 12) {
            scan(connection, current, targets, &policy, &mut result)?;
        }
        Ok(result)
    })
}

fn check_income_empty(connection: &Connection) -> Result<(), AnalysisError> {
    check_settlement_empty(connection, "account_income_adjustment")?;
    check_settlement_empty(connection, "account_income_statement")
}

fn check_recovery_empty(connection: &Connection) -> Result<(), AnalysisError> {
    if connection
        .query_row("SELECT EXISTS(SELECT 1 FROM order_recovery)", [], |r| {
            r.get::<_, bool>(0)
        })
        .map_err(sql)?
    {
        return Err(invalid("降级会丢失订单恢复记录"));
    }
    Ok(())
}

fn check_control_empty(connection: &Connection) -> Result<(), AnalysisError> {
    if connection.query_row("SELECT EXISTS(SELECT 1 FROM account_control_counter_delta WHERE last_allowed_us IS NOT NULL)", [], |r| r.get::<_,bool>(0)).map_err(sql)? {
        return Err(invalid("降级会丢失账户流控最近放行时间"));
    }
    Ok(())
}

fn check_settlement_empty(connection: &Connection, table: &str) -> Result<(), AnalysisError> {
    if connection
        .query_row(&format!("SELECT EXISTS(SELECT 1 FROM {table})"), [], |r| {
            r.get::<_, bool>(0)
        })
        .map_err(sql)?
    {
        return Err(invalid("已核对结算单，降级会丢失结算记录"));
    }
    Ok(())
}

fn check_external_trades_empty(connection: &Connection) -> Result<(), AnalysisError> {
    if connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM account_external_trade)",
            [],
            |r| r.get::<_, bool>(0),
        )
        .map_err(sql)?
    {
        return Err(invalid("已补录成交，降级会丢失修正记录，请先撤销修正"));
    }
    Ok(())
}

fn check_manual_fees_empty(connection: &Connection) -> Result<(), AnalysisError> {
    if connection
        .query_row("SELECT EXISTS(SELECT 1 FROM account_manual_fee)", [], |r| {
            r.get::<_, bool>(0)
        })
        .map_err(sql)?
    {
        return Err(invalid("已修正手续费，降级会丢失修正记录，请先撤销修正"));
    }
    Ok(())
}

fn check_manual_assets_empty(connection: &Connection) -> Result<(), AnalysisError> {
    if connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM account_manual_asset) OR EXISTS(SELECT 1 FROM execution_asset_reference)",
            [],
            |row| row.get::<_, bool>(0),
        )
        .map_err(sql)?
    {
        return Err(invalid("已有资产修正，降级会丢失修正记录"));
    }
    Ok(())
}

fn check_manual_quotes_empty(connection: &Connection) -> Result<(), AnalysisError> {
    if connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM account_manual_quote)",
            [],
            |row| row.get::<_, bool>(0),
        )
        .map_err(sql)?
    {
        return Err(invalid("已有手工行情，降级会丢失补录记录"));
    }
    Ok(())
}

fn cash_flow_downgrade_check(connection: &Connection) -> Result<(), AnalysisError> {
    let populated: bool = connection
        .query_row("SELECT EXISTS(SELECT 1 FROM account_cash_flow)", [], |r| {
            r.get(0)
        })
        .map_err(sql)?;
    if populated {
        return Err(invalid(
            "出入金流水非空，降级会丢失流水与修订记录；请保留当前版本",
        ));
    }
    Ok(())
}

fn check_closed(connection: &Connection) -> Result<(), AnalysisError> {
    if connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM execution_receipt WHERE outcome IS NULL)",
            [],
            |r| r.get::<_, bool>(0),
        )
        .map_err(sql)?
    {
        return Err(invalid("未收尾的执行不可降级"));
    }
    Ok(())
}

fn scan(
    connection: &Connection,
    current: State,
    targets: Targets,
    policy: &Policy<'_>,
    result: &mut Value,
) -> Result<(), AnalysisError> {
    if current.public >= OWNERSHIP_REVISION && targets.public < OWNERSHIP_REVISION {
        account_trades::check_ownership(connection, targets.public)?;
    }
    if current.public == TRADE_REVISION && targets.public < TRADE_REVISION {
        account_trades::check(connection)?;
    }
    check_change_downgrade(connection, current.public, targets.public)?;
    if current.public >= RECEIPT_REVISION && targets.public < RECEIPT_REVISION {
        check_closed(connection)?;
    }
    if current.public >= TRADE_REVISION && targets.public < RECOVERY_REVISION {
        if connection.query_row("SELECT EXISTS(SELECT 1 FROM execution_event WHERE event_uid='legacy-recovery:'||seq)",[],|r|r.get::<_,bool>(0)).map_err(sql)?{return Err(invalid("降级会丢失历史恢复记录"));}
    } else if current.public >= RECOVERY_REVISION && targets.public < RECOVERY_REVISION {
        check_recovery_empty(connection)?;
    }
    if current.public >= CONTROL_REVISION && targets.public < CONTROL_REVISION {
        check_control_empty(connection)?;
    }
    if current.public >= INCOME_REVISION && targets.public < INCOME_REVISION {
        check_income_empty(connection)?;
    }
    if current.public >= CTP_STATEMENT_REVISION && targets.public < CTP_STATEMENT_REVISION {
        check_settlement_empty(connection, "ctp_settlement_statement")?;
    }
    if current.public >= EQUITY_REVISION && targets.public < EQUITY_REVISION {
        check_settlement_empty(connection, "account_settlement_equity")?;
    }
    if current.public >= SETTLEMENT_REVISION && targets.public < SETTLEMENT_REVISION {
        check_settlement_empty(connection, "account_settlement_fee")?;
    }
    if current.public >= TRADE_REVISION && targets.public < EXTERNAL_REVISION {
        if connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM account_trade WHERE supplement IS NOT NULL)",
                [],
                |r| r.get::<_, bool>(0),
            )
            .map_err(sql)?
        {
            return Err(invalid("降级会丢失补录成交"));
        }
    } else if current.public >= EXTERNAL_REVISION && targets.public < EXTERNAL_REVISION {
        check_external_trades_empty(connection)?;
    }
    if current.public >= FEE_REVISION && targets.public < FEE_REVISION {
        check_manual_fees_empty(connection)?;
    }
    if current.public >= ASSET_REVISION && targets.public < ASSET_REVISION {
        check_manual_assets_empty(connection)?;
    }
    if current.public >= QUOTE_REVISION && targets.public < QUOTE_REVISION {
        check_manual_quotes_empty(connection)?;
    }
    if current.public >= CASH_FLOW_REVISION && targets.public < CASH_FLOW_REVISION {
        cash_flow_downgrade_check(connection)?;
    }
    if current.public >= ARCHIVAL_REVISION && targets.public < ARCHIVAL_REVISION {
        archival::preflight_downgrade(connection)?;
    }
    if current.public >= QUANTITY_REVISION && targets.public < QUANTITY_REVISION {
        quantity_targets::preflight_downgrade(connection)?;
    }
    if current.public > BASELINE_REVISION && targets.public <= BASELINE_REVISION {
        structured::preflight_downgrade(connection)?;
    }
    if current.private && targets.private == Some(false) {
        private::restore_errors(connection, PRIVATE_BACKUP_TABLE, true)?;
    }
    if !current.private && targets.private == Some(true) {
        let patch = private::patch_errors(
            connection,
            PRIVATE_BACKUP_TABLE,
            policy.codes.expect("private target requires rules"),
            true,
        )?;
        result["private_fields"] = patch["fields"].clone();
        result["private_scan"] = patch["scan"].clone();
    }
    Ok(())
}

/// 显式建库或升级；公共和私有链全部成功后才提交。
pub fn migration_upgrade(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let policy = Policy::parse(request)?;
    let targets = policy.targets(request, false)?;
    read_scope(path, |connection| {
        let current = state(connection)?;
        if current.public == 0 && targets.public < STRUCTURED_REVISION {
            return Err(invalid(
                "empty databases can only be initialized at 0034/0035/0036/0037/0038/0039/0040/0041/0042/0043/0044/0045/0046/0047/0048/0049/0050/0051/0052/0053/0054/0055/0056/0057/0058/0063",
            ));
        }
        if current.public == BASELINE_REVISION && targets.public >= STRUCTURED_REVISION {
            structured::check_analysis_dependencies(
                connection.expect("existing baseline"),
                current.public,
            )?;
        }
        Ok(())
    })?;
    write_scope(path, true, |connection| {
        let mut current = state(Some(connection))?;
        if targets.public < current.public || current.private && targets.private == Some(false) {
            return Err(invalid("upgrade cannot downgrade a chain"));
        }
        // 写锁已阻止其他写入；独立读连接备份尚未修改的已提交数据与 WAL。
        let crosses_structured =
            current.public == BASELINE_REVISION && targets.public >= STRUCTURED_REVISION;
        let backup = if current.public > 0 && crosses_structured {
            let database = database_path(path)?;
            let backup = crate::maintenance_ops::backup_path(
                database,
                &json!({"backup_suffix":std::process::id().to_string()}),
                "before-0034",
            )?;
            crate::maintenance_ops::backup(database, &backup)?;
            Some(backup)
        } else {
            None
        };
        if current.public >= MARKET_REVISION {
            markets::repair(connection, policy.market_labels)?;
        }
        let initial_report = if current.public == 0 {
            move_public(
                connection,
                &mut current,
                targets.public,
                true,
                policy.market_labels,
            )?
        } else {
            None
        };
        if !current.private && targets.private == Some(true) {
            private::patch_errors(
                connection,
                PRIVATE_BACKUP_TABLE,
                policy.codes.expect("private target requires rules"),
                false,
            )?;
            stamp(connection, PRIVATE_VERSION_TABLE, Some(PRIVATE_HEAD))?;
            current.private = true;
        }
        let report = move_public(
            connection,
            &mut current,
            targets.public,
            true,
            policy.market_labels,
        )?
        .or(initial_report);
        if current.public >= STRUCTURED_REVISION {
            // 已有 0034 数据库也需补齐索引，无需重建业务事实。
            structured::install_query_indexes(connection)?;
        }
        if current.public >= CASH_FLOW_REVISION {
            single_maker::upgrade(connection)?;
            // 目录是可重建的缓存，现有 0037 数据库也可直接补装。
            connection
                .execute_batch(include_str!("migrations/instrument_catalog.sql"))
                .map_err(sql)?;
            if !connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('instrument_catalog') WHERE name='limits_day')",
                [],
                |r| r.get::<_,bool>(0),
            ).map_err(sql)? {
                connection.execute_batch(
                    "ALTER TABLE instrument_catalog ADD COLUMN strike REAL;
                     ALTER TABLE instrument_catalog ADD COLUMN option_type TEXT;
                     ALTER TABLE instrument_catalog ADD COLUMN min_limit INTEGER;
                     ALTER TABLE instrument_catalog ADD COLUMN max_limit INTEGER;
                     ALTER TABLE instrument_catalog ADD COLUMN min_market INTEGER;
                     ALTER TABLE instrument_catalog ADD COLUMN max_market INTEGER;
                     ALTER TABLE instrument_catalog ADD COLUMN limits_day TEXT;"
                ).map_err(sql)?;
            }
            if !connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('instrument_catalog') WHERE name='open_min_limit')",
                [],
                |r| r.get::<_,bool>(0),
            ).map_err(sql)? {
                connection.execute_batch(
                    "ALTER TABLE instrument_catalog ADD COLUMN open_min_limit INTEGER;
                     ALTER TABLE instrument_catalog ADD COLUMN open_max_limit INTEGER;
                     ALTER TABLE instrument_catalog ADD COLUMN open_min_market INTEGER;
                     ALTER TABLE instrument_catalog ADD COLUMN open_max_market INTEGER;"
                ).map_err(sql)?;
            }
        }
        if crosses_structured {
            connection
                .execute_batch(include_str!("migrations/cleanup_backups.sql"))
                .map_err(sql)?;
        }
        let mut result = result_json(current, targets);
        result["dependency_satisfied"] = json!(true);
        if let Some(report) = report {
            result["ctp_multipliers"] = report;
        }
        if let Some(backup) = backup {
            result["backup"] = json!(backup);
        }
        Ok(result)
    })
}

/// 按明确目标降级，不能升级任一链或丢弃无法恢复的证据。
pub fn migration_downgrade(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let policy = Policy::parse(request)?;
    let targets = policy.targets(request, true)?;
    read_scope(path, |connection| {
        let current = state(connection)?;
        if current.public >= STRUCTURED_REVISION && targets.public == BASELINE_REVISION {
            structured::check_analysis_dependencies(
                connection.expect("existing final schema"),
                current.public,
            )?;
        }
        Ok(())
    })?;
    write_scope(path, false, |connection| {
        let mut current = state(Some(connection))?;
        let minimum = BASELINE_REVISION;
        if current.public < minimum {
            return Err(invalid(if policy.codes.is_some() {
                "downgrade requires public revision 0033/0034"
            } else {
                "downgrade requires an existing public revision"
            }));
        }
        if targets.public > current.public || !current.private && targets.private == Some(true) {
            return Err(invalid("downgrade cannot upgrade a chain"));
        }
        if current.private && targets.private == Some(false) {
            private::restore_errors(connection, PRIVATE_BACKUP_TABLE, true)?;
        }
        if current.public > BASELINE_REVISION && targets.public <= BASELINE_REVISION {
            move_public(
                connection,
                &mut current,
                BASELINE_REVISION,
                false,
                policy.market_labels,
            )?;
        }
        if current.private && targets.private == Some(false) {
            private::restore_errors(connection, PRIVATE_BACKUP_TABLE, false)?;
            stamp(connection, PRIVATE_VERSION_TABLE, None)?;
            current.private = false;
        }
        move_public(
            connection,
            &mut current,
            targets.public,
            false,
            policy.market_labels,
        )?;
        let mut result = result_json(current, targets);
        result["dependency_satisfied"] = json!(true);
        Ok(result)
    })
}

#[cfg(test)]
pub(crate) fn test_database() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    crate::calendar::register_time_function(&db).unwrap();
    db.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
    move_public(
        &db,
        &mut State::default(),
        PUBLIC_HEAD_NUMBER,
        true,
        &Value::Null,
    )
    .unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         INSERT INTO portfolio(id,name,market,custom_calc_py_code,created_at_us,updated_at_us)
         VALUES(1,'test','期货','',0,0);
         INSERT INTO account(id,name,market,broker_type,brokerage,portfolio_id,created_at_us,updated_at_us)
         VALUES(1,'test','期货','ctp','',1,0,0);",
    ).unwrap();
    db
}

#[cfg(test)]
fn load_0033(db: &Connection) {
    // The frozen dump lists indexes before their tables.
    let ddl = include_str!("../../../../tests/fixtures/rust_store/v0.23.1.sql");
    let (indexes, tables) = ddl.split_at(ddl.find("CREATE TABLE ").unwrap());
    db.execute_batch(tables).unwrap();
    db.execute_batch(indexes).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dual_request(public: &str, private: &str) -> Value {
        json!({
            "public": public,
            "private": private,
            "private_rules": {
                "revision": PRIVATE_HEAD,
                "version_table": PRIVATE_VERSION_TABLE,
                "backup_table": PRIVATE_BACKUP_TABLE,
                "dependency": "0013",
                "codes": {},
            },
        })
    }

    fn scalar(connection: &Connection, query: &str) -> i64 {
        connection.query_row(query, [], |row| row.get(0)).unwrap()
    }

    #[test]
    fn private_stamp_failure_rolls_back_both_chains_and_backup_tables() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("legacy.db");
        let path = file.to_str().unwrap();
        write_scope(path, true, |connection| {
            load_0033(connection);
            stamp(connection, PUBLIC_VERSION_TABLE, Some("0033"))?;
            connection.execute_batch(
                "CREATE TABLE axon_alembic_version(version_num VARCHAR(32) NOT NULL PRIMARY KEY); \
                 CREATE TRIGGER reject_private_revision BEFORE INSERT ON axon_alembic_version \
                 BEGIN SELECT RAISE(ABORT,'injected private stamp failure'); END;",
            ).map_err(sql)
        })
        .unwrap();
        let failed = migration_upgrade(path, &dual_request("head", "head"));
        assert!(failed
            .unwrap_err()
            .error
            .contains("injected private stamp failure"));
        let current = migration_current(path, &json!({})).unwrap();
        assert_eq!(current["public"], "0033");
        assert_eq!(current["private"], Value::Null);
        let connection = Connection::open(path).unwrap();
        let backups = scalar(
            &connection,
            "SELECT count(*) FROM sqlite_master WHERE name='axon_0001_error_backup'",
        );
        assert_eq!(backups, 0);
    }
}

//! 在线迁移直接读取已封口的原始录制，发送端只落盘回执清单。
use super::files::{self, invalid, Result};
use super::package::{self, Entry, Manifest, Plan};
use base64::{engine::general_purpose::STANDARD, Engine};
use rusqlite::{params, Connection, DatabaseName, OpenFlags};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const RECORD_TABLES: &[&str] = &[
    "account_manual_fee",
    "business_asset_binding",
    "business_asset_snapshot",
    "execution_extension",
    "execution_order",
    "execution_order_collection",
    "execution_symbol_collection",
    "execution_symbol_conversion",
    "execution_symbol_result",
    "execution_symbol_sizing",
    "execution_symbol_target",
    "execution_symbol_tick",
    "execution_termination_cancel_failure",
];

pub(super) fn execution_digest(connection: &Connection, schema: &str, id: &str) -> Result<String> {
    let mut hash = Sha256::new();
    let fee_versions = super::corrections::present(connection,schema)?.then_some((
        "transfer_correction",
        "table_name='account_manual_fee' AND json_extract(row_key,'$[0]') IN (SELECT id FROM owner)"
    ));
    for (table, filter) in RECORD_TABLES
        .iter()
        .map(|table| (*table, "record_id IN (SELECT id FROM owner)"))
        .chain(
            [
                "account_trade",
                "executerecord",
                "execution_event",
                "execution_artifact",
                "execution_receipt",
            ]
            .map(|table| (table, "execution_id=?1")),
        )
        .chain(fee_versions)
        .chain([(
            "business_asset_position",
            "asset_id IN (SELECT asset_id FROM assets)",
        )])
    {
        let sql = format!("WITH owner AS (SELECT id FROM {schema}.executerecord WHERE execution_id=?1),
                           assets AS (SELECT asset_id FROM {schema}.business_asset_snapshot WHERE record_id IN (SELECT id FROM owner))
                           SELECT * FROM {schema}.{table} WHERE {filter}");
        hash_rows(connection, &mut hash, table, &sql, [id])?;
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn hash_rows(
    connection: &Connection,
    hash: &mut Sha256,
    table: &str,
    sql: &str,
    parameters: impl rusqlite::Params,
) -> Result<bool> {
    use rusqlite::types::ValueRef;
    let statement = connection.prepare_cached(sql).map_err(invalid)?;
    let columns = statement.column_count();
    drop(statement);
    let order = (1..=columns)
        .map(|column| column.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let mut statement = connection
        .prepare_cached(&format!("{sql} ORDER BY {order}"))
        .map_err(invalid)?;
    let mut rows = statement.query(parameters).map_err(invalid)?;
    let mut any = false;
    while let Some(row) = rows.next().map_err(invalid)? {
        if !any {
            hash.update(table.as_bytes());
            any = true;
        }
        for column in 0..columns {
            match row.get_ref(column).map_err(invalid)? {
                ValueRef::Null => hash.update([0]),
                ValueRef::Integer(value) => {
                    hash.update([1]);
                    hash.update(value.to_le_bytes());
                }
                ValueRef::Real(value) => {
                    hash.update([2]);
                    hash.update(value.to_le_bytes());
                }
                value @ (ValueRef::Text(_) | ValueRef::Blob(_)) => {
                    let bytes = value.as_bytes().map_err(invalid)?;
                    hash.update([if matches!(value, ValueRef::Text(_)) {
                        3
                    } else {
                        4
                    }]);
                    hash.update((bytes.len() as u64).to_le_bytes());
                    hash.update(bytes);
                }
            }
        }
    }
    if any {
        hash.update([255]);
    }
    Ok(any)
}

// 仅对本次实际选中的账户事实计算摘要，不把执行所属费用算入独立账户版本。
fn account_digest(c: &Connection) -> Result<Option<String>> {
    let mut hash = Sha256::new();
    let mut any = false;
    // 调度开关和更新时间不是接收端需要跟随的配置。对配置回改也使用最近一次确认。
    for (table, sql) in [
        ("account", "SELECT id,name,market,broker_type,remark,brokerage,portfolio_id,created_at_us,copied_from_account_id,copied_from_account_name,archived_at_us FROM main.account"),
        ("account_settings", "SELECT account_id,connection,execution,json_remove(schedule,'$.is_started'),notification,backtest FROM main.account_settings"),
        ("portfolio", "SELECT * FROM main.portfolio"),
        ("account_change", "SELECT * FROM main.account_change WHERE field!='is_started'"),
    ] {
        any |= hash_rows(c, &mut hash, table, sql, [])?;
    }
    for table in [
        "conditional_audit",
        "account_cash_flow",
        "account_cash_flow_revision",
        "account_settlement_fee",
        "account_settlement_equity",
        "account_manual_quote",
        "account_manual_asset",
        "account_income_adjustment",
    ] {
        any |= hash_rows(
            c,
            &mut hash,
            table,
            &format!("SELECT * FROM main.{table}"),
            [],
        )?;
    }
    if super::corrections::present(c, "main")? {
        any |= hash_rows(
            c,
            &mut hash,
            "transfer_correction",
            "SELECT * FROM main.transfer_correction WHERE table_name!='account_manual_fee'",
            [],
        )?;
    }
    Ok(any.then(|| format!("{:x}", hash.finalize())))
}

fn recordings(
    base: &Path,
    start: i64,
    end: i64,
    confirmed: &BTreeMap<String, BTreeSet<String>>,
) -> Result<(BTreeMap<String, Entry>, BTreeMap<String, String>)> {
    let mut paths = BTreeMap::new();
    let mut stamps = BTreeMap::new();
    let replay = base.join("replay");
    if start >= end || !replay.is_dir() {
        return Ok((paths, stamps));
    }
    for folder in std::fs::read_dir(&replay).map_err(invalid)? {
        let folder = folder.map_err(invalid)?;
        let account = folder.file_name().to_string_lossy().into_owned();
        if account
            .strip_prefix("account-")
            .and_then(|id| id.parse::<u64>().ok())
            .is_none()
            || !folder.file_type().map_err(invalid)?.is_dir()
        {
            continue;
        }
        let index = folder.path().join(".replay-v2.sqlite");
        if !index.is_file() {
            continue;
        }
        let connection = Connection::open_with_flags(index, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(invalid)?;
        let overlap = super::raw::OVERLAP;
        let mut statement = connection.prepare(&format!(
            "SELECT id FROM recordings r WHERE state='closed' AND seq>0 AND {overlap}
             AND NOT EXISTS(SELECT 1 FROM content_refs WHERE recording<>target AND (recording=r.id OR target=r.id))
             ORDER BY watermark,id"
        )).map_err(invalid)?;
        for id in statement
            .query_map(params![start, end], |row| row.get::<_, String>(0))
            .map_err(invalid)?
        {
            let id = id.map_err(invalid)?;
            let name = format!("replay/{account}/raw-{id}.mcap");
            package::validate_name(&name)?;
            let path = base.join(&name);
            files::reject_links(&path)?;
            let metadata = path.metadata().map_err(invalid)?;
            let size = metadata.len();
            let modified = metadata
                .modified()
                .map_err(invalid)?
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(invalid)?;
            let stamp = format!("{size}:{}", modified.as_nanos());
            if confirmed
                .get(&name)
                .is_some_and(|stamps| stamps.contains(&stamp))
            {
                continue;
            }
            let sha256 = files::digest(&path)?;
            stamps.insert(name.clone(), stamp);
            paths.insert(name, Entry { size, sha256 });
            break;
        }
    }
    Ok((paths, stamps))
}

// 条数控制摘要计算量，实际大小仍受内存数据库的 8192 页上限约束。
const BATCH_SIZE: usize = 512;

struct Payload {
    data: Vec<u8>,
    executions: BTreeMap<String, String>,
    account: Option<String>,
}

fn payload(
    database: &str,
    start: i64,
    end: i64,
    confirmed: &BTreeMap<String, BTreeSet<String>>,
    limit: usize,
) -> Result<Payload> {
    let connection = Connection::open_in_memory().map_err(invalid)?;
    connection.set_prepared_statement_cache_capacity(64);
    connection
        .execute("ATTACH DATABASE ?1 AS source", [database])
        .map_err(invalid)?;
    connection.execute_batch("PRAGMA foreign_keys=OFF; PRAGMA max_page_count=8192; BEGIN; CREATE TEMP TABLE selected(id INTEGER PRIMARY KEY, execution_id TEXT UNIQUE);
        CREATE TEMP TABLE inputs(id TEXT PRIMARY KEY)").map_err(invalid)?;
    let mut candidates = connection.prepare(
        "SELECT id,execution_id FROM source.executerecord r
         WHERE execution_id IS NOT NULL AND created_at_us>=?1 AND created_at_us<?2
         AND NOT EXISTS(SELECT 1 FROM source.execution_receipt i WHERE i.execution_id=r.execution_id AND i.outcome IS NULL)
         ORDER BY id"
    ).map_err(invalid)?;
    // 追赶积压时优先处理未确认的执行，余量用于核对旧记录的迟到事件。
    let mut pending = Vec::new();
    let mut acknowledged = Vec::new();
    for candidate in candidates
        .query_map(params![start, end], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(invalid)?
    {
        let (row, id) = candidate.map_err(invalid)?;
        if confirmed.contains_key(&id) {
            acknowledged.push((row, id));
        } else {
            pending.push((row, id));
            if pending.len() == limit {
                break;
            }
        }
    }
    drop(candidates);
    let mut revisions = BTreeMap::new();
    for (row, id) in pending.into_iter().chain(acknowledged) {
        let digest = execution_digest(&connection, "source", &id)?;
        if confirmed
            .get(&id)
            .is_some_and(|digests| digests.contains(&digest))
        {
            continue;
        }
        connection
            .execute("INSERT INTO selected VALUES (?1,?2)", params![row, id])
            .map_err(invalid)?;
        revisions.insert(id, digest);
        if revisions.len() == limit {
            break;
        }
    }
    connection.execute_batch(
        "INSERT OR IGNORE INTO inputs SELECT input_id FROM selected CROSS JOIN source.executerecord USING(id) WHERE input_id IS NOT NULL;
         INSERT OR IGNORE INTO inputs SELECT result_input_id FROM selected CROSS JOIN source.executerecord USING(id) WHERE result_input_id IS NOT NULL;
         INSERT OR IGNORE INTO inputs SELECT id FROM source.execution_input WHERE owner_execution_id IN (SELECT execution_id FROM selected)"
    ).map_err(invalid)?;
    connection
        .execute(
            "CREATE TEMP TABLE window AS SELECT ?1 AS start_us, ?2 AS end_us",
            params![start, end],
        )
        .map_err(invalid)?;
    let tables = super::tables(&connection, "source")?;
    for table in &tables {
        let schema: String = connection
            .query_row(
                "SELECT sql FROM source.sqlite_master WHERE type='table' AND name=?1",
                [table],
                |row| row.get(0),
            )
            .map_err(invalid)?;
        connection.execute_batch(&schema).map_err(invalid)?;
    }
    for table in tables {
        let filter = match table.as_str() {
            "account" | "account_settings" | "portfolio" | "account_change" | "conditional_audit" => "1",
            "account_cash_flow" | "account_income_adjustment" => "occurred_at_us>=(SELECT start_us FROM window) AND occurred_at_us<(SELECT end_us FROM window)",
            "account_cash_flow_revision" => "cash_flow_id IN (SELECT id FROM main.account_cash_flow)",
            "account_manual_quote" | "account_manual_asset" => "observed_at_us>=(SELECT start_us FROM window) AND observed_at_us<(SELECT end_us FROM window)",
            "account_settlement_equity" => "cutoff_us>=(SELECT start_us FROM window) AND cutoff_us<(SELECT end_us FROM window)",
            "account_settlement_fee" => "EXISTS(SELECT 1 FROM source.account_trade t
                WHERE t.account_id=account_settlement_fee.account_id AND t.trade_key=account_settlement_fee.trade_key
                AND (t.execution_id IN (SELECT execution_id FROM selected) OR (t.trade_time_us>=(SELECT start_us FROM window) AND t.trade_time_us<(SELECT end_us FROM window))))",
            "executerecord" => "id IN (SELECT id FROM selected)",
            "account_trade" | "execution_receipt" | "execution_event" | "execution_artifact" | "target_weight_snapshot" =>
                "execution_id IN (SELECT execution_id FROM selected)",
            "execution_input" => "id IN (SELECT id FROM inputs)",
            "execution_input_plan" | "execution_input_symbol" | "execution_input_target" =>
                "input_id IN (SELECT id FROM inputs)",
            "target_weight_snapshot_weight" =>
                "snapshot_id IN (SELECT id FROM source.target_weight_snapshot WHERE execution_id IN (SELECT execution_id FROM selected))",
            "account_asset_snapshot" =>
                "execution_id IN (SELECT execution_id FROM selected)",
            "business_asset_snapshot" =>
                "record_id IN (SELECT id FROM selected) OR input_id IN (SELECT id FROM inputs)
                 OR account_snapshot_id IN (SELECT id FROM source.account_asset_snapshot WHERE execution_id IN (SELECT execution_id FROM selected))",
            "business_asset_position" =>
                "asset_id IN (SELECT asset_id FROM source.business_asset_snapshot
                 WHERE record_id IN (SELECT id FROM selected) OR input_id IN (SELECT id FROM inputs)
                 OR account_snapshot_id IN (SELECT id FROM source.account_asset_snapshot WHERE execution_id IN (SELECT execution_id FROM selected)))",
            table if RECORD_TABLES.contains(&table) => "record_id IN (SELECT id FROM selected)",
            _ => continue,
        };
        let table = super::quote(&table);
        let sql = format!("INSERT INTO main.{table} SELECT * FROM source.{table} WHERE {filter}");
        let result = connection.execute(&sql, []);
        if let Err(error) = result {
            // SQLITE_FULL 可回滚整笔事务，须重新读取一致快照，不能沿用旧摘要。
            if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull)
                && revisions.len() > 1
            {
                drop(connection);
                return payload(database, start, end, confirmed, revisions.len() / 2);
            }
            return Err(invalid(error));
        }
    }
    super::corrections::copy_direct(&connection, start, end)?;
    connection.execute_batch("COMMIT").map_err(invalid)?;
    let missing: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
            [],
            |row| row.get(0),
        )
        .map_err(invalid)?;
    if missing {
        return Err(invalid("迁移记录缺少关联数据"));
    }
    let data = connection
        .serialize(DatabaseName::Main)
        .map_err(invalid)?
        .to_vec();
    Ok(Payload {
        data,
        executions: revisions,
        account: account_digest(&connection)?,
    })
}

pub(super) fn prepare(database: &str, request: &Value) -> Result<Value> {
    let plan = Plan::parse(request)?;
    let now = package::now_us()?;
    let source = super::text(request, "source_id")?;
    let base = files::base(database)?;
    let requester = request["requester"].as_str().unwrap_or_default();
    if !requester.is_empty() {
        files::identity(requester)?;
    }
    let (confirmed_recordings, confirmed_executions, confirmed_account) =
        super::state::confirmed_direct(database, source, requester, &plan)?;
    // 保留期限与最高 ID 只约束确认后的删除，不裁剪可发送的快照。
    let start = plan.start.map_or(0, |t| t.timestamp_micros());
    let end = plan.end.map_or(now, |t| t.timestamp_micros().min(now));
    let (mut entries, recording_stamps) = recordings(&base, start, end, &confirmed_recordings)?;
    let Payload {
        data,
        executions: execution_digests,
        account: account_digest,
    } = payload(database, start, end, &confirmed_executions, BATCH_SIZE)?;
    let (code, _) = package::entries(&package::algorithms(request)?)?;
    let account_digest = if code.is_empty() {
        account_digest
    } else {
        Some(format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&(&account_digest, &code)).map_err(invalid)?)
        ))
    };
    if entries.is_empty()
        && execution_digests.is_empty()
        && (account_digest.is_none() || account_digest == confirmed_account)
    {
        return Ok(json!({"manifest":null}));
    }
    entries.extend(code);
    entries.insert(
        "database.sqlite3".to_owned(),
        Entry {
            size: data.len() as u64,
            sha256: format!("{:x}", Sha256::digest(&data)),
        },
    );
    let batch = uuid::Uuid::new_v4().simple().to_string();
    let manifest = json!(Manifest {
        format: 3,
        batch: batch.clone(),
        source_id: source.to_owned(),
        start: None,
        end: chrono::DateTime::from_timestamp_micros(now)
            .ok_or_else(|| invalid("无效迁移时间"))?
            .to_rfc3339(),
        executions: execution_digests.keys().cloned().collect(),
        execution_digests,
        account_digest,
        recording_stamps,
        requester: requester.to_owned(),
        files: entries
    });
    Manifest::parse(&manifest)?;
    let directory = files::root(database)?.join("outbox").join(batch);
    files::mkdir(&directory)?;
    files::write_json(&directory.join("manifest.json"), &manifest)?;
    Ok(json!({"manifest":manifest,"database":STANDARD.encode(data)}))
}

pub(super) fn file(database: &str, request: &Value) -> Result<Value> {
    let batch = super::text(request, "batch")?;
    let name = super::text(request, "name")?;
    files::identity(batch)?;
    package::validate_name(name)?;
    let value = files::read_json(
        &files::root(database)?
            .join("outbox")
            .join(batch)
            .join("manifest.json"),
    )?;
    let manifest = Manifest::parse(&value)?;
    if manifest.format != 3 || name == "database.sqlite3" || !manifest.files.contains_key(name) {
        return Err(invalid("文件未列在迁移清单"));
    }
    let path = if name.starts_with("code/") {
        package::algorithm_path(request, name)?
    } else {
        files::base(database)?.join(name)
    };
    files::reject_links(&path)?;
    if path.metadata().map_err(invalid)?.len() != manifest.files[name].size {
        return Err(invalid("源文件大小已变化"));
    }
    if name.starts_with("code/") && files::digest(&path)? != manifest.files[name].sha256 {
        return Err(invalid("源算法文件内容已变化"));
    }
    Ok(json!({"path":path}))
}

pub(super) fn receive(database: &str, request: &Value) -> Result<Value> {
    let value = request["manifest"].clone();
    let manifest = Manifest::parse(&value)?;
    if manifest.format != 3 {
        return Err(invalid("无效在线迁移格式"));
    }
    let staging = Path::new(super::text(request, "staging")?);
    for (name, entry) in &manifest.files {
        let path = staging.join(name);
        files::reject_links(&path)?;
        if path.metadata().map_err(invalid)?.len() != entry.size
            || files::digest(&path)? != entry.sha256
        {
            if name != "database.sqlite3" {
                return Ok(json!({"corrupt_recording":name}));
            }
            return Err(invalid("迁移文件校验失败"));
        }
        std::fs::File::open(&path)
            .and_then(|file| file.sync_all())
            .map_err(invalid)?;
        files::sync_directory(path.parent().unwrap())?;
    }
    package::install(
        database,
        staging,
        value,
        manifest,
        request["rebuild"] == true,
    )
}

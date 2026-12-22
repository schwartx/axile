//! 先脱敏快照，再从同一份材料生成明细、CSV 和摘要。校验值按实际写入的字节计算。
use std::{fs::File, io::Write, path::Path};

use axile_storage::server::evidence_json;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

use super::{invalid, logs, privacy::Redactor, report, snapshot::Snapshot, Budget, Error, Result};

const DERIVED: &str = "derived_from_persisted_evidence";
const CONTROL_ROWS: &[(&str, &str, &str)] = &[
    ("control-events", "controls", "account_control_event"),
    (
        "counter-deltas",
        "counters",
        "account_control_counter_delta",
    ),
    ("control-sessions", "sessions", "account_control_session"),
];

struct Writer<'a> {
    zip: ZipWriter<File>,
    budget: &'a mut Budget,
    files: Vec<Value>,
}

fn json_line(mut value: Value) -> Result<Vec<u8>> {
    value.sort_all_objects();
    let mut text = evidence_json(&value).map_err(|_| invalid("证据包含无法序列化的数据"))?;
    text.push('\n');
    Ok(text.into_bytes())
}

impl Writer<'_> {
    // JSONL 按行检查预算和压缩；其余成员整份写入，行数由调用者提供。
    fn member(
        &mut self,
        path: &str,
        source: &str,
        chunks: impl Iterator<Item = Result<Vec<u8>>>,
        rows: impl FnOnce(usize) -> Option<usize>,
    ) -> Result<()> {
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(6))
            .unix_permissions(0o600);
        self.zip
            .start_file(path, options)
            .map_err(Error::internal)?;
        let mut checksum = Sha256::new();
        let mut size = 0;
        let mut count = 0;
        for chunk in chunks {
            let chunk = chunk?;
            self.budget.check(0, chunk.len() as u64)?;
            self.zip.write_all(&chunk).map_err(Error::internal)?;
            checksum.update(&chunk);
            size += chunk.len();
            count += 1;
        }
        self.files.push(json!({
            "path":path,"bytes":size,"sha256":format!("{:x}",checksum.finalize()),
            "source":source,"rows":rows(count),
        }));
        Ok(())
    }

    fn write(
        &mut self,
        path: &str,
        data: Vec<u8>,
        source: &str,
        rows: Option<usize>,
    ) -> Result<()> {
        self.member(path, source, std::iter::once(Ok(data)), |_| rows)
    }

    fn json(&mut self, path: &str, value: Value, source: &str) -> Result<()> {
        let rows = value.as_array().map(Vec::len);
        self.write(path, json_line(value)?, source, rows)
    }

    fn jsonl(
        &mut self,
        path: &str,
        values: impl Iterator<Item = Value>,
        source: &str,
    ) -> Result<()> {
        self.member(path, source, values.map(json_line), Some)
    }

    fn csv(&mut self, path: &str, rows: &[Value], fields: &[&str], source: &str) -> Result<()> {
        self.write(
            path,
            report::csv_bytes(rows, fields)?,
            source,
            Some(rows.len()),
        )
    }

    fn execution(&mut self, item: &mut Value) -> Result<Value> {
        let prefix = format!(
            "executions/{}",
            report::folder(item["key"].as_str().unwrap())
        );
        let (mut report, orders, trades, recon) = report::execution_report(item)?;
        let input = json!({"input_id":item["input_id"],"input":item["input"].take()});
        self.json(
            &format!("{prefix}/input.json"),
            input,
            "execution_input; canonical_business_facts_assembled_view",
        )?;
        for (name,field,source) in [
            ("asset-observations","asset_observations","business_asset_snapshot; business_asset_position; canonical_business_facts_assembled_view"),
            ("intent","intent","execution_receipt"),
            ("record","record","executerecord; canonical_business_facts_assembled_view"),
            ("artifacts","artifacts","execution_artifact; canonical_business_facts_reference_views"),
            ("control-sessions","sessions","account_control_session"),
        ] {
            self.json(&format!("{prefix}/{name}.json"),item[field].take(),source)?;
        }
        self.jsonl(
            &format!("{prefix}/events.jsonl"),
            take_rows(item, "events"),
            "execution_event",
        )?;
        for &(name, field, source) in &CONTROL_ROWS[..2] {
            self.jsonl(
                &format!("{prefix}/{name}.jsonl"),
                take_rows(item, field),
                source,
            )?;
        }
        self.csv(
            &format!("{prefix}/orders.csv"),
            &orders,
            &[
                "symbol",
                "order_id",
                "client_order_id",
                "direction",
                "order_type",
                "price",
                "volume",
                "filled_volume",
                "status",
                "extra",
                "source_path",
                "source_record_id",
            ],
            DERIVED,
        )?;
        self.csv(
            &format!("{prefix}/trades.csv"),
            &trades,
            &[
                "symbol",
                "trade_id",
                "order_id",
                "trade_time",
                "trade_price",
                "trade_volume",
                "trade_value",
                "extra",
                "source_path",
                "source_record_id",
            ],
            DERIVED,
        )?;
        self.csv(
            &format!("{prefix}/reconciliation.csv"),
            &recon,
            &[
                "symbol",
                "status",
                "before",
                "target",
                "after",
                "filled",
                "reached",
                "moved",
                "drift",
                "source_path",
            ],
            DERIVED,
        )?;
        self.write(
            &format!("{prefix}/summary.md"),
            report::execution_markdown(&report, &recon).into_bytes(),
            DERIVED,
            None,
        )?;
        report["path"] = Value::String(prefix);
        Ok(report)
    }
}

fn take_rows<'a>(item: &'a mut Value, field: &str) -> impl Iterator<Item = Value> + 'a {
    item[field]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .map(Value::take)
}

fn clean(item: &mut Value, redactor: &mut Redactor) {
    let folder = report::folder(item["key"].as_str().unwrap());
    let group = if item["context_kind"] == "account_operation" {
        "account_operations"
    } else {
        "executions"
    };
    item["sources"] = redactor.clean(&item["sources"], &format!("$contexts.{folder}.sources"));
    for field in [
        "input",
        "asset_observations",
        "intent",
        "record",
        "events",
        "artifacts",
        "controls",
        "counters",
        "sessions",
    ] {
        item[field] = redactor.clean(&item[field], &format!("{group}.{folder}.{field}"));
    }
}

pub(super) fn build(
    file: File,
    snapshot: Snapshot,
    internal: bool,
    version: &Value,
    log_directory: Option<&Path>,
    budget: &mut Budget,
) -> Result<()> {
    let Snapshot {
        mut data,
        at,
        selection,
        window,
    } = snapshot;
    let account_id = data["account"]["id"].as_i64().unwrap();
    let (logs, log_report) = if let Some(dir) = log_directory {
        let ids = ["executions", "account_operations"]
            .into_iter()
            .flat_map(|group| data[group].as_object().unwrap().values())
            .filter_map(|item| item["execution_id"].as_str().map(str::to_owned))
            .collect();
        logs::collect(dir, account_id, ids, budget)?
    } else {
        (
            Vec::new(),
            json!({"requested":false,"coverage":"not_requested"}),
        )
    };
    let mut account = data["account"].take();
    let name = account["name"].as_str().unwrap();
    let mut redactor = Redactor::new(internal, account_id, name);
    if internal {
        account["name"] = Value::String(redactor.text(name, "$account"));
    } else {
        account["id"] = json!("account-A");
        account["name"] = json!("账户 A");
    }

    let mut writer = Writer {
        zip: ZipWriter::new(file),
        budget,
        files: Vec::new(),
    };
    let mut counts = report::Counts::default();
    let mut reports = Vec::new();
    for item in data["executions"].as_object_mut().unwrap().values_mut() {
        clean(item, &mut redactor);
        report::count_controls(&mut counts, window, item);
        reports.push(writer.execution(item)?);
    }

    let operations = data["account_operations"].as_object_mut().unwrap();
    let operation_count = operations.len();
    let index = "account-operations/contexts.jsonl";
    let contexts = operations.values_mut().map(|item| {
        clean(item, &mut redactor);
        report::count_controls(&mut counts, window, item);
        report::account_operation_report(item)
    });
    writer.jsonl(index, contexts, "derived_from_persisted_account_control")?;
    for &(name, field, source) in CONTROL_ROWS {
        let rows = operations
            .values_mut()
            .flat_map(|item| take_rows(item, field));
        writer.jsonl(&format!("account-operations/{name}.jsonl"), rows, source)?;
    }

    let account_name = redactor.text(account["name"].as_str().unwrap(), "$account");
    let summary = report::index_markdown(&selection, &at, &reports, &account_name, operation_count);
    writer.write("summary.md", summary.into_bytes(), DERIVED, None)?;
    writer.csv(
        "executions.csv",
        &reports,
        &[
            "execution_id",
            "key",
            "context_kind",
            "sources",
            "task_status",
            "output_status",
            "business_outcome",
            "created_at",
            "finished_at",
            "orders",
            "trades",
            "coverage",
            "path",
        ],
        DERIVED,
    )?;
    writer.csv(
        "control-summary.csv",
        &report::control_summary(counts),
        &[
            "control_date",
            "operation",
            "decision",
            "outcome",
            "counted",
            "events",
        ],
        "account_control_event; window_only",
    )?;

    if log_report["requested"] == true {
        let rows = logs
            .into_iter()
            .enumerate()
            .map(|(i, row)| redactor.clean(&row, &format!("$logs[{i}]")));
        writer.jsonl("logs.jsonl", rows, "application_log; independent_capture")?;
    }
    let manifest = json!({
        "schema_version":3,
        "export_id":Uuid::new_v4().simple().to_string(),
        "exporter":{"axile_version":version},
        "account":account,
        "snapshot_at":at,
        "selection":selection,
        "database":{
            "read_complete":true,"consistency":"single_explicit_read_transaction",
            "source_counts":data["source_counts"],
        },
        "logs":log_report,
        "executions":reports,
        "account_operations":{"count":operation_count,"index":index},
        "redaction":redactor.describe(),
        "files":writer.files,
        "limitations":[
            "audit_delivery_is_best_effort",
            "execution_success_does_not_prove_fill_or_final_position",
            "orders_are_execution_scoped_not_current_account_inventory",
            "historical_execution_version_unknown_without_environment_snapshot",
        ],
    });
    writer.json("manifest.json", manifest, "export_manifest")?;
    writer.zip.finish().map_err(Error::internal)?;
    writer.budget.check(0, 0)
}

//! 先脱敏快照，再从同一份材料生成明细、CSV 和摘要。校验值按实际写入的字节计算。
use std::{fs::File, io::Write, path::Path};

use axile_storage::server::evidence_json;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

use super::{invalid, privacy::Redactor, report, snapshot::Snapshot, Budget, Error, Result};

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

    fn trace(
        &mut self,
        db: &rusqlite::Connection,
        account: i64,
        run: &str,
        key: &str,
        catalog: &mut super::super::trace::Catalog,
    ) -> Result<Value> {
        let Ok(selection) =
            super::super::trace::Selection::load(db, account, run, super::MAX_ROWS as usize)
        else {
            return Ok(json!({"execution_id":run,"coverage":"unavailable"}));
        };
        let mut missing = selection.missing;
        // References and compact Context ids are local to a process. Never
        // concatenate chunks from distinct instances into a single frame.
        let mut by_instance = std::collections::BTreeMap::new();
        for (stream, pos) in &selection.chunks {
            if let Some(id) = super::super::trace::instance(stream) {
                by_instance
                    .entry(id)
                    .or_insert_with(Vec::new)
                    .push((stream, *pos));
            } else {
                missing += 1;
            }
        }
        if by_instance.is_empty() {
            return Ok(json!({"execution_id":run,"coverage":"unavailable","missing":missing}));
        }
        let before = catalog.omitted;
        let prefix = format!("executions/{}", report::folder(key));
        let multiple = by_instance.len() > 1;
        let mut files = Vec::new();
        for (id, blocks) in by_instance {
            let path = if multiple {
                format!("{prefix}/trace/{id}/trace.bin")
            } else {
                format!("{prefix}/trace.bin")
            };
            let chunks = blocks.into_iter().map(|(stream, pos)| {
                match selection.extract(db, stream, pos, &mut missing, catalog, false) {
                    Ok(mut part) => {
                        part.drain(..axile_trace::MAGIC4.len());
                        Ok(part)
                    }
                    Err(_) => {
                        missing += 1;
                        Ok(vec![0])
                    }
                }
            });
            self.member(
                &path,
                "trace.sqlite3; AXTRACE4",
                std::iter::once(Ok(axile_trace::MAGIC4.to_vec())).chain(chunks),
                |_| None,
            )?;
            files.push(json!({"instance":id,"path":path}));
        }
        let omitted = catalog.omitted - before;
        let incomplete = missing > 0
            || omitted > 0
            || selection.uncertain
            || selection.evicted
            || selection.pending
            || selection.lost;
        Ok(json!({
            "execution_id":run,"path":(!multiple).then(||&files[0]["path"]),"files":files,"missing":missing,"unmapped":omitted,
            "instance_gap_or_pending":selection.uncertain || selection.pending,"evicted":selection.evicted,"lost":selection.lost,
            "coverage":if incomplete {"incomplete"} else {"best_effort"}
        }))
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
    mut catalog: Option<super::super::trace::Catalog>,
    trace_root: Option<&Path>,
    budget: &mut Budget,
) -> Result<()> {
    let Snapshot {
        mut data,
        at,
        selection,
        window,
    } = snapshot;
    let account_id = data["account"]["id"].as_i64().unwrap();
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
    let trace_db = if internal {
        // A missing or damaged diagnostics database must not prevent a
        // verified export of the ledger. The manifest reports unavailable.
        trace_root.and_then(|root| super::super::trace::snapshot(root).ok().flatten())
    } else {
        None
    };
    let mut traces = Vec::new();
    let mut counts = report::Counts::default();
    let mut reports = Vec::new();
    for item in data["executions"].as_object_mut().unwrap().values_mut() {
        if let (Some(db), Some(run), Some(catalog)) =
            (&trace_db, item["execution_id"].as_str(), catalog.as_mut())
        {
            traces.push(writer.trace(
                db,
                account_id,
                run,
                item["key"].as_str().unwrap(),
                catalog,
            )?);
        }
        clean(item, &mut redactor);
        report::count_controls(&mut counts, window, item);
        reports.push(writer.execution(item)?);
    }

    let trace_coverage = if !internal {
        "excluded"
    } else if traces.is_empty() || traces.iter().all(|t| t["coverage"] == "unavailable") {
        "unavailable"
    } else if traces.iter().any(|t| t["coverage"] != "best_effort") {
        "incomplete"
    } else {
        "best_effort"
    };
    drop(trace_db);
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
        "trace":{"coverage":trace_coverage,"items":traces},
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

//! 每次操作只写一份持久化事实。Trace 独立取样，按进程实例保留局部编号的边界。
use std::{collections::BTreeMap, fs::File, io::Write, path::Path};

use axile_storage::server::evidence_json;
use rusqlite::Connection;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

use super::super::{trace, App};
use super::{invalid, privacy::Redactor, snapshot::Snapshot, Budget, Error, Result};

struct Writer<'a> {
    zip: ZipWriter<File>,
    budget: &'a mut Budget,
    files: Vec<Value>,
}

fn folder(key: &str) -> String {
    if (1..=96).contains(&key.len())
        && key
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    {
        return key.to_owned();
    }
    format!("~{:x}", Sha256::digest(key.as_bytes()))
}

impl<'a> Writer<'a> {
    fn new(file: File, budget: &'a mut Budget) -> Self {
        Self {
            zip: ZipWriter::new(file),
            budget,
            files: Vec::new(),
        }
    }

    fn member(&mut self, path: &str, chunks: impl IntoIterator<Item = Vec<u8>>) -> Result<()> {
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(6))
            .unix_permissions(0o600);
        self.zip
            .start_file(path, options)
            .map_err(Error::internal)?;
        let mut checksum = Sha256::new();
        let mut size = 0;
        for chunk in chunks {
            self.budget.check(0, chunk.len() as u64)?;
            self.zip.write_all(&chunk).map_err(Error::internal)?;
            checksum.update(&chunk);
            size += chunk.len();
        }
        self.files.push(json!({
            "path":path,"bytes":size,"sha256":format!("{:x}",checksum.finalize()),
        }));
        Ok(())
    }

    fn json(&mut self, path: &str, mut value: Value) -> Result<()> {
        value.sort_all_objects();
        let mut text = evidence_json(&value).map_err(|_| invalid("证据包含无法序列化的数据"))?;
        text.push('\n');
        self.member(path, [text.into_bytes()])
    }

    fn trace(
        &mut self,
        db: &Connection,
        selection: trace::Selection,
        run: &str,
        prefix: &str,
        catalog: &mut trace::Catalog,
    ) -> Result<Value> {
        let mut missing = selection.missing;
        let mut by_instance = BTreeMap::new();
        for (stream, pos) in &selection.chunks {
            if let Some(id) = trace::instance(stream) {
                by_instance
                    .entry(id)
                    .or_insert_with(Vec::new)
                    .push((stream, *pos));
            } else {
                missing += 1;
            }
        }
        let multiple = by_instance.len() > 1;
        let mut files = Vec::new();
        for (id, blocks) in by_instance {
            let path = if multiple {
                format!("{prefix}trace/{id}/trace.bin")
            } else {
                format!("{prefix}trace.bin")
            };
            let chunks = blocks.into_iter().map(|(stream, pos)| {
                match selection.extract(db, stream, pos, &mut missing, catalog) {
                    Ok(mut part) => {
                        part.drain(..axile_trace::MAGIC4.len());
                        part
                    }
                    Err(_) => {
                        missing += 1;
                        vec![0]
                    }
                }
            });
            self.member(
                &path,
                std::iter::once(axile_trace::MAGIC4.to_vec()).chain(chunks),
            )?;
            files.push(json!({"instance":id,"path":path}));
        }
        let (builds, unmapped, python_omitted) = catalog.take_coverage();
        let incomplete = missing > 0
            || unmapped > 0
            || selection.uncertain
            || selection.evicted
            || selection.pending
            || selection.lost;
        let coverage = if files.is_empty() {
            "unavailable"
        } else if incomplete {
            "incomplete"
        } else {
            "best_effort"
        };
        Ok(json!({
            "run_id":run,"files":files,"builds":builds,"missing":missing,"unmapped":unmapped,
            "python_exception_omitted":python_omitted,"instance_gap":selection.uncertain,
            "pending":selection.pending,"evicted":selection.evicted,"lost":selection.lost,
            "coverage":coverage
        }))
    }

    fn finish(
        mut self,
        app: &App,
        mut manifest: Value,
        traces: Vec<Value>,
        python: bool,
    ) -> Result<()> {
        let coverage = if manifest["redaction"]["profile"] == "shareable" {
            "excluded"
        } else if traces.iter().all(|t| t["coverage"] == "unavailable") {
            "unavailable"
        } else if traces.iter().any(|t| t["coverage"] != "best_effort") {
            "incomplete"
        } else {
            "best_effort"
        };
        manifest["schema_version"] = json!(4);
        manifest["export_id"] = json!(Uuid::new_v4().simple().to_string());
        manifest["exporter"] = json!({
            "axile_version":app.config["version"], "core_build":crate::runtime::trace::BUILD,
        });
        manifest["trace"] = json!({
            "coverage":coverage,"items":traces,
            "python_exception": if python {"authorized"} else {"excluded_without_consent"},
        });
        manifest["files"] = Value::Array(std::mem::take(&mut self.files));
        self.json("manifest.json", manifest)?;
        self.zip.finish().map_err(Error::internal)?;
        self.budget.check(0, 0)
    }
}

fn facts(item: &mut Value, path: &str, redactor: &mut Redactor) -> (Value, Value) {
    let mut index = json!({
        "key":item["key"],"execution_id":item["execution_id"],"context_kind":item["context_kind"],
        "sources":redactor.clean(&item["sources"], &format!("{path}.sources")),
        "selection_reasons":item["selection_reasons"],"facts":path,
    });
    let mut facts = json!({});
    if item["context_kind"] == "execution" {
        let status = item["intent"]["status"]
            .as_str()
            .or_else(|| item["record"]["result"]["task_status"].as_str());
        index["in_flight"] = json!(status.map(|s| matches!(s, "RUNNING" | "TERMINATING")));
        let mut missing = ["input", "intent", "record", "events", "artifacts"]
            .into_iter()
            .filter(|field| {
                item[*field].is_null()
                    || matches!(*field, "events" | "artifacts")
                        && item[*field].as_array().is_some_and(Vec::is_empty)
            })
            .collect::<Vec<_>>();
        for path in ["/before_account_assets", "/after_account_assets"] {
            if !item["asset_observations"]
                .as_array()
                .expect("observations")
                .iter()
                .any(|row| row["fact_path"] == path)
            {
                missing.push(path);
            }
        }
        index["missing"] = json!(missing);
        facts["input_id"] = item["input_id"].take();
    }
    for field in [
        "input",
        "asset_observations",
        "intent",
        "record",
        "trades",
        "events",
        "artifacts",
        "controls",
        "counters",
        "sessions",
        "prior_counters",
    ] {
        let value = &item[field];
        if !value.is_null() && (field == "input" || !value.as_array().is_some_and(Vec::is_empty)) {
            facts[field] = redactor.clean(value, &format!("{path}.{field}"));
        }
    }
    (index, facts)
}

pub(super) fn business(
    app: &App,
    file: File,
    snapshot: Snapshot,
    internal: bool,
    python: bool,
    budget: &mut Budget,
) -> Result<()> {
    let Snapshot {
        mut data,
        at,
        selection,
    } = snapshot;
    let mut account = data["account"].take();
    let account_id = account["id"].as_i64().unwrap();
    let name = account["name"].as_str().unwrap();
    let mut redactor = Redactor::new(internal, account_id, name);
    if internal {
        account["name"] = Value::String(redactor.text(name, "$account"));
    } else {
        account["id"] = json!("account-A");
        account["name"] = json!("账户 A");
    }
    let mut writer = Writer::new(file, budget);
    // 业务库已核验归属并结束读事务。诊断库不可读时仍交付已核验的材料。
    let db = app.config["trace_root"]
        .as_str()
        .filter(|_| internal)
        .and_then(|root| trace::snapshot(Path::new(root)).ok().flatten());
    let mut catalog = internal.then(|| trace::Catalog::evidence(app, python));
    let single = selection["basis"] == "explicit_execution";
    let mut manifest = json!({
        "account":account,"snapshot_at":at,"selection":selection,
        "database":{"read_complete":true,"consistency":"single_explicit_read_transaction",
            "source_counts":data["source_counts"]},
        "limitations":["audit_delivery_is_best_effort","trade_time_is_not_first_observation_time",
            "trace_is_a_separate_snapshot"],
    });
    let mut traces = Vec::new();
    for (group, directory) in [
        ("executions", "executions"),
        ("account_operations", "account-operations"),
    ] {
        let mut entries = Vec::new();
        for item in data[group].as_object_mut().unwrap().values_mut() {
            writer.budget.check(0, 0)?;
            let prefix = if single {
                String::new()
            } else {
                format!("{directory}/{}/", folder(item["key"].as_str().unwrap()))
            };
            if let (Some(catalog), Some(run)) = (catalog.as_mut(), item["execution_id"].as_str()) {
                let selected = db.as_ref().and_then(|db| {
                    trace::Selection::load(db, account_id, run, super::MAX_ROWS as usize)
                        .ok()
                        .map(|s| (db, s))
                });
                traces.push(match selected {
                    Some((db, selection)) => writer.trace(db, selection, run, &prefix, catalog)?,
                    None => json!({"run_id":run,"coverage":"unavailable","files":[]}),
                });
            }
            let path = format!("{prefix}facts.json");
            let (index, facts) = facts(item, &path, &mut redactor);
            writer.json(&path, facts)?;
            entries.push(index);
        }
        manifest[group] = Value::Array(entries);
    }
    drop(db);
    manifest["redaction"] = redactor.describe();
    writer.finish(app, manifest, traces, python)
}

pub(super) fn operation(
    app: &App,
    file: File,
    account: i64,
    run: &str,
    python: bool,
    budget: &mut Budget,
) -> Result<()> {
    let at = super::super::now();
    let root = Path::new(app.config["trace_root"].as_str().unwrap());
    let unavailable = || Error::new(503, "诊断归档暂不可用");
    // 验证结束的通知可以早于子进程的异步补采。下载时一并采集父子进程；
    // 个别流不可读仍可交付已归档部分。
    let collection_failed = trace::archive(root, None).is_err();
    budget.check(0, 0)?;
    let db = trace::snapshot(root)
        .map_err(|_| unavailable())?
        .ok_or_else(unavailable)?;
    let selection = trace::Selection::load(&db, account, run, super::MAX_ROWS as usize)
        .map_err(|_| unavailable())?;
    if selection.chunks.is_empty() && !selection.evicted {
        return Err(Error::new(404, "未找到该操作的诊断记录"));
    }
    let mut writer = Writer::new(file, budget);
    let mut catalog = trace::Catalog::evidence(app, python);
    let mut item = writer.trace(&db, selection, run, "", &mut catalog)?;
    if collection_failed {
        item["collection_failed"] = json!(true);
        item["coverage"] = json!("incomplete");
    }
    drop(db);
    let manifest = json!({
        "snapshot_at":at,"selection":{"basis":"diagnostic_operation","run_id":run},
        "account":{"id":account},"redaction":{"version":1,"profile":"internal"},
    });
    writer.finish(app, manifest, vec![item], python)
}

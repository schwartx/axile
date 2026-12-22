//! Only the pinned execution and commit may select an indexed block.
use super::*;
use crate::{identifier, ReadBudget, LAYOUT};

pub(crate) const METADATA_BYTES: usize = 256 * 1024;

fn manifest(db: &Connection, execution: &Value, generation: Value) -> ReplayResult<Value> {
    let mut recordings = lookup(db, "execution_recordings", vec![execution.clone()])?;
    if recordings.len() > 64 {
        return Err(reject("MANIFEST_BUDGET", 413));
    }
    let mut bytes = 256;
    for row in &mut recordings {
        let recording = row["id"]
            .as_str()
            .ok_or_else(|| failure("INDEX", "invalid recording"))?;
        let source = Source {
            db,
            recording,
            through: index_integer(row, "seq")?,
            cutoff: 0,
        };
        let start = source.one("recording_start", [])?;
        let streams = source.rows("recording_streams", [json!(source.through)])?;
        let symbols = source.rows("recording_symbols", [json!(source.through)])?;
        row["context"] = serde_json::from_str(row["context"].as_str().unwrap_or("{}"))
            .map_err(|e| failure("INDEX", e.to_string()))?;
        row["start_us"] = start.map_or(Value::Null, |r| r["first_time"].clone());
        row["streams"] = Value::Array(streams);
        row["symbols_more"] = json!(symbols.len() > 128);
        row["symbols"] = Value::Array(
            symbols
                .into_iter()
                .take(128)
                .map(|mut r| r["symbol"].take())
                .collect(),
        );
        bytes += row_bytes(row);
        if bytes > METADATA_BYTES {
            return Err(reject("METADATA_BUDGET", 413));
        }
    }
    Ok(json!({"schema_version":2, "index_generation":generation, "recordings":recordings}))
}

impl Source<'_> {
    fn frozen_blocks(&self, request: &Value) -> ReplayResult<Value> {
        if request["operation"] == "block" {
            let id = integer(&request["block"], 1, JS_SAFE as i64)
                .map_err(|_| reject("BLOCK_INVALID", 422))?;
            return self
                .one("frozen_block", [json!(id), json!(self.through)])?
                .ok_or_else(|| reject("BLOCK_INVALID", 409));
        }
        let ids = request["blocks"]
            .as_array()
            .filter(|a| (1..=BLOCKS).contains(&a.len()))
            .ok_or_else(|| reject("BLOCK_BATCH", 422))?;
        let mut seen = BTreeSet::new();
        for id in ids {
            if !seen.insert(integer(id, 1, u32::MAX as i64)?) {
                return Err(reject("BLOCK_BATCH", 422));
            }
        }
        let rows = self.rows(
            "frozen_blocks",
            ids.iter().cloned().chain([json!(self.through)]),
        )?;
        let mut by_id = rows
            .into_iter()
            .map(|r| Ok((index_integer(&r, "id")?, r)))
            .collect::<ReplayResult<BTreeMap<_, _>>>()?;
        let mut result = Vec::with_capacity(ids.len());
        let mut bytes = 0;
        for id in ids {
            let row = by_id
                .remove(&integer(id, 1, u32::MAX as i64)?)
                .ok_or_else(|| reject("BLOCK_INVALID", 409))?;
            bytes += integer(&row["length"], 1, BLOCK_BYTES as i64)
                .map_err(|_| reject("BLOCK_BATCH", 413))?;
            if bytes > BLOCK_BYTES as i64 {
                return Err(reject("BLOCK_BATCH", 413));
            }
            result.push(row);
        }
        Ok(Value::Array(result))
    }
}

pub(crate) fn metadata(
    db: &Connection,
    request: &Value,
    budget: &ReadBudget,
) -> ReplayResult<Value> {
    let layout = lookup(db, "layout", vec![])?;
    if !layout.first().is_some_and(|r| r["value"] == LAYOUT) {
        return Err(reject("INDEX_REBUILD_REQUIRED", 409));
    }
    let generation = lookup(db, "generation", vec![])?
        .pop()
        .ok_or_else(|| failure("INDEX", "missing generation"))?["value"]
        .take();
    let operation = request["operation"].as_str().unwrap_or("");
    let execution = &request["execution_id"];
    if operation == "manifest" {
        return manifest(db, execution, generation);
    }
    if request["index_generation"] != generation {
        return Err(reject("INDEX_GENERATION", 409));
    }
    let recording = request["recording"].as_str().unwrap_or("");
    identifier(recording).map_err(|_| reject("SOURCE_VIEW", 422))?;
    let row = lookup(
        db,
        "execution_recording",
        vec![json!(recording), json!(recording), execution.clone()],
    )?
    .pop()
    .ok_or_else(|| reject("SOURCE_VIEW", 409))?;
    let through = integer(&request["through_seq"], 0, index_integer(&row, "seq")?)
        .map_err(|_| reject("SOURCE_VIEW", 409))?;
    let commit = request["commit_id"]
        .as_str()
        .filter(|s| s.len() == 64)
        .ok_or_else(|| reject("SOURCE_COMMIT", 422))?;
    let mut source = Source {
        db,
        recording,
        through,
        cutoff: through,
    };
    let frozen = source
        .one("committed_view", [json!(commit)])?
        .filter(|r| r["seq"] == through)
        .ok_or_else(|| reject("SOURCE_COMMIT", 409))?;
    let mut result = match operation {
        "block" | "blocks" => return source.frozen_blocks(request),
        "plan" => source.plan(request, index_integer(&frozen, "watermark")?, budget)?,
        "display-blocks" => source.display(request, true)?,
        "business-blocks" | "range-blocks" => {
            source.cutoff = integer(&request["cutoff_seq"], 0, through)?;
            if operation == "business-blocks" {
                source.display(request, false)?
            } else {
                source.range(request, budget)?
            }
        }
        name if name.starts_with("market-") => {
            source.cutoff = integer(&request["cutoff_seq"], 0, through)?;
            source.market(request)?
        }
        _ => Value::Object(locations(db, request)?),
    };
    result["index_generation"] = generation;
    result["recording_id"] = json!(recording);
    result["through_seq"] = json!(through);
    result["commit_id"] = json!(commit);
    Ok(result)
}

//! Identity, dependency and block pages over one frozen replay index snapshot.

mod market;
mod metadata;
mod range;
mod seek;
pub(crate) use metadata::{metadata, METADATA_BYTES};

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{types::Value as Sql, Connection};
use serde_json::{json, Map, Value};

use crate::common::{failure, ReplayResult, JS_SAFE};
use crate::read::lookup_rows;
use crate::ReplayError;

const PAGE: usize = 8;
const DEPENDENCIES: usize = 128;
const BLOCKS: usize = 128;
const MEMBER_BYTES: usize = 64 * 1024;
const BLOCK_BYTES: usize = 1024 * 1024;

fn reject(code: &str, status: u16) -> ReplayError {
    failure(code, status.to_string())
}

fn integer(value: &Value, min: i64, max: i64) -> ReplayResult<i64> {
    value
        .as_i64()
        .filter(|&v| min <= v && v <= max)
        .ok_or_else(|| reject("CURSOR_INVALID", 422))
}

fn optional_integer(
    request: &Value,
    field: &str,
    default: i64,
    min: i64,
    max: i64,
) -> ReplayResult<i64> {
    request
        .get(field)
        .map_or(Ok(default), |value| integer(value, min, max))
}

fn after(request: &Value) -> ReplayResult<(i64, i64)> {
    let Some(value) = request.get("after") else {
        return Ok((0, 0));
    };
    let pair = value
        .as_array()
        .filter(|v| v.len() == 2)
        .ok_or_else(|| reject("CURSOR_INVALID", 422))?;
    Ok((
        integer(&pair[0], 0, JS_SAFE as i64)?,
        integer(&pair[1], 0, JS_SAFE as i64)?,
    ))
}

fn index_integer(row: &Value, field: &str) -> ReplayResult<i64> {
    row[field]
        .as_i64()
        .ok_or_else(|| failure("INDEX", "invalid replay index integer"))
}

fn key_part(row: &Value, index: usize) -> ReplayResult<String> {
    let key = row["key"]
        .as_str()
        .ok_or_else(|| failure("INDEX", "invalid replay index key"))?;
    let parts: Value = serde_json::from_str(key).map_err(|e| failure("INDEX", e.to_string()))?;
    parts[index]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| failure("INDEX", "invalid replay index key"))
}

fn row_bytes(row: &Value) -> usize {
    // The existing per-entry budget includes the default Python JSON separator spaces.
    fn spaces(value: &Value) -> usize {
        match value {
            Value::Object(map) => {
                map.len() + map.len().saturating_sub(1) + map.values().map(spaces).sum::<usize>()
            }
            Value::Array(items) => {
                items.len().saturating_sub(1) + items.iter().map(spaces).sum::<usize>()
            }
            _ => 0,
        }
    }
    serde_json::to_vec(row).expect("index row serializes").len() + spaces(row)
}

struct Source<'a> {
    db: &'a Connection,
    recording: &'a str,
    through: i64,
    cutoff: i64,
}

struct BlockPage {
    stream: i64,
    after: i64,
    start: i64,
    bytes: i64,
    size: usize,
}

type Scope = (String, String);

fn lookup(db: &Connection, name: &str, params: Vec<Value>) -> ReplayResult<Vec<Value>> {
    let (columns, rows) = lookup_rows(db, name, params)?;
    rows.into_iter()
        .map(|row| {
            let values = row.into_iter().map(|value| match value {
                Sql::Null => Ok(Value::Null),
                Sql::Integer(v) => Ok(json!(v)),
                Sql::Real(v) => Ok(json!(v)),
                Sql::Text(v) => Ok(Value::String(v)),
                Sql::Blob(_) => Err(failure("INDEX", "unexpected binary value in replay page")),
            });
            Ok(Value::Object(
                columns
                    .iter()
                    .cloned()
                    .zip(values)
                    .map(|(key, value)| Ok((key, value?)))
                    .collect::<ReplayResult<_>>()?,
            ))
        })
        .collect()
}

impl Source<'_> {
    fn rows(&self, name: &str, tail: impl IntoIterator<Item = Value>) -> ReplayResult<Vec<Value>> {
        lookup(
            self.db,
            name,
            std::iter::once(json!(self.recording)).chain(tail).collect(),
        )
    }

    fn one(
        &self,
        name: &str,
        tail: impl IntoIterator<Item = Value>,
    ) -> ReplayResult<Option<Value>> {
        Ok(self.rows(name, tail)?.into_iter().next())
    }

    fn ids(
        &self,
        name: &str,
        column: &str,
        tail: impl IntoIterator<Item = Value>,
    ) -> ReplayResult<Vec<i64>> {
        self.rows(name, tail)?
            .iter()
            .map(|row| index_integer(row, column))
            .collect()
    }

    fn subjects(&self, request: &Value) -> ReplayResult<Vec<Value>> {
        let ids = request["objects"]
            .as_array()
            .filter(|ids| (1..=DEPENDENCIES).contains(&ids.len()))
            .ok_or_else(|| reject("OBJECT_BUDGET", 422))?;
        let ids = ids
            .iter()
            .map(|id| integer(id, 1, JS_SAFE as i64))
            .collect::<ReplayResult<Vec<_>>>()?;
        if ids.iter().collect::<BTreeSet<_>>().len() != ids.len() {
            return Err(reject("OBJECT_BUDGET", 422));
        }
        self.subject_rows(&ids)
    }

    fn subject_rows(&self, ids: &[i64]) -> ReplayResult<Vec<Value>> {
        let mut rows = self
            .rows(
                "subjects",
                ids.iter().map(|id| json!(id)).chain([json!(self.through)]),
            )?
            .into_iter()
            .map(|row| Ok((index_integer(&row, "id")?, row)))
            .collect::<ReplayResult<BTreeMap<_, _>>>()?;
        ids.iter()
            .map(|id| rows.remove(id).ok_or_else(|| reject("OBJECT_INVALID", 409)))
            .collect()
    }

    fn scopes(subjects: &[Value]) -> ReplayResult<Vec<Scope>> {
        let mut scopes = BTreeSet::new();
        for subject in subjects {
            let topics: &[&str] = match subject["kind"].as_str() {
                Some("order") => &["/order_set", "/connection"],
                Some("position") => &["/account_observation", "/connection", "/capture"],
                _ => continue,
            };
            let symbol = key_part(subject, 0)?;
            for topic in topics {
                scopes.insert((topic.to_string(), String::new()));
                scopes.insert((topic.to_string(), symbol.clone()));
            }
        }
        Ok(scopes.into_iter().collect())
    }

    fn stream_ids(&self, name: &str, tail: &[Value]) -> ReplayResult<Vec<i64>> {
        let mut cursor = -1;
        let mut streams = Vec::new();
        for _ in 0..129 {
            let Some(row) = self.one(name, tail.iter().cloned().chain([json!(cursor)]))? else {
                break;
            };
            cursor = index_integer(&row, "stream")?;
            if index_integer(&row, "first_seq")? <= self.cutoff {
                streams.push(cursor);
            }
        }
        Ok(streams)
    }

    fn since(&self, request: &Value) -> ReplayResult<i64> {
        optional_integer(request, "after_seq", 0, 0, self.cutoff)
    }

    fn objects(&self, request: &Value) -> ReplayResult<Value> {
        let limit =
            optional_integer(request, "limit", PAGE as i64, 1, DEPENDENCIES as i64)? as usize;
        let kind = request["kind"].as_str().unwrap_or("");
        let trade = matches!(kind, "trade" | "weak_trade");
        if limit > PAGE && !trade {
            return Err(reject("OBJECT_BUDGET", 422));
        }
        if !matches!(
            kind,
            "trade" | "weak_trade" | "command" | "order" | "position" | "execution"
        ) {
            return Err(reject("OBJECT_KIND", 422));
        }
        let (seq, identity) = after(request)?;
        let params = [
            json!(kind),
            json!(seq),
            json!(identity),
            json!(self.cutoff),
            json!(limit + 1),
        ];
        if request["planning"] == true && trade {
            let rows = self.rows("identity_plan", params)?;
            let ids: Vec<_> = rows
                .iter()
                .take(limit)
                .map(|row| json!([row["first_seq"], row["id"]]))
                .collect();
            let next = (rows.len() > limit).then(|| &ids[limit - 1]);
            return Ok(json!({"ids":ids,"next":next}));
        }
        let rows = self.rows("identities", params)?;
        let total = rows.len();
        let mut page = Vec::new();
        let mut size = 0;
        for mut row in rows.into_iter().take(limit) {
            size += row_bytes(&row);
            if !page.is_empty() && size > MEMBER_BYTES {
                break;
            }
            if kind == "order" {
                let symbol = key_part(&row, 0)?;
                let start = self.one("symbol_start", [json!(symbol)])?;
                row["aux"] = json!({"symbol_first_seq":start.map(|row| row["first_seq"].clone())});
            }
            page.push(row);
        }
        let next = (total > page.len()).then(|| {
            let last = page.last().expect("nonempty page");
            json!([last["first_seq"], last["id"]])
        });
        if limit > PAGE && trade {
            let ids: Vec<_> = page
                .iter()
                .map(|row| json!([row["first_seq"], row["id"]]))
                .collect();
            let keys: Vec<_> = page.iter().map(|row| &row["key"]).collect();
            return Ok(json!({"ids":ids,"keys":keys,"next":next}));
        }
        Ok(json!({"subjects":page,"next":next}))
    }

    fn commands(&self, request: &Value) -> ReplayResult<Value> {
        let limit =
            optional_integer(request, "limit", PAGE as i64, 1, DEPENDENCIES as i64)? as usize;
        let (seq, id) = after(request)?;
        let mut keys = BTreeSet::new();
        if request.get("objects").is_some() {
            for subject in self.subjects(request)? {
                match subject["kind"].as_str() {
                    Some("order") => {
                        keys.insert(key_part(&subject, 1)?);
                    }
                    Some("trade" | "weak_trade") => {
                        let mentions = self.rows(
                            "order_mentions",
                            [
                                subject["id"].clone(),
                                json!(self.recording),
                                subject["id"].clone(),
                                json!(self.cutoff),
                                json!(PAGE + 1),
                            ],
                        )?;
                        if mentions.len() > PAGE {
                            return Err(reject("IDENTITY_CONFLICT", 409));
                        }
                        for row in mentions {
                            let id = row["order_id"]
                                .as_str()
                                .ok_or_else(|| failure("INDEX", "invalid order id"))?;
                            keys.insert(id.to_owned());
                        }
                    }
                    _ => return Err(reject("OBJECT_KIND", 422)),
                }
            }
        } else {
            let values = request["order_ids"]
                .as_array()
                .filter(|k| (1..=PAGE).contains(&k.len()))
                .ok_or_else(|| reject("OBJECT_BUDGET", 422))?;
            for key in values {
                let key = key
                    .as_str()
                    .filter(|k| !k.is_empty() && k.chars().count() <= 4096)
                    .ok_or_else(|| reject("OBJECT_BUDGET", 422))?;
                keys.insert(key.to_owned());
            }
        }
        let mut candidates = BTreeSet::new();
        for key in keys {
            for row in self.rows(
                "order_commands",
                [
                    json!(key),
                    json!(seq),
                    json!(id),
                    json!(self.cutoff),
                    json!(limit + 1),
                ],
            )? {
                candidates.insert((
                    index_integer(&row, "first_seq")?,
                    index_integer(&row, "object")?,
                ));
            }
        }
        let mut seen = BTreeSet::new();
        let selected: Vec<_> = candidates
            .iter()
            .take(limit)
            .map(|pair| pair.1)
            .filter(|id| seen.insert(*id))
            .collect();
        let mut page = Vec::new();
        let mut size = 0;
        let mut included = BTreeSet::new();
        if !selected.is_empty() {
            for row in self.subject_rows(&selected)? {
                size += row_bytes(&row);
                if !page.is_empty() && size > MEMBER_BYTES {
                    break;
                }
                included.insert(index_integer(&row, "id")?);
                page.push(row);
            }
        }
        let consumed: Vec<_> = candidates
            .iter()
            .take(limit)
            .take_while(|pair| included.contains(&pair.1))
            .collect();
        let next = if candidates.len() > consumed.len() {
            consumed.last().copied()
        } else {
            None
        };
        Ok(json!({"subjects":page,"next":next}))
    }

    fn members(&self, request: &Value) -> ReplayResult<Value> {
        let seq = integer(&request["proof_seq"], 1, self.cutoff)?;
        let row = request["row"]
            .as_i64()
            .filter(|&v| (-1..=16_384).contains(&v))
            .ok_or_else(|| reject("PROOF_INVALID", 422))?;
        let proof = self
            .one("proof", [json!(seq), json!(row)])?
            .ok_or_else(|| reject("PROOF_UNPUBLISHED", 409))?;
        let mut positions = Vec::new();
        if request.get("objects").is_some() {
            for subject in self.subjects(request)? {
                positions.push(if subject["kind"] == "trade" {
                    self.one(
                        "proof_member",
                        [json!(seq), json!(row), subject["id"].clone()],
                    )?
                    .map(|member| member["position"].clone())
                } else {
                    None
                });
            }
        } else {
            let keys = request["keys"]
                .as_array()
                .filter(|k| k.len() <= DEPENDENCIES)
                .ok_or_else(|| reject("PROOF_BUDGET", 422))?;
            for key in keys {
                if !key.is_null()
                    && !key
                        .as_str()
                        .is_some_and(|k| !k.is_empty() && k.chars().count() <= 4096)
                {
                    return Err(reject("PROOF_BUDGET", 422));
                }
            }
            for key in keys {
                positions.push(
                    self.one("proof_key", [key.clone(), json!(seq), json!(row)])?
                        .map(|member| member["position"].clone()),
                );
            }
        }
        Ok(
            json!({"proof_seq":seq,"row":row,"members_count":proof["members"],"positions":positions}),
        )
    }

    fn blocks(
        &self,
        page: &BlockPage,
        subjects: &[Value],
        scopes: &[Scope],
    ) -> ReplayResult<Value> {
        let Some(last) = self.one(
            "quote_block_seed_id",
            [json!(page.stream), json!(self.cutoff)],
        )?
        else {
            return Ok(json!({"blocks":[],"next":null}));
        };
        let first = if page.start > 0 {
            self.one(
                "quote_block_seed_id",
                [json!(page.stream), json!(page.start)],
            )?
        } else {
            None
        };
        let after = page.after.max(
            first
                .as_ref()
                .map_or(Ok(0), |row| index_integer(row, "id").map(|id| id - 1))?,
        );
        let selectors = [
            json!(page.stream),
            json!(after),
            last["id"].clone(),
            json!(self.cutoff),
            json!(page.start),
            json!(page.size + 1),
        ];
        let topic = self.one("stream_topic", [json!(page.stream)])?;
        let orders_only = subjects.iter().all(|subject| subject["kind"] == "order");
        let mut ids = BTreeSet::new();
        if subjects.len() > PAGE {
            ids.extend(
                self.ids(
                    "identity_blocks",
                    "block",
                    subjects
                        .iter()
                        .filter(|r| r["kind"] != "position")
                        .map(|r| r["id"].clone())
                        .chain(selectors.iter().cloned()),
                )?,
            );
        } else {
            for subject in subjects {
                if subject["kind"] == "position"
                    || (orders_only
                        && !topic.as_ref().is_some_and(|r| {
                            matches!(r["topic"].as_str(), Some("/order" | "/order_set"))
                        }))
                {
                    continue;
                }
                ids.extend(self.ids(
                    "subject_blocks",
                    "block",
                    std::iter::once(subject["id"].clone()).chain(selectors.iter().cloned()),
                )?);
            }
        }
        for (kind, symbol) in scopes {
            ids.extend(
                self.ids(
                    "scope_blocks",
                    "block",
                    [json!(kind), json!(symbol)]
                        .into_iter()
                        .chain(selectors.iter().cloned()),
                )?,
            );
        }
        let mut blocks = Vec::new();
        let mut size = 0;
        if !(1..=BLOCK_BYTES as i64).contains(&page.bytes) {
            return Err(reject("CURSOR_INVALID", 422));
        }
        if !ids.is_empty() {
            for row in self.rows("blocks", ids.iter().take(page.size).map(|id| json!(id)))? {
                size += index_integer(&row, "length")?;
                if !blocks.is_empty() && size > page.bytes {
                    break;
                }
                blocks.push(row);
            }
        }
        let next = if ids.len() > blocks.len() {
            blocks.last().map(|row| &row["id"])
        } else {
            None
        };
        Ok(json!({"blocks":blocks,"next":next}))
    }

    fn object_streams(
        &self,
        request: &Value,
        subjects: &[Value],
        scopes: &[Scope],
    ) -> ReplayResult<Value> {
        let mut streams = BTreeSet::new();
        let mut stream_subjects: BTreeMap<i64, Vec<Value>> = BTreeMap::new();
        let mut stream_scopes: BTreeMap<i64, Vec<Scope>> = BTreeMap::new();
        if subjects.len() > PAGE {
            streams.extend(
                self.ids(
                    "identity_streams",
                    "stream",
                    subjects
                        .iter()
                        .filter(|s| s["kind"] != "position")
                        .map(|s| s["id"].clone())
                        .chain([json!(self.cutoff)]),
                )?,
            );
        } else {
            for subject in subjects.iter().filter(|s| s["kind"] != "position") {
                for stream in self.stream_ids("next_identity_stream", &[subject["id"].clone()])? {
                    streams.insert(stream);
                    stream_subjects
                        .entry(stream)
                        .or_default()
                        .push(subject.clone());
                }
            }
        }
        let subject_streams = streams.clone();
        for (kind, symbol) in scopes {
            for stream in self.stream_ids("next_scope_stream", &[json!(kind), json!(symbol)])? {
                streams.insert(stream);
                stream_scopes
                    .entry(stream)
                    .or_default()
                    .push((kind.clone(), symbol.clone()));
            }
        }
        if subjects.iter().all(|s| s["kind"] == "order") && !streams.is_empty() {
            streams = self
                .ids("order_streams", "id", streams.iter().map(|id| json!(id)))?
                .into_iter()
                .collect();
        }
        if streams.len() > 16 {
            return Err(reject("DEPENDENCY_WORKING_SET", 413));
        }
        let mut initial = Vec::new();
        for &stream in &streams {
            let page = BlockPage {
                stream,
                after: 0,
                start: self.since(request)?,
                bytes: (BLOCK_BYTES / streams.len()) as i64,
                size: (BLOCKS / streams.len()).max(1),
            };
            let objects = if subjects.len() > PAGE && subject_streams.contains(&stream) {
                subjects
            } else {
                stream_subjects.get(&stream).map_or(&[][..], Vec::as_slice)
            };
            let scopes = stream_scopes.get(&stream).map_or(&[][..], Vec::as_slice);
            let mut result = self.blocks(&page, objects, scopes)?;
            result["stream"] = json!(stream);
            initial.push(result);
        }
        Ok(json!({"streams":streams,"initial":initial}))
    }

    fn dependency_page(&self, operation: &str, request: &Value) -> ReplayResult<Value> {
        let subjects = self.subjects(request)?;
        match operation {
            "dependency-boundary" => {
                let after = self.since(request)?;
                for subject in subjects {
                    if self
                        .one(
                            "dependency_origin",
                            [
                                subject["id"].clone(),
                                json!(after),
                                json!(self.cutoff),
                                json!(after),
                            ],
                        )?
                        .is_some()
                    {
                        return Ok(json!({"rebuild":true}));
                    }
                }
                return Ok(json!({"rebuild":false}));
            }
            "object-links" => {
                let (seq, id) = after(request)?;
                let start = self.since(request)?;
                let params = [json!(self.cutoff), json!(self.recording)]
                    .into_iter()
                    .chain(subjects.iter().map(|r| r["id"].clone()))
                    .chain([json!(self.cutoff), json!(start), json!(seq), json!(id)])
                    .collect();
                let rows = lookup(self.db, "identity_links", params)?;
                let total = rows.len();
                let page: Vec<_> = rows
                    .into_iter()
                    .take(BLOCKS)
                    .map(|mut row| {
                        row["conflict"] = json!(row["conflict"] != 0);
                        row
                    })
                    .collect();
                let next = (total > BLOCKS)
                    .then(|| json!([page[BLOCKS - 1]["seq"], page[BLOCKS - 1]["object"]]));
                return Ok(json!({"links":page,"next":next}));
            }
            _ => {}
        }
        let scopes = Self::scopes(&subjects)?;
        match operation {
            "queries" => {
                let after = optional_integer(request, "after", 0, 0, JS_SAFE as i64)?;
                let tail = [json!(after), json!(self.cutoff), json!(BLOCKS + 1)];
                let mut sequences = BTreeSet::new();
                for subject in subjects {
                    sequences.extend(self.ids(
                        "identity_queries",
                        "seq",
                        std::iter::once(subject["id"].clone()).chain(tail.iter().cloned()),
                    )?);
                }
                for (kind, symbol) in scopes {
                    sequences.extend(
                        self.ids(
                            "scope_queries",
                            "seq",
                            [json!(kind), json!(symbol)]
                                .into_iter()
                                .chain(tail.iter().cloned()),
                        )?,
                    );
                }
                let page: Vec<_> = sequences.iter().take(BLOCKS).collect();
                let next = (sequences.len() > BLOCKS).then(|| page[BLOCKS - 1]);
                Ok(json!({"sequences":page,"next":next}))
            }
            "object-streams" => self.object_streams(request, &subjects, &scopes),
            "object-blocks" => self.blocks(
                &BlockPage {
                    stream: integer(&request["stream"], 0, 65535)?,
                    after: optional_integer(request, "after_block", 0, 0, JS_SAFE as i64)?,
                    start: self.since(request)?,
                    bytes: request
                        .get("page_bytes")
                        .map_or(BLOCK_BYTES as i64, |value| value.as_i64().unwrap_or(0)),
                    size: BLOCKS,
                },
                &subjects,
                &scopes,
            ),
            _ => Err(reject("OPERATION", 422)),
        }
    }
}

pub(super) fn locations(db: &Connection, request: &Value) -> ReplayResult<Map<String, Value>> {
    let through = integer(&request["through_seq"], 0, JS_SAFE as i64)?;
    let source = Source {
        db,
        through,
        cutoff: integer(&request["cutoff_seq"], 0, through)?,
        recording: request["recording"]
            .as_str()
            .ok_or_else(|| reject("SOURCE_VIEW", 422))?,
    };
    let operation = request["operation"].as_str().unwrap_or("");
    let result = match operation {
        "objects" => source.objects(request),
        "commands" => source.commands(request),
        "members" => source.members(request),
        "versions" => {
            let after = optional_integer(request, "after", 0, 0, JS_SAFE as i64)?;
            let rows = source.rows(
                "generations",
                [json!(after), json!(source.cutoff), json!(BLOCKS + 1)],
            )?;
            let page = &rows[..rows.len().min(BLOCKS)];
            let next = (rows.len() > BLOCKS).then(|| &page[BLOCKS - 1]["seq"]);
            Ok(json!({"versions":page,"next":next}))
        }
        operation => source.dependency_page(operation, request),
    }?;
    let Value::Object(result) = result else {
        unreachable!()
    };
    Ok(result)
}

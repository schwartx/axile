//! Per-recording continuity, query coverage and market admission. No business state.
use crate::{failure, ReplayResult};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
const LIMIT: usize = 4096;
// None is account scope. An explicitly empty symbol set is not the account.
type Scope = Option<Vec<String>>;
fn symbols(mut items: Vec<String>) -> Scope {
    items.sort();
    items.dedup();
    Some(items)
}
fn scope(value: &Value) -> Option<Scope> {
    if value["kind"] == "account" {
        return Some(None);
    }
    let items = if value.is_array() {
        value
    } else if value["kind"] == "symbols" {
        &value["symbols"]
    } else {
        return None;
    };
    Some(symbols(
        items
            .as_array()?
            .iter()
            .map(|v| v.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()?,
    ))
}
#[derive(PartialEq)]
struct Query {
    revision: u64,
    start: u64,
    scope: Scope,
}

pub struct CapturePolicy {
    id: String,
    generation: u64,
    revision: u64,
    issued: HashMap<u64, Query>,
    completed: VecDeque<Query>,
    interest: HashSet<String>,
    active: HashMap<String, HashSet<String>>,
    streams: HashSet<String>,
    tails: HashMap<String, u64>,
}
impl CapturePolicy {
    pub fn new(id: String, generation: u64) -> Self {
        Self {
            id,
            generation,
            revision: 0,
            issued: HashMap::new(),
            completed: VecDeque::new(),
            interest: HashSet::new(),
            active: HashMap::new(),
            streams: HashSet::new(),
            tails: HashMap::new(),
        }
    }
    pub fn pending(&self) -> usize {
        self.issued.len()
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn begin(&mut self, items: Vec<String>, start: u64) -> ReplayResult<u64> {
        if self.issued.len() >= LIMIT || items.len() > LIMIT {
            return Err(failure("BUDGET", "query identities"));
        }
        while self.issued.len() + self.completed.len() >= LIMIT {
            self.completed.pop_front();
        }
        self.revision += 1;
        let revision = self.revision;
        let scope = if items.is_empty() {
            None
        } else {
            symbols(items)
        };
        self.issued.insert(
            revision,
            Query {
                revision,
                scope,
                start,
            },
        );
        Ok(revision)
    }
    pub fn finish(&mut self, id: &str, generation: u64, revision: u64, start: u64) {
        if id == self.id
            && generation == self.generation
            && self.issued.get(&revision).is_some_and(|q| q.start == start)
        {
            self.issued.remove(&revision);
        }
    }
    fn query(&self, data: &Value) -> Option<Query> {
        let basis = &data["query_basis"];
        if basis["recording_id"] != self.id
            || data["sync_generation"].as_u64() != Some(self.generation)
        {
            return None;
        }
        let q = Query {
            revision: basis["request_revision"].as_u64()?,
            start: basis["start_seq"].as_u64()?,
            scope: scope(&data["scope"])?,
        };
        (self.issued.get(&q.revision) == Some(&q) || self.completed.contains(&q)).then_some(q)
    }
    fn validate(&mut self, data: &mut Value, set: bool) {
        let Some(q) = self.query(data) else {
            data["query_basis"] = Value::Null;
            if !set {
                data["confirmed_book"] = false.into();
            }
            return;
        };
        if !set {
            return;
        }
        self.issued.remove(&q.revision);
        if let Some(i) = self.completed.iter().position(|v| v.scope == q.scope) {
            if self.completed[i].revision >= q.revision {
                return;
            }
            self.completed.remove(i);
        }
        self.completed.push_back(q);
    }
    fn continuity(&mut self, topic: &str, data: &mut Value) {
        let quote = topic.starts_with("/quote/");
        if !quote && !matches!(topic, "/order" | "/order_set" | "/connection") {
            return;
        }
        if topic == "/connection"
            && ["synchronized", "ready", "connected", "available"]
                .iter()
                .any(|k| data[*k] == false)
        {
            self.generation += 1;
            self.issued.clear();
            self.completed.clear();
            data["sync_generation"] = self.generation.into();
        }
        if data.get("sync_generation").is_none() {
            data["sync_generation"] = self.generation.into();
        }
        let generation = data["sync_generation"].as_u64();
        if (topic == "/order" || quote) && generation != Some(self.generation) {
            data[if quote { "available" } else { "confirmed_book" }] = false.into();
        }
        if !data["sync_generation"].is_null() && generation.is_none_or(|n| n > self.generation) {
            if !data["details"].is_object() {
                data["details"] = json!({"source_details":data["details"]});
            }
            data["details"]["observed_sync_generation"] = data["sync_generation"].take();
        }
        if quote {
            return;
        }
        if data.get("scope").is_none() {
            data["scope"] = if topic == "/order" && data["symbol"].is_string() {
                json!({"kind":"symbols","symbols":[data["symbol"]]})
            } else {
                json!({"kind":"account","symbols":[]})
            };
        }
        if topic == "/order_set" || topic == "/order" && data.get("query_basis").is_some() {
            self.validate(data, topic == "/order_set");
        }
    }
    pub fn seed(&mut self, symbol: &str) -> ReplayResult<()> {
        if !symbol.is_empty() {
            if symbol.len() > 1024 {
                return Err(failure("BUDGET", "symbol length"));
            }
            if !self.interest.contains(symbol) {
                self.interest.insert(symbol.into());
            }
        }
        if self.interest.len() > LIMIT {
            return Err(failure("BUDGET", "interest identities"));
        }
        Ok(())
    }
    pub fn relevant(&self, symbol: &str, time: u64) -> bool {
        self.interest.contains(symbol)
            || self.active.values().any(|set| set.contains(symbol))
            || self.tails.get(symbol).is_some_and(|end| time < *end)
    }
    pub fn end(&mut self, symbols: Vec<String>, time: u64) -> ReplayResult<()> {
        for symbol in symbols {
            if symbol.len() > 1024
                || (self.tails.len() >= LIMIT && !self.tails.contains_key(&symbol))
            {
                return Err(failure("BUDGET", "tail identities"));
            }
            self.tails.insert(symbol, time.saturating_add(5_000_000));
        }
        Ok(())
    }
    pub fn expire(&mut self, time: u64) -> bool {
        let before = self.tails.len();
        self.tails.retain(|_, end| time < *end);
        before != self.tails.len()
    }
    /// True asks the writer to precede this observation with a capture boundary.
    pub fn prepare(&mut self, topic: &str, data: &mut Value) -> ReplayResult<bool> {
        if !data.is_object() {
            return Err(failure("SCHEMA", "expected object"));
        }
        self.continuity(topic, data);
        if topic == "/execution" {
            self.execution(data)?;
            return Ok(false);
        }
        if topic.starts_with("/quote/") || topic.starts_with("/market_trade/") {
            let first = self.streams.insert(topic.into());
            if self.streams.len() > 126 {
                return Err(failure("BUDGET", "market streams"));
            }
            return Ok(first);
        }
        if let Some(symbol) = data["symbol"].as_str() {
            self.seed(symbol)?;
        }
        for key in ["symbols", "orders", "positions"] {
            if let Some(rows) = data[key].as_array() {
                for row in rows {
                    if let Some(symbol) = row.as_str().or_else(|| row["symbol"].as_str()) {
                        self.seed(symbol)?;
                    }
                }
            }
        }
        Ok(false)
    }
    fn execution(&mut self, data: &Value) -> ReplayResult<()> {
        let Some(id) = data["execution_id"].as_str() else {
            return Ok(());
        };
        match data["phase"].as_str() {
            Some("start" | "carry_in") => {
                let symbols: HashSet<_> = data["symbols"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                if symbols.iter().any(|s| s.len() > 1024) {
                    return Err(failure("BUDGET", "symbol length"));
                }
                self.active.insert(id.into(), symbols);
                if self.active.values().map(HashSet::len).sum::<usize>() > LIMIT
                    || self.active.len() > LIMIT
                {
                    return Err(failure("BUDGET", "execution symbols"));
                }
            }
            Some("end") => {
                self.active.remove(id);
            }
            _ => {}
        }
        Ok(())
    }
}

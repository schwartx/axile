//! Per-recording market admission.
use crate::{failure, ReplayResult};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
const LIMIT: usize = 4096;
#[derive(Default)]
pub struct CapturePolicy {
    interest: HashSet<String>,
    active: HashMap<String, HashSet<String>>,
    streams: HashSet<String>,
    tails: HashMap<String, u64>,
}
impl CapturePolicy {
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
    pub fn prepare(&mut self, topic: &str, data: &Value) -> ReplayResult<bool> {
        if !data.is_object() {
            return Err(failure("SCHEMA", "expected object"));
        }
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

//! AXTRACE4 reader. Only frames, mapping data and the caller's selected scope enter this crate.
mod project;
pub use project::{project, trim_dictionary};
pub mod schema;
mod view;
#[cfg(target_arch = "wasm32")]
mod wasm;
pub mod wire;

pub use schema::{MAGIC4, MAX_FIELDS};
use std::{
    borrow::Cow,
    collections::{BTreeSet, HashMap},
    io::{self, Read},
};
pub use view::{Field, Module, Record, Report};
pub use wire::{envelopes, scalar, Bindings, Envelope};
use wire::{invalid, number, PANIC, TRUNCATED, UNWIND};

const MAX_FRAME: u64 = 64 * 1024 * 1024;
const MAX_RECORDS: usize = 200_000;

// Keep room for the typed values, their JSON representation and the frozen
// text returned to the UI. Charge a conservative overhead for tiny cells.
const MAX_VIEW: usize = 64 * 1024 * 1024;

pub fn unpack(data: &[u8]) -> io::Result<Cow<'_, [u8]>> {
    unpack_with(data, MAGIC4)
}

fn unpack_with<'a>(data: &'a [u8], magic: &[u8]) -> io::Result<Cow<'a, [u8]>> {
    if data.len() as u64 > MAX_FRAME {
        return Err(invalid());
    }
    if data.starts_with(magic) {
        return Ok(data.into());
    }
    let mut decoder = ruzstd::decoding::StreamingDecoder::new_with_max_window_size(data, MAX_FRAME)
        .map_err(|_| invalid())?;
    let size = decoder.decoder.content_size();
    if size < magic.len() as u64 || size > MAX_FRAME {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    (&mut decoder).take(size + 1).read_to_end(&mut bytes)?;
    if size != bytes.len() as u64 || !decoder.get_ref().is_empty() || !bytes.starts_with(magic) {
        return Err(invalid());
    }
    Ok(bytes.into())
}

/// One compact JSON line followed by the concatenated AXTRACE4 frames.
/// Each length belongs to one process instance, in archive order.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub struct PageHeader {
    pub streams: Vec<(String, usize)>,
    pub maps: Vec<Module>,
}

impl PageHeader {
    pub fn encode(&self, frames: &[u8]) -> io::Result<Vec<u8>> {
        let mut page = serde_json::to_vec(self)?;
        page.push(b'\n');
        page.extend_from_slice(frames);
        Ok(page)
    }
}

#[derive(Default)]
pub struct Decoder {
    records: Vec<Record>,
    gaps: BTreeSet<String>,
    bindings: HashMap<String, Bindings>,
    pending: Vec<(std::ops::Range<usize>, u128, String)>,
    bytes: u64,
    view: usize,
}

impl Decoder {
    /// Bind records are resolved after the final page, including reverse page order.
    pub fn push(&mut self, data: &[u8], instance: &str) -> io::Result<()> {
        let records = self.records.len();
        let pending = self.pending.len();
        let prior = self.view;
        let result = self.frame(data, instance);
        if result.is_err() {
            self.view = prior;
            self.records.truncate(records);
            self.pending.truncate(pending);
            self.gap("数据块无效或超出读取上限，已省略该块及未读取的记录");
        }
        result
    }

    fn frame(&mut self, data: &[u8], instance: &str) -> io::Result<()> {
        let bytes = unpack(data)?;
        if self.bytes + bytes.len() as u64 > MAX_FRAME || instance.len() > 128 {
            return Err(invalid());
        }
        let mut table = schema::Table::default();
        for (raw, row) in envelopes(&bytes)? {
            let (events, scope) = match row? {
                Envelope::Table => {
                    table.load(&raw[..raw.len() - 2])?;
                    continue;
                }
                Envelope::Gap => {
                    self.gap("采集缺口");
                    continue;
                }
                Envelope::Bind(..) => continue,
                Envelope::Leg(leg, events) => (events, format!("{instance}leg:{leg}")),
                Envelope::Context(id, events) => (events, format!("{instance}ctx:{id}")),
                Envelope::Standalone(mut data) => {
                    self.append(table.read(&mut data, instance, 0)?)?;
                    if !data.is_empty() {
                        return Err(invalid());
                    }
                    continue;
                }
                Envelope::Unknown(events) => {
                    self.gap("记录归属未知");
                    (events, format!("{instance}?"))
                }
                Envelope::Pending(id) => {
                    let (events, _) = wire::pending(&raw[..raw.len() - 2], raw[raw.len() - 2])?;
                    let start = self.records.len();
                    self.events(&table, events, instance)?;
                    self.pending
                        .push((start..self.records.len(), id, instance.to_owned()));
                    continue;
                }
            };
            self.events(&table, events, &scope)?;
        }
        // Commit bindings only after all payloads and footers validated.
        self.bindings
            .entry(instance.to_owned())
            .or_default()
            .scan(&bytes)?;
        self.bytes += bytes.len() as u64;
        Ok(())
    }

    fn append(&mut self, record: Record) -> io::Result<()> {
        self.view += 256
            + record.scope.len()
            + record
                .fields
                .iter()
                .map(|field| 96 + field.1.len() * 2)
                .sum::<usize>();
        if self.view > MAX_VIEW || self.records.len() >= MAX_RECORDS {
            return Err(invalid());
        }
        self.records.push(record);
        Ok(())
    }

    fn events(&mut self, table: &schema::Table, mut row: &[u8], scope: &str) -> io::Result<()> {
        while !row.is_empty() {
            let token = u32::try_from(number(&mut row)?).map_err(|_| invalid())?;
            match token {
                TRUNCATED => self.gap("记录截断"),
                PANIC => self.gap("进程异常"),
                UNWIND => self.gap(&format!("栈展开 site={}", number(&mut row)?)),
                tag => {
                    if let Some(index) = table.fact(tag, &mut row)? {
                        self.append(table.read(&mut row, scope, index)?)?;
                    }
                }
            }
        }
        Ok(())
    }

    pub fn gap(&mut self, reason: &str) {
        self.gaps.insert(reason.to_owned());
    }

    pub fn builds(&self) -> BTreeSet<&str> {
        self.records
            .iter()
            .map(|r| r.build.as_str())
            .filter(|b| !b.is_empty())
            .collect()
    }

    pub fn finish(mut self, operation: &str, maps: &[Module]) -> Report {
        for (range, id, instance) in self.pending {
            let suffix = match self.bindings[&instance].get(id) {
                Ok(leg) => format!("leg:{leg}"),
                Err(reason) => {
                    self.gaps.insert(reason.to_owned());
                    format!("?ref:{id:032x}")
                }
            };
            for r in &mut self.records[range] {
                r.scope.push_str(&suffix);
            }
        }
        // Time is used only to order display. It never determines identity or causality.
        self.records.sort_by_key(|r| (r.time, r.nanos));
        let mut report = Report {
            operation: operation.into(),
            gaps: self.gaps,
            records: self.records,
        };
        report.explain(maps);
        report
    }
}

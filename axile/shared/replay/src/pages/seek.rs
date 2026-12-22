//! Bounded cursor seeks over the sealed location and per-block position pages.
use super::*;
use crate::{
    locations::{BLOCK_ROWS, PAGE_ROWS},
    ReadBudget,
};
use sha2::{Digest, Sha256};

const BAD: &str = "INDEX_LOCATIONS";
const MAX_BLOCK: i64 = u32::MAX as i64;

fn corrupt() -> ReplayError {
    reject(BAD, 409)
}

struct Ints<'a>(&'a [u8]);

impl<'a> Ints<'a> {
    fn new(blob: &'a [u8], limit: usize, budget: &ReadBudget) -> ReplayResult<Self> {
        if !(17..=limit).contains(&blob.len()) {
            return Err(corrupt());
        }
        budget.charge(blob.len(), blob.len())?;
        let (data, checksum) = blob.split_at(blob.len() - 16);
        if &Sha256::digest(data)[..16] != checksum {
            return Err(corrupt());
        }
        Ok(Self(data))
    }

    fn read(&mut self, max: i64) -> ReplayResult<i64> {
        let mut out = 0;
        for shift in (0..56).step_by(7) {
            let (&byte, tail) = self.0.split_first().ok_or_else(corrupt)?;
            self.0 = tail;
            out |= i64::from(byte & 127) << shift;
            if byte < 128 {
                if out > max || shift > 0 && byte == 0 {
                    return Err(corrupt());
                }
                return Ok(out);
            }
        }
        Err(corrupt())
    }
}

#[derive(serde::Serialize, Clone, Copy)]
pub(super) struct Observation {
    pub(super) seq: i64,
    time: i64,
    pub(super) block: i64,
    line: i64,
}

struct Page {
    first_seq: i64,
    first_time: i64,
    rows: Vec<Observation>,
}

impl Source<'_> {
    fn page(&self, name: &str, args: &[Value], budget: &ReadBudget) -> ReplayResult<Option<Page>> {
        let params = std::iter::once(json!(self.recording))
            .chain(args.iter().cloned())
            .collect();
        let (_, mut rows) = lookup_rows(self.db, name, params)?;
        let Some(row) = rows.pop() else {
            return Ok(None);
        };
        let [Sql::Integer(first_seq), Sql::Integer(last_seq), Sql::Integer(first_time), Sql::Integer(last_time), Sql::Blob(blob)] =
            row.as_slice()
        else {
            return Err(corrupt());
        };
        if !(1..=JS_SAFE as i64).contains(first_seq)
            || !(*first_seq..=JS_SAFE as i64).contains(last_seq)
            || !(0..=JS_SAFE as i64).contains(first_time)
            || !(*first_time..=JS_SAFE as i64).contains(last_time)
        {
            return Err(corrupt());
        }
        let count = (last_seq - first_seq + 1) as usize;
        if count > PAGE_ROWS {
            return Err(corrupt());
        }
        let mut src = Ints::new(blob, PAGE_ROWS * 15 + 16, budget)?;
        budget.charge(count * 3, 0)?;
        let mut rows = Vec::with_capacity(count);
        let (mut time, mut block) = (*first_time, 0);
        for seq in *first_seq..=*last_seq {
            time += src.read(JS_SAFE as i64)?;
            let encoded = src.read(MAX_BLOCK * 2)?;
            block += (encoded >> 1) ^ -(encoded & 1);
            let line = src.read((BLOCK_ROWS - 1) as i64)?;
            if (seq == *first_seq && time != *first_time)
                || time > *last_time
                || !(1..=MAX_BLOCK).contains(&block)
            {
                return Err(corrupt());
            }
            rows.push(Observation {
                seq,
                time,
                block,
                line,
            });
        }
        if !src.0.is_empty() || time != *last_time {
            return Err(corrupt());
        }
        Ok(Some(Page {
            first_seq: *first_seq,
            first_time: *first_time,
            rows,
        }))
    }

    fn selected(
        &self,
        stream: i64,
        bound: (i64, i64),
        evidence: &[Observation],
        budget: &ReadBudget,
    ) -> ReplayResult<Option<Observation>> {
        let cutoff = evidence[0].seq;
        let Some(seed) = self.one("quote_block_seed", [json!(stream), json!(cutoff)])? else {
            return Ok(None);
        };
        let block = index_integer(&seed, "id")?;
        if let Some(row) = evidence.iter().find(|r| r.block == block) {
            return Ok(Some(*row));
        }
        let (_, rows) = lookup_rows(
            self.db,
            "block_positions",
            vec![json!(self.recording), json!(block)],
        )?;
        let Some(Sql::Blob(blob)) = rows.first().and_then(|row| row.first()) else {
            return Err(corrupt());
        };
        let mut src = Ints::new(blob, 26 + BLOCK_ROWS * 16, budget)?;
        let count = src.read(BLOCK_ROWS as i64)?;
        let mut time = src.read(JS_SAFE as i64)?;
        budget.charge(count as usize * 2, 0)?;
        let mut seq = integer(&seed["first_seq"], 1, JS_SAFE as i64).map_err(|_| corrupt())?;
        let mut selected = None;
        for line in 0..count {
            let delta = src.read(JS_SAFE as i64)?;
            let elapsed = src.read(JS_SAFE as i64)?;
            seq += delta;
            time += elapsed;
            if (line == 0 && (delta != 0 || elapsed != 0))
                || (line > 0 && delta == 0)
                || time > JS_SAFE as i64
                || seq > JS_SAFE as i64
            {
                return Err(corrupt());
            }
            if (time, seq) <= bound && seq <= cutoff {
                selected = Some(Observation {
                    seq,
                    time,
                    block,
                    line,
                });
            }
        }
        if !src.0.is_empty() || selected.is_none() || seed["last_seq"] != seq {
            return Err(corrupt());
        }
        Ok(selected)
    }

    pub(super) fn locate(
        &self,
        target: i64,
        tie: i64,
        stream: i64,
        budget: &ReadBudget,
    ) -> ReplayResult<(Option<Observation>, Vec<Observation>)> {
        if self.through == 0 {
            return Ok((None, Vec::new()));
        }
        let last = self
            .one("location_end", [json!(self.through)])?
            .filter(|r| r["last_seq"] == self.through)
            .ok_or_else(corrupt)?;
        let bound = (target, tie).min((index_integer(&last, "last_time")?, self.through));
        let Some(mut page) =
            self.page("location_time", &[json!(bound.0), json!(bound.1)], budget)?
        else {
            return Ok((None, Vec::new()));
        };
        let mut evidence: Vec<_> = page
            .rows
            .iter()
            .rev()
            .filter(|r| (r.time, r.seq) <= bound && r.seq <= self.through)
            .take(32)
            .copied()
            .collect();
        if evidence.is_empty() {
            return Err(corrupt());
        }
        while evidence.len() < 32 && page.first_seq > 1 {
            let prev = self
                .page("location_before", &[json!(page.first_seq)], budget)?
                .ok_or_else(corrupt)?;
            let end = prev.rows.last().ok_or_else(corrupt)?;
            if end.seq + 1 != page.first_seq || end.time > page.first_time {
                return Err(corrupt());
            }
            evidence.extend(prev.rows.iter().rev().take(32 - evidence.len()).copied());
            page = prev;
        }
        Ok((self.selected(stream, bound, &evidence, budget)?, evidence))
    }

    fn at(&self, seq: i64, budget: &ReadBudget) -> ReplayResult<Option<Observation>> {
        if !(1..=self.through).contains(&seq) {
            return Ok(None);
        }
        let page = self
            .page("location_sequence", &[json!(seq)], budget)?
            .ok_or_else(corrupt)?;
        Ok(Some(
            *page
                .rows
                .get((seq - page.first_seq) as usize)
                .ok_or_else(corrupt)?,
        ))
    }

    pub(super) fn plan(
        &self,
        request: &Value,
        watermark: i64,
        budget: &ReadBudget,
    ) -> ReplayResult<Value> {
        let invalid = |_| reject("TARGET_INVALID", 422);
        let target = integer(&request["time_us"], 0, watermark).map_err(invalid)?;
        let tie = optional_integer(request, "capture_seq", JS_SAFE as i64, 0, JS_SAFE as i64)
            .map_err(invalid)?;
        let stream = integer(&request["stream"], 0, 65535).map_err(invalid)?;
        let (selected, mut evidence) = self.locate(target, tie, stream, budget)?;
        let mut blocks = BTreeMap::new();
        let mut bytes = 0;
        let ids: BTreeSet<_> = evidence
            .iter()
            .chain(selected.iter())
            .map(|r| r.block)
            .collect();
        for id in ids {
            let row = self.one("block", [json!(id)])?.ok_or_else(corrupt)?;
            bytes += integer(&row["length"], 0, JS_SAFE as i64).map_err(|_| corrupt())?;
            blocks.insert(id, row);
        }
        let cutoff = evidence.first().map_or(0, |r| r.seq);
        let previous = self.at(
            cutoff - i64::from(evidence.first().is_some_and(|r| r.time == target)),
            budget,
        )?;
        let next = self.at(cutoff + 1, budget)?;
        while bytes > 4 * 1024 * 1024 {
            let Some(last) = evidence.pop() else { break };
            if !evidence
                .iter()
                .chain(selected.iter())
                .any(|r| r.block == last.block)
            {
                let row = blocks.remove(&last.block).ok_or_else(corrupt)?;
                bytes -= index_integer(&row, "length")?;
            }
        }
        Ok(
            json!({"cutoff_seq":cutoff,"previous":previous,"next":next,"selected":selected,"evidence":evidence,
            "blocks":blocks.into_values().collect::<Vec<_>>(),"planned_bytes":bytes,"target_us":target}),
        )
    }
}

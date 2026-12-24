//! Select typed facts without materializing field values. Scope selection and
//! authorization are the caller's responsibility. No bytes from a rejected
//! fact, arbitrary scalar metadata or unused descriptor reach the result.
use crate::{
    envelopes,
    schema::{Spec, Table, TABLE},
    wire::{self, invalid, PANIC, TRUNCATED},
    Envelope, MAGIC4,
};
use std::{collections::HashSet, io};

/// A long-lived ring can have thousands of layouts but only a few new rows.
/// Only do the structural walk when the dictionary outweighs the rows.
/// A projection can drop an unresolved Bind or reorder it after a Pending.
/// Never use it for storage unless *all* bytes after the table are identical.
pub fn trim_dictionary(data: &mut Vec<u8>) {
    fn rows(data: &[u8]) -> Option<&[u8]> {
        if data == MAGIC4 {
            return Some(&[]);
        }
        let (raw, Ok(Envelope::Table)) = envelopes(data).ok()?.next()? else {
            return None;
        };
        Some(&data[MAGIC4.len() + raw.len()..])
    }
    let Some(original) = rows(data) else { return };
    let dictionary = data.len() - MAGIC4.len() - original.len();
    if dictionary <= original.len() {
        return;
    }
    if let Ok(smaller) = project(data, |_| true) {
        if smaller.len() < data.len() && rows(&smaller) == Some(original) {
            *data = smaller;
        }
    }
}

#[derive(Default)]
struct Segment<'a> {
    table: Table,
    descriptor: &'a [u8],
    kept: HashSet<Spec>,
    rows: Vec<u8>,
}

impl Segment<'_> {
    fn flush(&mut self, out: &mut Vec<u8>) -> io::Result<()> {
        if self.rows.is_empty() {
            return Ok(());
        }
        let mut source = self.descriptor;
        wire::reference(&mut source)?;
        out.extend(&self.descriptor[..self.descriptor.len() - source.len()]);
        while !source.is_empty() {
            let entry = source;
            let (_, spec) = crate::schema::descriptor(&mut source)?;
            if self.kept.contains(&spec) {
                out.extend(&entry[..entry.len() - source.len()]);
            }
        }
        out.extend([TABLE, 0]);
        out.append(&mut self.rows);
        self.kept.clear();
        Ok(())
    }

    fn fact(
        &mut self,
        raw: &[u8],
        input: &mut &[u8],
        index: u32,
        select: &mut impl FnMut(Spec) -> bool,
    ) -> io::Result<()> {
        let (_, _, spec) = self.table.header(input, index)?;
        self.table.skip_cells(input, spec)?;
        if select(spec) {
            self.kept.insert(spec);
            self.rows.extend(&raw[..raw.len() - input.len()]);
        }
        Ok(())
    }

    fn scoped(
        &mut self,
        raw: &[u8],
        mut events: &[u8],
        select: &mut impl FnMut(Spec) -> bool,
    ) -> io::Result<bool> {
        let before = self.rows.len();
        let suffix = &raw[events.len()..];
        while !events.is_empty() {
            let fact = events;
            match u32::try_from(wire::number(&mut events)?).map_err(|_| invalid())? {
                TRUNCATED | PANIC => self.rows.push(fact[0]),
                tag => {
                    // Routing metadata must already have been removed by the
                    // scope index. Old/untyped content cannot be shared.
                    let index = self.table.fact(tag, &mut events)?.ok_or_else(invalid)?;
                    self.fact(fact, &mut events, index, select)?
                }
            }
        }
        if self.rows.len() == before {
            return Ok(false);
        }
        self.rows.extend(suffix);
        Ok(true)
    }
}

/// Input is an uncompressed, scope-selected AXTRACE4 frame. Keep explicit
/// late bindings even if they were written on a different thread. The caller
/// includes the corresponding Bind in the selected frame with each Pending.
pub fn project(data: &[u8], mut select: impl FnMut(Spec) -> bool) -> io::Result<Vec<u8>> {
    let mut out = MAGIC4.to_vec();
    let mut segment = Segment::default();
    let mut pending = HashSet::new();
    let mut bindings = vec![];
    for (raw, envelope) in envelopes(data)? {
        match envelope? {
            Envelope::Table => {
                segment.flush(&mut out)?;
                segment.descriptor = &raw[..raw.len() - 2];
                segment.table.load(segment.descriptor)?;
            }
            Envelope::Gap | Envelope::Unknown(_) => out.push(0),
            Envelope::Bind(id, _) => bindings.push((id, raw)),
            Envelope::Context(_, events) | Envelope::Leg(_, events) => {
                segment.scoped(raw, events, &mut select)?;
            }
            Envelope::Pending(id) => {
                let (events, _) = wire::pending(&raw[..raw.len() - 2], raw[raw.len() - 2])?;
                if segment.scoped(raw, events, &mut select)? {
                    pending.insert(id);
                }
            }
            Envelope::Standalone(mut body) => {
                let before = segment.rows.len();
                let source = body;
                segment.fact(source, &mut body, 0, &mut select)?;
                if !body.is_empty() {
                    return Err(invalid());
                }
                if before < segment.rows.len() {
                    segment.rows.extend(&raw[source.len()..]);
                }
            }
        }
    }
    segment.flush(&mut out)?;
    for (id, raw) in bindings {
        if pending.contains(&id) {
            out.extend(raw)
        }
    }
    Ok(out)
}

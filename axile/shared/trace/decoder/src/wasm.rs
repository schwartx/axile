use super::{unpack_with, wire::invalid, Decoder, Module, PageHeader};
use std::collections::{hash_map::Entry, HashMap};
use wasm_bindgen::prelude::*;

/// Thin adapter. Only byte transport and JSON bridge the worker boundary.
#[wasm_bindgen]
#[derive(Default)]
pub struct Reader {
    decoder: Decoder,
    maps: HashMap<String, Module>,
}

#[wasm_bindgen]
impl Reader {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self::default()
    }
    pub fn push(&mut self, bytes: &[u8]) -> Result<bool, JsError> {
        let page = unpack_with(bytes, b"{")?;
        let end = page.iter().position(|b| *b == b'\n').ok_or_else(invalid)?;
        let header: PageHeader = serde_json::from_slice(&page[..end])?;
        // A build can contribute different sites on each page.
        for module in header.maps {
            if !module.production(&module.build) {
                return Err(invalid().into());
            }
            match self.maps.entry(module.build.clone()) {
                Entry::Vacant(entry) => {
                    entry.insert(module);
                }
                Entry::Occupied(mut entry) => entry.get_mut().merge(module)?,
            }
        }
        let mut frames = &page[end + 1..];
        for (instance, len) in header.streams {
            let (frame, rest) = frames.split_at_checked(len).ok_or_else(invalid)?;
            if instance.len() != 32 || !instance.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(invalid().into());
            }
            if self.decoder.push(frame, &format!("{instance}/")).is_err() {
                // Decoder kept the earlier records and marked the gap.
                return Ok(false);
            }
            frames = rest;
        }
        if !frames.is_empty() {
            return Err(invalid().into());
        }
        Ok(true)
    }
    pub fn gap(&mut self, message: &str) {
        self.decoder.gap(message)
    }
    pub fn finish(self, operation: &str, view: &str) -> Result<String, JsError> {
        let modules = self.maps.into_values().collect::<Vec<_>>();
        let mut report = self.decoder.finish(operation, &modules);
        // Only a matched site can identify sensitive exception fragments.
        report.records.retain(|r| r.python_exception.is_some());
        let tracebacks = if view == "summary" {
            vec![]
        } else {
            report.python_tracebacks()
        };
        let full = (view == "full" && !tracebacks.is_empty()).then(|| report.text());
        if view == "full" {
            for row in &mut report.records {
                if row.python_exception == Some(true) {
                    row.fields[3] = super::Field("omitted".into(), "未分享 Python 异常原文".into());
                }
            }
        }
        Ok(serde_json::to_string(&serde_json::json!({
            "messages":if view == "summary" {report.summaries()} else {report.messages()},
            "gaps":report.gaps,
            "tracebacks": tracebacks,
            "fullText": full,
            "text":(view == "full").then(|| report.text()),
            "count":report.records.len(),
        }))?)
    }
}

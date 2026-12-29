use super::{Decoder, Module};
use wasm_bindgen::prelude::*;

/// Thin adapter. Only byte transport and JSON bridge the worker boundary.
#[wasm_bindgen]
#[derive(Default)]
pub struct Reader(Decoder);

#[wasm_bindgen]
impl Reader {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self::default()
    }
    pub fn push(&mut self, bytes: &[u8], instance: &str) -> Result<(), JsError> {
        self.0.push(bytes, instance)?;
        Ok(())
    }
    pub fn builds(&self) -> String {
        self.0.builds().into_iter().collect::<Vec<_>>().join(",")
    }
    pub fn gap(&mut self, message: &str) {
        self.0.gap(message)
    }
    pub fn finish(
        self,
        operation: &str,
        maps: &str,
        include_text: bool,
    ) -> Result<String, JsError> {
        let modules: Vec<Module> = serde_json::from_str(maps)?;
        let mut report = self.0.finish(operation, &modules);
        // A map fetch can fail after the server already sent the data.
        report.records.retain(|r| r.python_exception.is_some());
        let tracebacks = report.python_tracebacks();
        let full = (include_text && !tracebacks.is_empty()).then(|| report.text());
        for row in &mut report.records {
            if row.python_exception == Some(true) {
                row.fields[3] = super::Field("omitted".into(), "未分享 Python 异常原文".into());
            }
        }
        Ok(serde_json::to_string(&serde_json::json!({
            "messages":if include_text {report.messages()} else {report.summaries()},
            "gaps":report.gaps,
            "tracebacks": tracebacks,
            "fullText": full,
            "text":include_text.then(|| report.text()),
            "count":report.records.len(),
        }))?)
    }
}

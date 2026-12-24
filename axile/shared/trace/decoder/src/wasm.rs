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
        let report = self.0.finish(operation, &modules);
        Ok(serde_json::to_string(&serde_json::json!({
            "messages":if include_text {report.messages()} else {report.summaries()},
            "gaps":report.gaps,
            "text":include_text.then(|| report.text()),
            "count":report.records.len(),
        }))?)
    }
}

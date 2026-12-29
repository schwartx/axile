//! Bounded raw-block decoder; never owns a recording or a global identity set.

use flate2::read::ZlibDecoder;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{json, Value};
use std::io::Read;
use wasm_bindgen::prelude::*;

const RAW_LIMIT: usize = 512 * 1024 + 1;

#[derive(Deserialize)]
#[allow(dead_code)] // 反序列化时仍要求完整事件头和数据。
struct Event<'a> {
    schema_version: u8,
    capture_seq: u64,
    time_us: u64,
    topic: &'a str,
    #[serde(borrow)]
    data: &'a RawValue,
}

fn decode(bytes: &[u8], expected: usize) -> Result<Vec<u8>, String> {
    if bytes.len() > 600 * 1024 || expected > RAW_LIMIT || expected == 0 {
        return Err("REPLAY_DECODE_BUDGET".into());
    }
    let mut output = Vec::with_capacity(expected);
    ZlibDecoder::new(bytes)
        .take(expected as u64 + 1)
        .read_to_end(&mut output)
        .map_err(|e| e.to_string())?;
    if output.len() != expected || output.last() != Some(&b'\n') {
        return Err("REPLAY_DECODE_LENGTH".into());
    }
    Ok(output)
}

#[wasm_bindgen]
pub struct RawBlock {
    bytes: Vec<u8>,
    offset: usize,
}

#[wasm_bindgen]
impl RawBlock {
    #[wasm_bindgen(constructor)]
    pub fn new(bytes: &[u8], expected: usize) -> Result<RawBlock, JsError> {
        Ok(Self {
            bytes: decode(bytes, expected).map_err(|e| JsError::new(&e))?,
            offset: 0,
        })
    }

    /// Original workbench events, decoded in bounded batches without a lossy preview.
    pub fn display_step(&mut self) -> Result<String, JsError> {
        let mut events = Vec::new();
        let mut bytes = 0;
        while events.len() < 16 {
            let Some((size, _)) = self.next().map_err(|e| JsError::new(&e))? else {
                break;
            };
            if size > 1024 * 1024 {
                return Err(JsError::new("REPLAY_DISPLAY_EVENT_BUDGET"));
            }
            if !events.is_empty() && bytes + size > 256 * 1024 {
                break;
            }
            let value: Value = serde_json::from_slice(&self.bytes[self.offset..self.offset + size])
                .map_err(|e| JsError::new(&e.to_string()))?;
            self.offset += size + 1;
            bytes += size;
            events.push(value);
        }
        Ok(json!({"events":events,"done":self.offset>=self.bytes.len()}).to_string())
    }
}

impl RawBlock {
    fn next(&self) -> Result<Option<(usize, Event<'_>)>, String> {
        if self.offset == self.bytes.len() {
            return Ok(None);
        }
        let size = self.bytes[self.offset..]
            .iter()
            .position(|b| *b == b'\n')
            .ok_or("REPLAY_EVENT_FRAMING")?;
        let event: Event<'_> = serde_json::from_slice(&self.bytes[self.offset..self.offset + size])
            .map_err(|e| e.to_string())?;
        if event.schema_version != 2 {
            return Err("REPLAY_EVENT_SCHEMA".into());
        }
        Ok(Some((size, event)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn bounded_decode_preserves_observation_order() {
        let mut text = String::new();
        for seq in 1..=17 {
            let event = json!({
                "schema_version":2,"capture_seq":seq,"time_us":10,
                "topic":"/trade","data":{"trade_key":"T","quantity":seq}
            });
            text.push_str(&event.to_string());
            text.push('\n');
        }
        let mut compressor =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        compressor.write_all(text.as_bytes()).unwrap();
        let compressed = compressor.finish().unwrap();
        assert!(decode(&compressed, text.len() - 1).is_err());
        assert!(decode(&compressed, RAW_LIMIT + 1).is_err());
        let mut block = RawBlock {
            bytes: decode(&compressed, text.len()).unwrap(),
            offset: 0,
        };
        let first: Value = serde_json::from_str(&block.display_step().unwrap()).unwrap();
        assert_eq!(first["events"].as_array().unwrap().len(), 16);
        let next: Value = serde_json::from_str(&block.display_step().unwrap()).unwrap();
        assert_eq!(next["events"][0]["data"]["quantity"], 17);
        assert_eq!(block.offset, text.len());
    }
}

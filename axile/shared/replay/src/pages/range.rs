//! Display, business and quote interval pages share the same frozen prefix.
use super::*;
use crate::ReadBudget;

impl BlockPage {
    pub(super) fn page(request: &Value, start: i64) -> ReplayResult<Self> {
        Ok(Self {
            stream: integer(&request["stream"], 0, 65535)?,
            after: optional_integer(request, "after_block", 0, 0, JS_SAFE as i64)?,
            start,
            bytes: optional_integer(
                request,
                "page_bytes",
                BLOCK_BYTES as i64,
                1,
                BLOCK_BYTES as i64,
            )?,
            size: BLOCKS,
        })
    }

    pub(super) fn initial(stream: i64, start: i64, count: usize) -> Self {
        Self {
            stream,
            after: 0,
            start,
            bytes: (BLOCK_BYTES / count) as i64,
            size: BLOCKS / count,
        }
    }
}

pub(super) fn symbol(request: &Value) -> ReplayResult<&str> {
    request["scope_symbol"]
        .as_str()
        .filter(|s| (1..=1024).contains(&s.len()))
        .ok_or_else(|| reject("SCOPE_INVALID", 422))
}

impl Source<'_> {
    pub(super) fn display(&self, request: &Value, display: bool) -> ReplayResult<Value> {
        if !display
            && request
                .get("after")
                .is_some_and(|x| !x.as_array().is_some_and(|a| a.len() == 2))
        {
            return Err(reject("PLAN_CURSOR", 422));
        }
        let (stream, seq) = after(request)?;
        if stream > 65535 || seq > self.cutoff {
            return Err(reject("CURSOR_INVALID", 422));
        }
        let ids = if display {
            let symbols = match request.get("symbols") {
                None => &[][..],
                Some(s) => s
                    .as_array()
                    .filter(|a| {
                        a.len() <= 128
                            && a.iter()
                                .all(|s| s.as_str().is_some_and(|s| (1..=1024).contains(&s.len())))
                    })
                    .ok_or_else(|| reject("SCOPE_INVALID", 422))?
                    .as_slice(),
            };
            let sources = self.rows("recording_streams", [json!(self.through)])?;
            if sources.len() > BLOCKS {
                return Err(reject("DEPENDENCY_WORKING_SET", 413));
            }
            let mut ids = Vec::new();
            for row in sources {
                let name = row["topic"].as_str().unwrap_or("");
                let filter = name
                    .strip_prefix("/quote/")
                    .or_else(|| name.strip_prefix("/market_trade/"));
                if !symbols.is_empty() && filter.is_some_and(|v| !symbols.iter().any(|s| s == v)) {
                    continue;
                }
                let id = index_integer(&row, "id")?;
                if id >= stream {
                    ids.push(id);
                }
            }
            ids
        } else {
            self.ids("business_streams", "id", [json!(stream)])?
        };
        let mut rows = Vec::new();
        for id in ids {
            rows.extend(self.rows(
                "business_blocks",
                [
                    json!(id),
                    json!(if id == stream { seq } else { 0 }),
                    json!(self.cutoff),
                    json!(BLOCKS + 1 - rows.len()),
                ],
            )?);
            if rows.len() > BLOCKS {
                break;
            }
        }
        let next = (rows.len() > BLOCKS)
            .then(|| json!([rows[BLOCKS - 1]["stream"], rows[BLOCKS - 1]["first_seq"]]));
        rows.truncate(BLOCKS);
        Ok(json!({"blocks":rows,"next":next}))
    }

    pub(super) fn select_blocks(
        &self,
        page: &BlockPage,
        ids: BTreeSet<i64>,
        market: bool,
    ) -> ReplayResult<Value> {
        let mut rows = Vec::new();
        let mut bytes = 0;
        for &id in ids.iter().take(page.size) {
            let row = if market {
                let Some(row) = self.one(
                    "market_block",
                    [json!(id), json!(page.start), json!(self.cutoff)],
                )?
                else {
                    continue;
                };
                row
            } else {
                self.one("block", [json!(id)])?
                    .ok_or_else(|| reject("BLOCK_INVALID", 409))?
            };
            let len = integer(&row["length"], 1, JS_SAFE as i64)?;
            if !rows.is_empty() && bytes + len > page.bytes {
                break;
            }
            rows.push(row);
            bytes += len;
        }
        let next = rows
            .last()
            .filter(|_| ids.len() > rows.len())
            .map(|row| &row["id"]);
        Ok(json!({"blocks":rows,"next":next}))
    }

    pub(super) fn range(&mut self, request: &Value, budget: &ReadBudget) -> ReplayResult<Value> {
        let symbol = symbol(request)?;
        if request["catalog"] != true {
            self.cutoff = optional_integer(request, "range_through", self.cutoff, 0, self.cutoff)?;
            return self.range_page(request, symbol, &BlockPage::page(request, 0)?, budget);
        }
        let end = integer(&request["interval_end_us"], 0, JS_SAFE as i64)?;
        let stream = integer(&request["stream"], 0, 65535)?;
        let (_, evidence) = self.locate(end, 0, stream, budget)?;
        self.cutoff = self.cutoff.min(evidence.first().map_or(0, |r| r.seq));
        let mut streams = BTreeSet::new();
        if request["controls_only"] != true {
            streams.extend(self.ids("topic_streams", "id", [json!(format!("/quote/{symbol}"))])?);
        }
        for topic in ["/connection", "/capture"] {
            for scope in ["", symbol] {
                streams
                    .extend(self.stream_ids("next_scope_stream", &[json!(topic), json!(scope)])?);
            }
        }
        if streams.len() > 16 {
            return Err(reject("DEPENDENCY_WORKING_SET", 413));
        }
        let mut initial = Vec::new();
        for &id in &streams {
            let mut row = self.range_page(
                request,
                symbol,
                &BlockPage::initial(id, 0, streams.len()),
                budget,
            )?;
            row["stream"] = json!(id);
            initial.push(row);
        }
        Ok(json!({"streams":streams,"initial":initial,"range_through":self.cutoff}))
    }

    fn range_page(
        &self,
        request: &Value,
        symbol: &str,
        page: &BlockPage,
        budget: &ReadBudget,
    ) -> ReplayResult<Value> {
        let topic = self
            .one("stream_topic", [json!(page.stream)])?
            .ok_or_else(|| reject("STREAM_INVALID", 422))?;
        let mut ids = BTreeSet::new();
        if topic["topic"] == format!("/quote/{symbol}") {
            let start = integer(&request["interval_start_us"], 0, JS_SAFE as i64)?;
            let (selected, _) = self.locate(start, 0, page.stream, budget)?;
            let mut low = 0;
            if let Some(row) = selected {
                let first = self
                    .one("block_start", [json!(row.block)])?
                    .ok_or_else(|| reject("PLAN_CURSOR", 409))?;
                low = index_integer(&first, "first_seq")?;
            }
            if page.after > 0 {
                let prev = self
                    .one(
                        "stream_block_start",
                        [json!(page.after), json!(page.stream)],
                    )?
                    .ok_or_else(|| reject("PLAN_CURSOR", 409))?;
                low = low.max(integer(&prev["first_seq"], 0, JS_SAFE as i64)? + 1);
            }
            ids.extend(self.ids(
                "quote_blocks",
                "id",
                [
                    json!(page.stream),
                    json!(low),
                    json!(self.cutoff),
                    json!(page.size + 1),
                ],
            )?);
        } else if matches!(topic["topic"].as_str(), Some("/connection" | "/capture")) {
            for scope in ["", symbol] {
                ids.extend(self.ids(
                    "control_blocks",
                    "block",
                    [
                        topic["topic"].clone(),
                        json!(scope),
                        json!(page.stream),
                        json!(page.after),
                        json!(self.cutoff),
                        json!(page.size + 1),
                    ],
                )?);
            }
        } else {
            return Err(reject("STREAM_INVALID", 422));
        }
        self.select_blocks(page, ids, false)
    }
}

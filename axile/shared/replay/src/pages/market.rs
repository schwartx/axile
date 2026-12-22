//! Market identities use a numeric recording key. Their cursor is namespace-major.
use super::*;

impl Source<'_> {
    pub(super) fn market(&self, request: &Value) -> ReplayResult<Value> {
        let owner = self.one("market_recording", [])?;
        let op = request["operation"].as_str().unwrap_or("");
        if op == "market-objects" && owner.is_none() {
            return Ok(json!({"subjects":[],"next":null}));
        }
        let rec = index_integer(&owner.ok_or_else(|| reject("OBJECT_INVALID", 409))?, "id")?;
        if op == "market-objects" {
            return self.market_objects(rec, request);
        }
        let ids = request["objects"]
            .as_array()
            .filter(|r| (1..=DEPENDENCIES).contains(&r.len()))
            .ok_or_else(|| reject("OBJECT_BUDGET", 422))?;
        let mut seen = BTreeSet::new();
        for id in ids {
            if !seen.insert(integer(id, 1, JS_SAFE as i64)?) {
                return Err(reject("OBJECT_BUDGET", 422));
            }
        }
        let mut keys = vec![json!(rec)];
        keys.extend(ids.iter().cloned());
        let mut params = keys.clone();
        params.push(json!(self.cutoff));
        let subjects = lookup(self.db, "market_subjects", params)?;
        if subjects.len() != ids.len() {
            return Err(reject("OBJECT_INVALID", 409));
        }
        let linked = subjects.iter().any(|s| s["linked"] != 0);
        let start = self.since(request)?;
        match op {
            "market-origin" => {
                keys.extend([json!(start), json!(self.cutoff), json!(start)]);
                Ok(json!({"rebuild":!lookup(self.db,"market_origin",keys)?.is_empty()}))
            }
            "market-links" => {
                if !linked {
                    return Ok(json!({"links":[],"next":null}));
                }
                let (seq, id) = after(request)?;
                keys.insert(0, json!(self.cutoff));
                keys.extend([json!(seq), json!(id), json!(start), json!(self.cutoff)]);
                let mut links = lookup(self.db, "market_links", keys)?;
                let next = (links.len() > BLOCKS)
                    .then(|| json!([links[BLOCKS - 1]["seq"], links[BLOCKS - 1]["object"]]));
                links.truncate(BLOCKS);
                for row in &mut links {
                    row["conflict"] = json!(row["conflict"] != 0);
                }
                Ok(json!({"links":links,"next":next}))
            }
            "market-streams" => {
                let mut streams = BTreeSet::new();
                for subject in &subjects {
                    streams.insert(index_integer(subject, "stream")?);
                    if index_integer(subject, "last_seq")? > index_integer(subject, "first_seq")? {
                        let mut cursor = -1;
                        for _ in 0..129 {
                            let params =
                                vec![json!(rec), subject["first_seq"].clone(), json!(cursor)];
                            let Some(row) = lookup(self.db, "next_market_stream", params)?.pop()
                            else {
                                break;
                            };
                            cursor = index_integer(&row, "stream")?;
                            if index_integer(&row, "first_seq")? <= self.cutoff {
                                streams.insert(cursor);
                            }
                        }
                    }
                    if streams.len() > 16 {
                        return Err(reject("DEPENDENCY_WORKING_SET", 413));
                    }
                }
                if linked {
                    let mut params = keys.clone();
                    params.push(json!(self.cutoff));
                    for row in lookup(self.db, "linked_market_streams", params)? {
                        streams.insert(index_integer(&row, "stream")?);
                    }
                }
                if streams.len() > 16 {
                    return Err(reject("DEPENDENCY_WORKING_SET", 413));
                }
                let mut initial = Vec::new();
                for &id in &streams {
                    let mut row = self.market_blocks(
                        &keys,
                        &subjects,
                        linked,
                        BlockPage::initial(id, start, streams.len()),
                    )?;
                    row["stream"] = json!(id);
                    initial.push(row);
                }
                Ok(json!({"streams":streams,"initial":initial}))
            }
            "market-blocks" => {
                self.market_blocks(&keys, &subjects, linked, BlockPage::page(request, start)?)
            }
            _ => Err(reject("OPERATION", 422)),
        }
    }

    fn market_objects(&self, rec: i64, request: &Value) -> ReplayResult<Value> {
        let kind = request["kind"]
            .as_str()
            .filter(|k| matches!(*k, "market_trade" | "weak_market_trade"))
            .ok_or_else(|| reject("OBJECT_KIND", 422))?;
        let (mut ns, mut seq) = after(request)?;
        let symbol = range::symbol(request)?;
        let mut subjects = Vec::new();
        let mut bytes = 0;
        for _ in 0..32 {
            let current = if ns > 0 && seq < JS_SAFE as i64 {
                lookup(self.db, "market_namespace", vec![json!(rec), json!(ns)])?.pop()
            } else {
                None
            };
            let current = match current {
                Some(row) => row,
                None => {
                    seq = 0;
                    let Some(row) = lookup(
                        self.db,
                        "next_market_namespace",
                        vec![json!(rec), json!(ns), json!(symbol), json!(self.cutoff)],
                    )?
                    .pop() else {
                        return Ok(json!({"subjects":subjects,"next":null}));
                    };
                    row
                }
            };
            ns = index_integer(&current, "id")?;
            let prefix = current["prefix"]
                .as_str()
                .ok_or_else(|| reject("OBJECT_INVALID", 409))?;
            let rows = lookup(
                self.db,
                "market_identities",
                vec![
                    json!(rec),
                    json!(i64::from(kind == "weak_market_trade")),
                    json!(ns),
                    json!(seq),
                    json!(self.cutoff),
                    json!(DEPENDENCIES + 1 - subjects.len()),
                ],
            )?;
            for row in rows {
                let suffix = row["suffix"]
                    .as_str()
                    .ok_or_else(|| reject("OBJECT_INVALID", 409))?;
                let key = if prefix.is_empty() {
                    suffix.to_owned()
                } else {
                    format!("{prefix}{suffix}]")
                };
                let id = index_integer(&row, "first_seq")?;
                let subject = json!({"id":id,"kind":kind,"key":key,"first_seq":id});
                let amount = row_bytes(&subject);
                if subjects.len() == DEPENDENCIES
                    || !subjects.is_empty() && bytes + amount > MEMBER_BYTES
                {
                    return Ok(json!({"subjects":subjects,"next":[ns,seq]}));
                }
                subjects.push(subject);
                bytes += amount;
                seq = id;
            }
            seq = JS_SAFE as i64;
        }
        Ok(json!({"subjects":subjects,"next":[ns,seq]}))
    }

    fn market_blocks(
        &self,
        keys: &[Value],
        subjects: &[Value],
        linked: bool,
        mut page: BlockPage,
    ) -> ReplayResult<Value> {
        if page.start > 0 {
            if let Some(seed) = self.one(
                "quote_block_seed_id",
                [json!(page.stream), json!(page.start)],
            )? {
                page.after = page.after.max(integer(&seed["id"], 1, JS_SAFE as i64)? - 1);
            }
        }
        let mut ids = BTreeSet::new();
        let tail = [
            json!(page.stream),
            json!(page.after),
            json!(page.start),
            json!(self.cutoff),
            json!(page.size + 1),
        ];
        for row in subjects {
            let id = index_integer(row, "block")?;
            if row["stream"] == page.stream && id > page.after {
                ids.insert(id);
            }
            if index_integer(row, "last_seq")? > index_integer(row, "first_seq")? {
                let mut params = vec![keys[0].clone(), row["first_seq"].clone()];
                params.extend(tail.clone());
                for row in lookup(self.db, "market_reference_blocks", params)? {
                    ids.insert(index_integer(&row, "block")?);
                }
            }
        }
        if linked {
            let mut params = keys.to_vec();
            params.extend(tail);
            for row in lookup(self.db, "linked_market_blocks", params)? {
                ids.insert(index_integer(&row, "block")?);
            }
        }
        self.select_blocks(&page, ids, true)
    }
}

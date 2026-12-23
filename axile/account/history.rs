//! 浏览器只能选择已预览的成交与结算单。独立历史查询不占用交易槽，保存时复核版本和归属。
use super::{db, pb, Account, Error, Result, Topic};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Default)]
pub struct Repair {
    pub progress: Option<pb::RepairProgress>,
    version: Value,
    trades: HashMap<String, Value>,
    preview: Value,
    items: HashMap<String, Value>,
}

pub(super) enum Correction {
    Repair(pb::RepairSelection),
    Save(pb::Corrections),
}

fn keys(data: &Value, name: &str) -> Result<Vec<String>> {
    data.get(name)
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map(|v| v.unwrap_or_default())
        .map_err(Into::into)
}

impl Repair {
    pub fn active(&self) -> bool {
        self.progress.is_some()
    }

    pub fn stage(&mut self, mut data: Value) -> Result<()> {
        let trades = data.get("trades").is_some();
        let (name, key) = if trades {
            ("trades", "key")
        } else {
            ("items", "id")
        };
        let mut rows = HashMap::new();
        for item in data
            .get_mut(name)
            .and_then(Value::as_array_mut)
            .ok_or_else(|| Error::invalid("缺少历史预览"))?
            .drain(..)
        {
            rows.insert(
                item[key]
                    .as_str()
                    .ok_or_else(|| Error::invalid("缺少预览标识"))?
                    .to_string(),
                item,
            );
        }
        if trades {
            self.version = data["version"].clone();
            self.trades = rows;
        } else {
            if self.preview["preview_id"] != data["preview_id"] {
                self.preview = data;
                self.items.clear();
            }
            self.items.extend(rows);
        }
        Ok(())
    }

    pub fn selected(&self, data: &mut Value, now: String) -> Result<()> {
        let trades = keys(data, "trades")?;
        let settlements = keys(data, "settlements")?;
        let removals = keys(data, "remove_trades")?;
        if !trades.is_empty() {
            if self.version != data["version"]
                || !trades.iter().all(|id| self.trades.contains_key(id))
            {
                return Err(Error::invalid("成交预览已变化，请重新查询柜台成交"));
            }
            data["trades"] =
                Value::Array(trades.iter().map(|key| self.trades[key].clone()).collect());
        }
        if !settlements.is_empty() {
            if ["preview_id", "version", "range"]
                .iter()
                .any(|k| self.preview[*k] != data[*k])
                || !settlements.iter().all(|id| self.items.contains_key(id))
            {
                return Err(Error::invalid("结算单预览已失效"));
            }
            let mut taken: HashSet<_> =
                trades.iter().chain(&removals).map(String::as_str).collect();
            let mut items = Vec::new();
            for id in settlements {
                let item = &self.items[&id];
                if !taken.insert(item["key"].as_str().unwrap_or_default()) {
                    return Err(Error::invalid("同一成交不能重复修复或同时撤销"));
                }
                items.push(item.clone());
            }
            data["settlements"] = Value::Array(items);
            data["config_key"] = self.preview["config_key"].clone();
            data["now"] = json!(now);
        }
        Ok(())
    }
}

impl Account {
    pub fn advance_repair(&self, count: u32) {
        if let Some(progress) = &mut self.repair.lock().unwrap().progress {
            progress.done += count;
            self.notify(Topic::Repair);
        }
    }
    fn total(&self, total: usize) {
        self.repair.lock().unwrap().progress.as_mut().unwrap().total = total as u32;
        self.notify(Topic::Repair);
    }

    pub(super) fn correct(&self, mut request: Correction) -> Result<Value> {
        self.current()?;
        {
            let _guard = self.reserve()?;
            let mut repair = self.repair.lock().unwrap();
            if repair.active() || self.updates.pending() {
                return Err(Error::busy("账户正在修复历史数据或保存配置"));
            }
            repair.progress = Some(pb::RepairProgress {
                progress_id: match &mut request {
                    Correction::Repair(query) => std::mem::take(&mut query.progress_id),
                    Correction::Save(_) => String::new(),
                },
                ..Default::default()
            });
            self.notify(Topic::Repair);
        }
        let result = self.corrections(request);
        self.repair.lock().unwrap().progress = None;
        self.notify(Topic::Repair);
        match result {
            Err(e)
                if e.code == tonic::Code::InvalidArgument
                    || matches!(
                        e.reason(),
                        Some(
                            "ANALYSIS_VERSION_CHANGED"
                                | "ACCOUNT_CONFLICT"
                                | "ANALYSIS_PENDING"
                                | "ANALYSIS_INPUT_LIMIT"
                        )
                    ) =>
            {
                Ok(json!({"error":e.message}))
            }
            other => other,
        }
    }

    fn corrections(&self, request: Correction) -> Result<Value> {
        let (version, range) = match &request {
            Correction::Repair(q) => (&q.version, &q.range),
            Correction::Save(q) => (&q.version, &q.range),
        };
        if version.is_empty() || version.len() > 19 || !version.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(Error::invalid("绩效版本无效"));
        }
        if !matches!(range.as_str(), "30" | "90" | "all") {
            return Err(Error::invalid("修复区间无效"));
        }
        let edits = match request {
            Correction::Repair(query) => return self.repair_gaps(query),
            Correction::Save(edits) => edits,
        };
        // JSON null 撤销修正。非有限值不能在转换时被静默写成 null。
        if edits
            .quotes
            .iter()
            .filter_map(|q| q.price)
            .chain(edits.assets.iter().filter_map(|a| a.total_asset))
            .chain(edits.fees.iter().filter_map(|f| f.amount))
            .any(|v| !v.is_finite())
        {
            return Err(Error::invalid("历史修正数值无效"));
        }
        let mut data = serde_json::to_value(edits)?;
        self.repair
            .lock()
            .unwrap()
            .selected(&mut data, self.clock.now())?;
        self.save_corrections(data)
    }

    fn save_corrections(&self, mut data: Value) -> Result<Value> {
        data["account_id"] = json!(self.account_id);
        data["instance_id"] = json!(self.instance);
        if data.get("config_key").is_none() {
            data["config_key"] = json!(self.key);
        }
        Ok(db::save_corrections(&self.path, &data)?)
    }

    fn repair_gaps(&self, query: pb::RepairSelection) -> Result<Value> {
        let quotes = match query.kind.as_str() {
            "quotes" => true,
            "trades" => false,
            _ => return Err(Error::invalid("修复类型无效")),
        };
        let gaps = db::analysis_query(
            &self.path,
            &json!({"account_id":self.account_id,"command":if quotes {"quote_gaps"}else{"order_gaps"},
            "version":query.version,"range":query.range}),
        )?;
        let ids = query
            .record_ids
            .map(|r| r.ids.into_iter().collect::<HashSet<_>>());
        let scope: Vec<_> = gaps
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| {
                ids.as_ref()
                    .is_none_or(|ids| ids.contains(&row["record_id"].as_i64().unwrap()))
                    && query
                        .symbol
                        .as_ref()
                        .is_none_or(|s| s.is_empty() || row["symbol"] == *s)
            })
            .cloned()
            .collect();
        let rows = if quotes {
            self.fetch_quotes(&scope)?
        } else {
            self.total(scope.len());
            if scope.is_empty() {
                Vec::new()
            } else {
                let rows = self
                    .broker()?
                    .query_json("history_trades", json!(scope))
                    .map_err(|e| history_error(e, "成交"))?;
                self.advance_repair(scope.len() as u32);
                rows
            }
        };
        if !rows.is_empty() {
            let _permit = self.reserve()?;
            self.save_corrections(json!({"range":query.range,"version":query.version,"automatic":true,(query.kind):rows}))?;
        }
        let covered = if quotes {
            rows.len()
        } else {
            rows.iter()
                .map(|r| (r["symbol"].as_str(), r["order_sys_id"].as_str()))
                .collect::<HashSet<_>>()
                .len()
        };
        Ok(json!({"applied":rows.len(),"remaining":scope.len().saturating_sub(covered)}))
    }

    fn fetch_quotes(&self, gaps: &[Value]) -> Result<Vec<Value>> {
        let mut groups: BTreeMap<&str, BTreeMap<i64, Vec<&str>>> = BTreeMap::new();
        for gap in gaps {
            let time = gap["time"].as_str().unwrap();
            let stamp = axile_storage::parse_time_us(time).map_err(Error::invalid)?;
            // 只取观测前已完成的最后一分钟。
            let close = stamp.div_euclid(60_000_000) * 60_000 - 1;
            groups
                .entry(gap["symbol"].as_str().unwrap())
                .or_default()
                .entry(close)
                .or_default()
                .push(time);
        }
        self.total(groups.values().map(|group| group.len()).sum());
        let mut result = Vec::new();
        for (symbol, closes) in groups {
            let prices = self
                .broker()?
                .query_json::<HashMap<i64, f64>>(
                    "history_prices",
                    json!({"symbol":symbol,"closes":closes.keys().collect::<Vec<_>>()}),
                )
                .map_err(|e| history_error(e, "行情"))?;
            self.advance_repair(closes.len() as u32);
            for (at, times) in closes {
                if let Some(price) = prices.get(&at).filter(|p| p.is_finite() && **p > 0.) {
                    result.extend(
                        times
                            .into_iter()
                            .map(|time| json!({"time":time,"symbol":symbol,"price":price})),
                    );
                }
            }
        }
        Ok(result)
    }
}

fn history_error(error: Error, kind: &str) -> Error {
    if error.code == tonic::Code::Unimplemented {
        Error::invalid(format!("该交易接口不支持历史{kind}"))
    } else {
        Error::invalid(format!("历史{kind}查询失败，请稍后重试"))
    }
}

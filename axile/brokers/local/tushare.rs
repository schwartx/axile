//! 股票与 ETF 使用不同的实时行情接口，ETF 无盘口时只允许估值。
use super::*;
use chrono::{FixedOffset, NaiveDateTime, TimeZone};
use std::{collections::BTreeMap, time::Duration};

pub(super) fn read(source: &Value, symbols: &[String]) -> Result<Value> {
    let mut batches = BTreeMap::new();
    for s in symbols {
        let (code, venue) = s.split_once('.').context("Tushare 需要交易所后缀")?;
        ensure!(
            code.len() == 6
                && code.bytes().all(|c| c.is_ascii_digit())
                && matches!(venue, "SH" | "SZ" | "BJ"),
            "Tushare 代码无效 {s}"
        );
        let kind = match venue {
            "SH" if code.starts_with('5') => ("rt_etf_k", true),
            "SZ" if code.starts_with("15") => ("rt_etf_k", false),
            _ => ("rt_k", false),
        };
        batches
            .entry(kind)
            .or_insert_with(Vec::new)
            .push(s.as_str());
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    let mut rows = json!({});
    for ((api, topic), codes) in batches {
        let mut params = json!({"ts_code":codes.join(",")});
        if topic {
            params["topic"] = json!("HQ_FND_TICK");
        }
        let mut fields = "ts_code,close,vol,amount,trade_time".to_owned();
        if api == "rt_k" {
            fields.push_str(",bid_price1,bid_volume1,ask_price1,ask_volume1");
        }
        let data: Value = client
            .post(source["url"].as_str().unwrap_or("https://api.tushare.pro"))
            .json(&json!({"api_name":api,"token":source["token"],"params":params,"fields":fields}))
            .send()
            .and_then(|r| r.error_for_status()?.json())
            .map_err(|_| anyhow!("Tushare 行情请求失败"))?;
        ensure!(
            data["code"] != 2002,
            "Tushare Token 未开通所请求的实时行情权限"
        );
        ensure!(data["code"] == 0, "Tushare 行情返回码无效");
        let names: Vec<String> = serde_json::from_value(data["data"]["fields"].clone())?;
        let items: Vec<Vec<Value>> = serde_json::from_value(data["data"]["items"].clone())?;
        for item in items {
            ensure!(
                item.len() == names.len(),
                "Tushare 行情字段与数据列数不匹配"
            );
            let row: Value = names.iter().cloned().zip(item).collect();
            let s = row["ts_code"].as_str().context("缺少行情代码")?;
            let time = row["trade_time"]
                .as_str()
                .context("缺少行情时间")?
                .replace(' ', "T");
            let at = DateTime::parse_from_rfc3339(&time).or_else(|_| {
                let local = time.parse::<NaiveDateTime>()?;
                Ok::<_, chrono::ParseError>(
                    FixedOffset::east_opt(28800)
                        .unwrap()
                        .from_local_datetime(&local)
                        .unwrap(),
                )
            })?;
            let level = |p: &str, v: &str| match (row[p].as_f64(), row[v].as_f64()) {
                (Some(p), Some(v)) if p > 0. && v > 0. => json!([[p, v]]),
                _ => json!([]),
            };
            let number = |k: &str| {
                row[k]
                    .as_f64()
                    .or_else(|| row[k].as_str()?.parse::<f64>().ok())
                    .filter(|n| n.is_finite() && *n >= 0.)
                    .with_context(|| format!("{s} 行情字段无效 {k}"))
            };
            rows[s] = json!({"symbol":s,"last_price":number("close")?,"volume":number("vol")?,"turnover":number("amount")?,
                "timestamp":at.timestamp_millis(),"bids":level("bid_price1","bid_volume1"),"asks":level("ask_price1","ask_volume1")});
        }
    }
    Ok(rows)
}

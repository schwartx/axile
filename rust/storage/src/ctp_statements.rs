//! 柜台账户的原始结算单。账户配置只用于定位，口令和前置地址不参与归档。
use std::{
    io::{Read, Write},
    path::Path,
};

use chrono::NaiveDate;
use flate2::{read::ZlibDecoder, write::ZlibEncoder, Compression};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::{
    analysis::{failure, sql},
    cash_flows, connection_state, ctp_settlement,
    error::AnalysisError,
    time_us, writer_scope,
};

fn invalid(message: impl Into<String>) -> AnalysisError {
    failure("INVALID_REQUEST", message)
}

pub(crate) struct Archive {
    account: i64,
    broker: String,
    investor: String,
}

impl Archive {
    pub(crate) fn open(c: &Connection, q: &Value) -> Result<Self, AnalysisError> {
        let account = q["account_id"]
            .as_i64()
            .ok_or_else(|| invalid("账户无效"))?;
        if connection_state::saved_key(c, account)?.as_deref()
            != Some(q["config_key"].as_str().unwrap_or_default())
        {
            return Err(failure(
                "ACCOUNT_CONFLICT",
                "账户配置已变化，请重新查询结算单",
            ));
        }
        let (broker, investor): (Option<String>, Option<String>) = c.query_row(
            "SELECT json_extract(s.connection,'$.broker_id'),json_extract(s.connection,'$.investor_id')
             FROM account_settings s JOIN account a ON a.id=s.account_id
             WHERE a.id=?1 AND a.trade_channel='ctp'",
            [account],
            |r| Ok((r.get(0)?,r.get(1)?)),
        ).map_err(sql)?;
        let broker = broker.unwrap_or_default();
        let investor = investor.unwrap_or_default();
        if broker.trim().is_empty() || investor.trim().is_empty() {
            return Err(invalid("请先配置 CTP 经纪公司和投资者账号"));
        }
        Ok(Self {
            account,
            broker,
            investor,
        })
    }

    fn days(&self, c: &Connection) -> Result<Value, AnalysisError> {
        let mut stmt = c
            .prepare(
                "SELECT DISTINCT trading_day, length(content) = 0 FROM ctp_settlement_statement
            WHERE broker_id=?1 AND investor_id=?2 ORDER BY trading_day DESC",
            )
            .map_err(sql)?;
        let rows = stmt
            .query_map((&self.broker, &self.investor), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?))
            })
            .map_err(sql)?;
        let mut days = Vec::new();
        let mut empty = Vec::new();
        for row in rows {
            let (day, absent) = row.map_err(sql)?;
            if absent {
                empty.push(day);
            } else {
                days.push(day);
            }
        }
        Ok(json!({"days":days,"empty":empty}))
    }

    fn read(&self, c: &Connection, day: &str) -> Result<Vec<Value>, AnalysisError> {
        let mut stmt = c
            .prepare(
                "SELECT settlement_id,content,downloaded_at_us FROM ctp_settlement_statement
            WHERE broker_id=?1 AND investor_id=?2 AND trading_day=?3 AND length(content)>0 ORDER BY settlement_id",
            )
            .map_err(sql)?;
        let mut rows = stmt
            .query((&self.broker, &self.investor, day))
            .map_err(sql)?;
        let mut documents = Vec::new();
        while let Some(row) = rows.next().map_err(sql)? {
            let compressed: Vec<u8> = row.get(1).map_err(sql)?;
            let mut content = String::new();
            ZlibDecoder::new(compressed.as_slice())
                .read_to_string(&mut content)
                .map_err(|_| failure("STATEMENT_READ", "结算单解压失败，请重新下载"))?;
            documents.push(json!({"trading_day":day,"settlement_id":row.get::<_,i64>(0).map_err(sql)?,
                "currency":"CNY","content":content,"downloaded_at_us":row.get::<_,i64>(2).map_err(sql)?}));
        }
        Ok(documents)
    }

    fn save(&self, c: &Connection, q: &Value, now: i64) -> Result<Value, AnalysisError> {
        let docs = q["documents"]
            .as_array()
            .filter(|d| !d.is_empty())
            .ok_or_else(|| invalid("结算单为空"))?;
        let day = docs[0]["trading_day"]
            .as_str()
            .ok_or_else(|| invalid("缺少结算日期"))?;
        NaiveDate::parse_from_str(day, "%Y%m%d").map_err(|_| invalid("结算日期无效"))?;
        // 柜台重发可能改变结算编号，同日整组原子替换，失败保留原件。
        self.remove(c, day)?;
        for doc in docs {
            let content = doc["content"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| invalid("结算单正文为空"))?;
            let id = doc["settlement_id"]
                .as_i64()
                .ok_or_else(|| invalid("结算编号无效"))?;
            if doc["trading_day"] != day || !matches!(doc["currency"].as_str(), Some("CNY" | "")) {
                return Err(invalid("只能归档同一交易日的人民币结算单"));
            }
            ctp_settlement::trading_day(content, day).map_err(invalid)?;
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
            let bytes = encoder
                .write_all(content.as_bytes())
                .and_then(|_| encoder.finish())
                .map_err(|_| failure("STATEMENT_WRITE", "结算单压缩失败"))?;
            c.execute(
                "INSERT INTO ctp_settlement_statement VALUES(?1,?2,?3,?4,?5,?6)",
                params![self.broker, self.investor, day, id, bytes, now],
            )
            .map_err(sql)?;
        }
        Ok(json!({"downloaded_at_us":now}))
    }

    fn remove(&self, c: &Connection, day: &str) -> Result<usize, AnalysisError> {
        c.execute("DELETE FROM ctp_settlement_statement WHERE broker_id=?1 AND investor_id=?2 AND trading_day=?3",
            (&self.broker,&self.investor,day)).map_err(sql)
    }

    fn review(&self, c: &Connection, day: &str) -> Result<Option<Value>, AnalysisError> {
        let documents = self.read(c, day)?;
        let [doc] = documents.as_slice() else {
            return Err(invalid("需要一份明确的当日结算单"));
        };
        let date = NaiveDate::parse_from_str(day, "%Y%m%d").map_err(|_| invalid("结算日期无效"))?;
        let amount = ctp_settlement::net_transfer(doc["content"].as_str().unwrap())
            .ok_or_else(|| invalid(format!("{date} 未识别到净出入金，请核对原文")))?;
        let mut item = cash_flows::statement_item(c, self.account, &date.to_string(), amount)?;
        if let Some(value) = &mut item {
            value["downloaded_at_us"] = doc["downloaded_at_us"].clone();
        }
        Ok(item)
    }

    pub(crate) fn verify(
        &self,
        c: &Connection,
        day: &str,
        version: Option<i64>,
    ) -> Result<(), AnalysisError> {
        let current: bool = c
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM ctp_settlement_statement
        WHERE broker_id=?1 AND investor_id=?2 AND trading_day=?3 AND downloaded_at_us=?4)",
                params![self.broker, self.investor, day.replace('-', ""), version],
                |r| r.get(0),
            )
            .map_err(sql)?;
        if !current {
            return Err(invalid("结算单已变化，请重新核对"));
        }
        Ok(())
    }
}

pub(crate) fn operation(path: &str, q: &Value) -> Result<Value, AnalysisError> {
    let op = q["op"].as_str().unwrap_or_default();
    let day = q["day"].as_str().unwrap_or_default();
    if matches!(op, "days" | "read" | "review") {
        return crate::with_read_snapshot(Path::new(path), |c| {
            let a = Archive::open(c, q)?;
            match op {
                "days" => a.days(c),
                "review" => Ok(json!({"item":a.review(c,day)?})),
                _ => Ok(json!({"documents":a.read(c,day)?,"local":true})),
            }
        });
    }
    let c = writer_scope::open_writer(Path::new(path))?;
    writer_scope::immediate(&c, || {
        let a = Archive::open(&c, q)?;
        crate::accounts::ensure_current_on(&c, a.account)?;
        let now = time_us::parse(q["now"].as_str().unwrap_or_default()).map_err(invalid)?;
        match op {
            "empty" => {
                // 空 BLOB 标记历史无单，不能替换同日任何编号的原文。
                c.execute(
                    "INSERT INTO ctp_settlement_statement
                    SELECT ?1,?2,?3,0,X'',?4 WHERE NOT EXISTS (
                        SELECT 1 FROM ctp_settlement_statement
                        WHERE broker_id=?1 AND investor_id=?2 AND trading_day=?3)",
                    params![a.broker, a.investor, day, now],
                )
                .map_err(sql)?;
                Ok(json!({}))
            }
            "save" => a.save(&c, q, now),
            "remove" => {
                a.verify(&c, day, q["downloaded_at_us"].as_i64())?;
                Ok(json!({"removed":a.remove(&c,day)?}))
            }
            "apply" => {
                let items = q["items"]
                    .as_array()
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| invalid("请选择结算单"))?;
                for selected in items {
                    let day = selected["day"]
                        .as_str()
                        .unwrap_or_default()
                        .replace('-', "");
                    let item = a
                        .review(&c, &day)?
                        .ok_or_else(|| invalid("流水已变化，请重新核对"))?;
                    if item["downloaded_at_us"] != selected["downloaded_at_us"]
                        || item["conflict"] == true
                    {
                        return Err(invalid("结算单或流水已变化，请重新核对"));
                    }
                    cash_flows::apply_statement(&c, a.account, &item, now)?;
                }
                cash_flows::changed(&c, a.account)?;
                Ok(json!({"changed":items.len()}))
            }
            _ => Err(invalid("不支持的结算单操作")),
        }
    })
}

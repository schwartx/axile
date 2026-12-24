//! Account-owned external capital movements; edits invalidate analysis in the same transaction.
use std::{collections::HashMap, path::Path};

use chrono::NaiveDate;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::{analysis, error::AnalysisError, time_us, writer_scope};

fn invalid(message: impl Into<String>) -> AnalysisError {
    AnalysisError::new("INVALID_REQUEST", message)
}
fn integer(v: &Value, key: &str) -> Result<i64, AnalysisError> {
    v[key]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid(format!("invalid {key}")))
}
fn text<'a>(v: &'a Value, key: &str) -> Result<&'a str, AnalysisError> {
    v[key]
        .as_str()
        .ok_or_else(|| invalid(format!("missing {key}")))
}
fn timestamp(v: &Value, key: &str) -> Result<i64, AnalysisError> {
    time_us::parse(text(v, key)?).map_err(invalid)
}
fn row(c: &Connection, account: i64, id: i64) -> Result<Value, AnalysisError> {
    analysis::rows(
        c,
        "SELECT * FROM account_cash_flow WHERE account_id=?1 AND id=?2",
        &[&account, &id],
    )?
    .pop()
    .ok_or_else(|| AnalysisError::new("CASH_FLOW_NOT_FOUND", "流水不存在"))
}
fn audit(c: &Connection, before: &Value, now: i64) -> Result<(), AnalysisError> {
    c.execute("INSERT INTO account_cash_flow_revision(cash_flow_id,before_json,changed_at_us) VALUES(?1,?2,?3)",
        params![before["id"].as_i64(), before.to_string(), now]).map_err(analysis::sql)?;
    Ok(())
}
pub(crate) fn changed(c: &Connection, account: i64) -> Result<(), AnalysisError> {
    c.execute(
        "INSERT INTO account_analysis(account_id) VALUES(?1) ON CONFLICT DO NOTHING",
        [account],
    )
    .map_err(analysis::sql)?;
    c.execute("UPDATE account_analysis SET source_version=source_version+1,dirty_record=0,requested=1,failures=0,retry_at_us=0,error=NULL WHERE account_id=?1", [account]).map_err(analysis::sql)?;
    Ok(())
}
fn checked<'a>(v: &'a Value, now: i64) -> Result<(&'a str, f64, i64, &'a str), AnalysisError> {
    let direction = text(v, "direction")?;
    if !matches!(direction, "deposit" | "withdraw") {
        return Err(invalid("方向必须为入金或出金"));
    }
    let amount = v["amount"]
        .as_f64()
        .filter(|n| n.is_finite() && *n > 0.0 && *n < 1e100)
        .ok_or_else(|| invalid("金额必须为有限正数"))?;
    let time = timestamp(v, "occurred_at")?;
    if time > now {
        return Err(invalid("不能记录尚未发生的出入金"));
    }
    let note = v
        .get("note")
        .map(|n| n.as_str().ok_or_else(|| invalid("备注必须是文本")))
        .transpose()?
        .unwrap_or("");
    if note.chars().count() > 500 {
        return Err(invalid("备注不能超过500字"));
    }
    Ok((direction, amount, time, note))
}
fn revision(before: &Value, request: &Value) -> Result<(), AnalysisError> {
    if before["revision"].as_i64() != Some(integer(request, "revision")?) {
        return Err(AnalysisError::new(
            "CASH_FLOW_CHANGED",
            "流水已更新，请重新读取",
        ));
    }
    Ok(())
}
fn statement_active(c: &Connection, account: i64, time: i64) -> Result<bool, AnalysisError> {
    let day = time_us::local_datetime(time).map_err(invalid)?.date();
    c.query_row("SELECT EXISTS(SELECT 1 FROM account_cash_flow WHERE account_id=?1 AND external_id=?2 AND status='active')",
        params![account,format!("ctp-settlement:{day}")],|r|r.get(0)).map_err(analysis::sql)
}

pub(crate) fn statement_item(
    c: &Connection,
    account: i64,
    day: &str,
    amount: f64,
) -> Result<Option<Value>, AnalysisError> {
    let start = time_us::parse(&format!("{day}T00:00:00+08:00")).map_err(invalid)?;
    let (count, net, pending): (i64, f64, i64) = c
        .query_row(
            "SELECT count(*), coalesce(sum(CASE WHEN status='pending' THEN 0
            WHEN direction='deposit' THEN amount ELSE -amount END),0.0),
            count(*) FILTER(WHERE status='pending')
         FROM account_cash_flow WHERE account_id=?1 AND occurred_at_us>=?2
           AND occurred_at_us<?3 AND status!='void'",
            params![account, start, start + 86_400_000_000_i64],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(analysis::sql)?;
    if pending == 0 && (net * 100.0).round() == (amount * 100.0).round() {
        return Ok(None);
    }
    Ok(Some(
        json!({"kind":"flow","day":day,"key":format!("ctp-settlement:{day}"),"amount":amount,
        "previous":(count>0).then_some(net),"conflict":count>0}),
    ))
}

pub(crate) fn apply_statement(
    c: &Connection,
    account: i64,
    item: &Value,
    now: i64,
) -> Result<(), AnalysisError> {
    let day = text(item, "day")?;
    if item["conflict"] == true {
        return Err(invalid("当日已有流水，请先在出入金中核对"));
    }
    let amount = item["amount"]
        .as_f64()
        .ok_or_else(|| invalid("净出入金无效"))?;
    let time = time_us::parse(&format!("{day}T15:15:00+08:00")).map_err(invalid)?;
    if time > now {
        return Err(invalid("不能提前计入日终净出入金"));
    }
    let key = format!("ctp-settlement:{day}");
    let direction = if amount > 0.0 { "deposit" } else { "withdraw" };
    let previous = analysis::rows(
        c,
        "SELECT * FROM account_cash_flow WHERE account_id=?1 AND external_id=?2",
        &[&account, &key],
    )?
    .pop();
    if let Some(before) = previous {
        if before["status"] != "void" {
            return Err(invalid("当日结算单已计入"));
        }
        audit(c, &before, now)?;
        c.execute("UPDATE account_cash_flow SET amount=?1,direction=?2,status='active',revision=revision+1,updated_at_us=?3 WHERE id=?4",
          params![amount.abs(),direction,now,before["id"].as_i64()]).map_err(analysis::sql)?;
    } else {
        c.execute("INSERT INTO account_cash_flow(account_id,direction,amount,occurred_at_us,source,external_id,status,note,created_at_us,updated_at_us)
          VALUES(?1,?2,?3,?4,'channel',?5,'active','结算单净出入金，按日终估算',?6,?6)",
          params![account,direction,amount.abs(),time,key,now]).map_err(analysis::sql)?;
    }
    Ok(())
}

fn manual_status(
    c: &Connection,
    account: i64,
    direction: &str,
    amount: f64,
    time: i64,
) -> Result<&'static str, AnalysisError> {
    let duplicate: bool=c.query_row("SELECT EXISTS(SELECT 1 FROM account_cash_flow WHERE account_id=?1 AND source='channel' AND external_id NOT LIKE 'ctp-settlement:%' AND status='active' AND direction=?2 AND amount=?3)",params![account,direction,amount],|r|r.get(0)).map_err(analysis::sql)?;
    Ok(if duplicate || statement_active(c, account, time)? {
        "pending"
    } else {
        "active"
    })
}
pub(crate) fn create(
    c: &Connection,
    account: i64,
    r: &Value,
    now: i64,
) -> Result<Value, AnalysisError> {
    let (direction, amount, time, note) = checked(r, now)?;
    let status = manual_status(c, account, direction, amount, time)?;
    c.execute("INSERT INTO account_cash_flow(account_id,direction,amount,occurred_at_us,source,status,note,created_at_us,updated_at_us) VALUES(?1,?2,?3,?4,'manual',?7,?5,?6,?6)", params![account,direction,amount,time,note,now,status]).map_err(analysis::sql)?;
    let result = row(c, account, c.last_insert_rowid())?;
    changed(c, account)?;
    Ok(result)
}
fn edit(c: &Connection, account: i64, r: &Value, now: i64) -> Result<Value, AnalysisError> {
    let id = integer(r, "id")?;
    let before = row(c, account, id)?;
    revision(&before, r)?;
    if before["source"] != "manual" || before["status"] != "active" {
        return Err(invalid("只能修改有效的手工流水"));
    }
    let (direction, amount, time, note) = checked(r, now)?;
    let status = manual_status(c, account, direction, amount, time)?;
    audit(c, &before, now)?;
    c.execute("UPDATE account_cash_flow SET direction=?2,amount=?3,occurred_at_us=?4,note=?5,status=?7,revision=revision+1,updated_at_us=?6 WHERE id=?1", params![id,direction,amount,time,note,now,status]).map_err(analysis::sql)?;
    changed(c, account)?;
    row(c, account, id)
}
fn resolve(c: &Connection, account: i64, r: &Value, now: i64) -> Result<Value, AnalysisError> {
    let id = integer(r, "id")?;
    let before = row(c, account, id)?;
    revision(&before, r)?;
    let op = text(r, "op")?;
    if op == "confirm" || op == "link" {
        if before["status"] != "pending" {
            return Err(invalid("流水无需核对"));
        }
        if statement_active(c, account, before["occurred_at_us"].as_i64().unwrap())? {
            return Err(invalid("请先撤销当日结算单净额，再确认逐笔流水"));
        }
        if op == "link" {
            let manual = row(c, account, integer(r, "manual_id")?)?;
            if manual["source"] != "manual"
                || manual["status"] != "active"
                || manual["direction"] != before["direction"]
                || manual["amount"] != before["amount"]
            {
                return Err(invalid("只能关联同账户、同方向、同金额的有效手工流水"));
            }
            revision(&manual, &json!({"revision":r["manual_revision"]}))?;
            audit(c, &manual, now)?;
            c.execute("UPDATE account_cash_flow SET status='void',note=note || ?2,revision=revision+1,updated_at_us=?3 WHERE id=?1", params![manual["id"].as_i64(),format!(" [已关联渠道流水 {id}]"),now]).map_err(analysis::sql)?;
        }
    }
    audit(c, &before, now)?;
    c.execute(
        "UPDATE account_cash_flow SET status=?2,revision=revision+1,updated_at_us=?3 WHERE id=?1",
        params![id, if op == "void" { "void" } else { "active" }, now],
    )
    .map_err(analysis::sql)?;
    changed(c, account)?;
    row(c, account, id)
}
pub(crate) fn sync_one(
    c: &Connection,
    account: i64,
    r: &Value,
    now: i64,
) -> Result<bool, AnalysisError> {
    let (direction, amount, time, note) = checked(r, now)?;
    let external = text(r, "external_id")?;
    if external.is_empty() || external.len() > 200 {
        return Err(invalid("无效渠道流水号"));
    }
    let previous = analysis::rows(
        c,
        "SELECT * FROM account_cash_flow WHERE account_id=?1 AND external_id=?2",
        &[&account, &external],
    )?
    .pop();
    let cancelled = match r.get("cancelled") {
        None => false,
        Some(Value::Bool(value)) => *value,
        _ => return Err(invalid("无效的渠道撤销标志")),
    };
    if let Some(before) = previous {
        if cancelled && before["status"] != "void" {
            audit(c, &before, now)?;
            c.execute("UPDATE account_cash_flow SET status='void',revision=revision+1,updated_at_us=?2 WHERE id=?1",params![before["id"].as_i64(),now]).map_err(analysis::sql)?;
            return Ok(true);
        }
        if before["status"] == "void" {
            return Ok(false);
        }
        if before["amount"].as_f64() == Some(amount)
            && before["direction"] == direction
            && before["occurred_at_us"].as_i64() == Some(time)
        {
            return Ok(false);
        }
        audit(c, &before, now)?;
        // A revised channel record needs confirmation; never silently replace an accepted amount.
        c.execute("UPDATE account_cash_flow SET direction=?2,amount=?3,occurred_at_us=?4,status='pending',revision=revision+1,updated_at_us=?5 WHERE id=?1",params![before["id"].as_i64(),direction,amount,time,now]).map_err(analysis::sql)?;
        return Ok(true);
    }
    let duplicate: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM account_cash_flow WHERE account_id=?1 AND source='manual' AND status='active' AND direction=?2 AND amount=?3)",params![account,direction,amount],|row|row.get(0)).map_err(analysis::sql)?;
    c.execute("INSERT INTO account_cash_flow(account_id,direction,amount,occurred_at_us,source,external_id,status,note,created_at_us,updated_at_us) VALUES(?1,?2,?3,?4,'channel',?5,?6,?7,?8,?8)",params![account,direction,amount,time,external,if cancelled {"void"} else if duplicate || statement_active(c,account,time)? {"pending"} else {"active"},note,now]).map_err(analysis::sql)?;
    Ok(true)
}
fn write(c: &Connection, account: i64, r: &Value) -> Result<Value, AnalysisError> {
    let exists: bool = c
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM account WHERE id=?1)",
            [account],
            |r| r.get(0),
        )
        .map_err(analysis::sql)?;
    if !exists {
        return Err(AnalysisError::new("ACCOUNT_NOT_FOUND", "账户不存在"));
    }
    crate::accounts::ensure_current_on(c, account)?;
    let now = timestamp(r, "now")?;
    match text(r, "op")? {
        "create" => create(c, account, r, now),
        "edit" => edit(c, account, r, now),
        "void" | "confirm" | "link" => resolve(c, account, r, now),
        "sync" => {
            if let Some(key) = r.get("config_key") {
                if key.as_str() != crate::connection_state::saved_key(c, account)?.as_deref() {
                    return Err(AnalysisError::new(
                        "ACCOUNT_CONFLICT",
                        "账户连接配置已变化，请重新同步流水",
                    ));
                }
            }
            let rows = r["rows"]
                .as_array()
                .filter(|rows| rows.len() <= 10000)
                .ok_or_else(|| invalid("渠道流水批次无效"))?;
            let mut count = 0;
            for r in rows {
                count += usize::from(sync_one(c, account, r, now)?);
            }
            if count > 0 {
                changed(c, account)?;
            }
            Ok(json!({"changed":count}))
        }
        _ => Err(invalid("不支持的流水操作")),
    }
}
pub fn operation(path: &str, r: &Value) -> Result<Value, AnalysisError> {
    let account = integer(r, "account_id")?;
    if r["op"] == "list" {
        return crate::with_read_snapshot(Path::new(path), |c| {
            let exists: bool = c
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM account WHERE id=?1)",
                    [account],
                    |r| r.get(0),
                )
                .map_err(analysis::sql)?;
            if !exists {
                return Err(AnalysisError::new("ACCOUNT_NOT_FOUND", "账户不存在"));
            }
            let limit = r.get("limit").and_then(Value::as_i64).unwrap_or(100);
            let offset = r.get("offset").and_then(Value::as_i64).unwrap_or(0);
            if !(1..=500).contains(&limit) || offset < 0 {
                return Err(invalid("无效分页"));
            }
            let total: i64 = c
                .query_row(
                    "SELECT count(*) FROM account_cash_flow WHERE account_id=?1",
                    [account],
                    |r| r.get(0),
                )
                .map_err(analysis::sql)?;
            let mut rows = analysis::rows(c,"SELECT * FROM account_cash_flow WHERE account_id=?1 ORDER BY (status='pending') DESC,occurred_at_us DESC,id DESC LIMIT ?2 OFFSET ?3", &[&account,&limit,&offset])?;
            for r in &mut rows {
                if r["status"] == "pending" && r["source"] == "channel" {
                    let direction = r["direction"].as_str().unwrap();
                    let amount = r["amount"].as_f64().unwrap();
                    let mut candidates=analysis::rows(c,"SELECT id,revision,occurred_at_us FROM account_cash_flow WHERE account_id=?1 AND source='manual' AND status='active' AND direction=?2 AND amount=?3 ORDER BY occurred_at_us DESC LIMIT 100",&[&account,&direction,&amount])?;
                    for candidate in &mut candidates {
                        candidate["occurred_at"] = json!(time_us::format(
                            candidate["occurred_at_us"].as_i64().unwrap()
                        )
                        .map_err(invalid)?);
                        candidate.as_object_mut().unwrap().remove("occurred_at_us");
                    }
                    r["manual_candidates"] = json!(candidates);
                }
                for (from, to) in [
                    ("occurred_at_us", "occurred_at"),
                    ("created_at_us", "created_at"),
                    ("updated_at_us", "updated_at"),
                ] {
                    r[to] = json!(time_us::format(r[from].as_i64().unwrap()).map_err(invalid)?);
                    r.as_object_mut().unwrap().remove(from);
                }
            }
            Ok(json!({"data":rows,"total":total}))
        });
    }
    let c = writer_scope::open_writer(Path::new(path))?;
    writer_scope::immediate(&c, || write(&c, account, r))
}

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Flow {
    pub time: i64,
    pub amount: f64,
    statement: bool,
}
pub(crate) fn load(c: &Connection, account: i64) -> Result<Vec<Flow>, AnalysisError> {
    let mut s=c.prepare("SELECT occurred_at_us,CASE direction WHEN 'deposit' THEN amount ELSE -amount END,coalesce(external_id LIKE 'ctp-settlement:%',0) FROM account_cash_flow WHERE account_id=?1 AND status='active' ORDER BY occurred_at_us,id").map_err(analysis::sql)?;
    let rows = s
        .query_map([account], |r| {
            Ok(Flow {
                time: r.get(0)?,
                amount: r.get(1)?,
                statement: r.get(2)?,
            })
        })
        .map_err(analysis::sql)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(analysis::sql)
}

#[derive(serde::Serialize)]
pub(crate) struct IntervalPnl {
    amount: f64,
    capital: f64,
}

impl IntervalPnl {
    pub(crate) fn rate(&self) -> f64 {
        self.amount / self.capital
    }
}

pub(crate) fn interval(
    flows: &[Flow],
    start: i64,
    end: i64,
    before: f64,
    after: f64,
) -> Option<f64> {
    interval_pnl(flows, start, end, before, after).map(|pnl| pnl.rate())
}

/// Modified Dietz approximates returns when no valuation exists at the cash-flow instant.
fn interval_pnl(
    flows: &[Flow],
    start: i64,
    end: i64,
    before: f64,
    after: f64,
) -> Option<IntervalPnl> {
    if end <= start {
        return None;
    }
    let mut net = 0.0;
    let mut capital = before;
    for f in flows.iter().filter(|f| f.time > start && f.time <= end) {
        net += f.amount;
        capital += f.amount * ((end - f.time) as f64 / (end - start) as f64);
    }
    let pnl = IntervalPnl {
        amount: after - before - net,
        capital,
    };
    (before >= 0.0 && capital > 0.0 && pnl.rate().is_finite()).then_some(pnl)
}

type SignalBaseline = (i64, f64, bool);

/// Reuse the opening or previous mark for all records on the same Shanghai date.
pub(crate) struct SignalDailyPnl<'a> {
    connection: &'a Connection,
    account: i64,
    flows: Vec<Flow>,
    baselines: HashMap<NaiveDate, Option<SignalBaseline>>,
}

impl<'a> SignalDailyPnl<'a> {
    pub(crate) fn new(connection: &'a Connection, account: i64) -> Result<Self, AnalysisError> {
        Ok(Self {
            connection,
            account,
            flows: load(connection, account)?,
            baselines: HashMap::new(),
        })
    }

    fn read_baseline(
        &self,
        midnight: i64,
        through: i64,
    ) -> Result<Option<SignalBaseline>, AnalysisError> {
        self.connection
            .query_row(
                "SELECT s.created_at_us,a.total_asset,a.source='signal_opening'
                 FROM account_asset_snapshot s JOIN business_asset_snapshot a ON a.asset_id=s.asset_fact_id
                 WHERE s.account_id=?1 AND a.observation_valid=1 AND a.total_asset IS NOT NULL
                   AND ((s.created_at_us<?2 AND a.source='signal_follow')
                     OR (s.created_at_us>=?2 AND s.created_at_us<=?3 AND a.source='signal_opening'))
                 ORDER BY s.created_at_us DESC,s.id DESC LIMIT 1",
                params![self.account, midnight, through],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(analysis::sql)
    }

    pub(crate) fn evaluate(
        &mut self,
        observed_at: &str,
        equity: f64,
    ) -> Result<Value, AnalysisError> {
        let end = time_us::parse(observed_at).map_err(invalid)?;
        let day = time_us::local_datetime(end).map_err(invalid)?.date();
        let baseline = if let Some(baseline) = self.baselines.get(&day) {
            *baseline
        } else {
            let midnight = time_us::boundary(&day.to_string()).map_err(invalid)?;
            let baseline = self.read_baseline(midnight, midnight + 86_400_000_000 - 1)?;
            self.baselines.insert(day, baseline);
            baseline
        };
        let Some((start, before, opening)) = baseline else {
            return Ok(Value::Null);
        };
        if start > end {
            return Ok(Value::Null);
        }
        // Signal settlements carry ledger cash forward independently of the cash-flow journal.
        if self
            .flows
            .iter()
            .any(|flow| flow.time > start && flow.time <= end)
        {
            return Ok(json!({"unavailable_reason": "cash_flow"}));
        }
        let amount = ((equity - before) * 100.0).round() / 100.0;
        let daily_return = if end == start {
            (before > 0.0).then_some(0.0)
        } else {
            interval(&[], start, end, before, equity)
        };
        Ok(json!({
            "amount": amount,
            "daily_return": daily_return,
            "baseline_at": time_us::format(start).map_err(invalid)?,
            "basis": if opening { "opening" } else { "previous_mark" },
        }))
    }
}

pub(crate) fn live_pnl(
    c: &Connection,
    account: i64,
    observation: &Value,
    performance: &Value,
) -> Result<Option<IntervalPnl>, AnalysisError> {
    let (Some(end), Some(after), Some(points)) = (
        observation["created_at"].as_str(),
        observation["assets"]["total_asset"].as_f64(),
        performance["points"].as_array(),
    ) else {
        return Ok(None);
    };
    let end = time_us::parse(end).map_err(invalid)?;
    let day = time_us::local_datetime(end).map_err(invalid)?.date();
    for point in points.iter().rev() {
        let Some(time) = point["observed_at"].as_str() else {
            continue;
        };
        let time = time_us::parse(time).map_err(invalid)?;
        // Baseline dates include a time; daily closes contain only a calendar date.
        let is_baseline = point["date"]
            .as_str()
            .is_some_and(|date| date.contains('T'));
        if time_us::local_datetime(time).map_err(invalid)?.date() < day || is_baseline {
            let Some(before) = point["account_equity"].as_f64() else {
                return Ok(None);
            };
            // 流水晚于资产观测时，实时权益可能已含转账，等下一次观测再计算。
            let flows = load_for_points(c, account, points)?;
            if flows.last().is_some_and(|flow| flow.time > end) {
                return Ok(None);
            }
            if time == end && before == after && before > 0.0 {
                return Ok(Some(IntervalPnl {
                    amount: 0.0,
                    capital: before,
                }));
            }
            return Ok(interval_pnl(&flows, time, end, before, after));
        }
    }
    Ok(None)
}

fn load_for_points(
    c: &Connection,
    account: i64,
    points: &[Value],
) -> Result<Vec<Flow>, AnalysisError> {
    Ok(place_flows(load(c, account)?, points)?)
}
fn place_flows(mut flows: Vec<Flow>, points: &[Value]) -> Result<Vec<Flow>, AnalysisError> {
    // 日终权益沿用当天最后一次实际观测时间，可能早于 15:15。净额应落到同一绩效点。
    if flows.iter().any(|f| f.statement) {
        let closes: HashMap<_, _> = points
            .iter()
            .filter_map(|p| Some((p["date"].as_str()?, p)))
            .collect();
        for flow in flows.iter_mut().filter(|f| f.statement) {
            let day = time_us::local_datetime(flow.time)
                .map_err(invalid)?
                .date()
                .to_string();
            if let Some(point) = closes.get(day.as_str()) {
                flow.time = timestamp(point, "observed_at")?;
            }
        }
        flows.sort_by_key(|f| f.time);
    }
    Ok(flows)
}

pub(crate) fn adjust(
    c: &Connection,
    account: i64,
    points: &mut [Value],
) -> Result<Value, AnalysisError> {
    let flows = load_for_points(c, account, points)?;
    let pending: i64 = c
        .query_row(
            "SELECT count(*) FROM account_cash_flow WHERE account_id=?1 AND status='pending'",
            [account],
            |r| r.get(0),
        )
        .map_err(analysis::sql)?;
    apply_flows(flows, pending, points)
}
pub(crate) fn published(
    c: &Connection,
    state: &analysis::State,
    points: &mut [Value],
) -> Result<Value, AnalysisError> {
    let (payload, pending): (String, i64) = c
        .query_row(
            "SELECT entries,pending FROM analysis_flows WHERE account_id=?1",
            [state.account_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(analysis::sql)?;
    let mut flows: Vec<Flow> =
        serde_json::from_str(&payload).map_err(|e| invalid(e.to_string()))?;
    // Test membership at the statement cutoff, before mapping flows to daily closes.
    // A later manual close must not reintroduce a deposit already in opening equity.
    flows.retain(|f| {
        state.baseline_time.is_some_and(|t| f.time > t)
            && state.last_time.is_some_and(|t| f.time <= t)
    });
    // A settled close may share its recorded execution time with the opening
    // sample. Give the displayed equity its effective time, leaving fill and
    // position cutoffs in the persisted execution history unchanged.
    if flows.iter().any(|f| f.statement) {
        let closes: HashMap<_, _> = points
            .iter()
            .enumerate()
            .skip(1)
            .filter_map(|(i, p)| Some((p["date"].as_str()?.to_owned(), i)))
            .collect();
        for f in flows.iter().filter(|f| f.statement) {
            let day = time_us::local_datetime(f.time)
                .map_err(invalid)?
                .date()
                .to_string();
            if let Some(&i) = closes.get(&day) {
                if timestamp(&points[i], "observed_at")? < f.time {
                    points[i]["observed_at"] = json!(time_us::format(f.time).map_err(invalid)?);
                }
            }
        }
    }
    apply_flows(flows, pending, points)
}
fn apply_flows(
    flows: Vec<Flow>,
    pending: i64,
    points: &mut [Value],
) -> Result<Value, AnalysisError> {
    let first = points
        .first()
        .and_then(|p| p["observed_at"].as_str())
        .map(time_us::parse)
        .transpose()
        .map_err(invalid)?;
    let last = points
        .last()
        .and_then(|p| p["observed_at"].as_str())
        .map(time_us::parse)
        .transpose()
        .map_err(invalid)?;
    let relevant = flows
        .iter()
        .filter(|f| first.is_some_and(|s| f.time > s) && last.is_some_and(|e| f.time <= e))
        .copied()
        .collect::<Vec<_>>();
    if !relevant.is_empty() {
        adjust_curve(&relevant, points)?;
    }
    Ok(
        json!({"method":"modified_dietz","approximate":!relevant.is_empty(),"pending":pending,
        "flows":relevant.iter().map(|f| Ok(json!({"occurred_at":time_us::format(f.time).map_err(invalid)?,"amount":f.amount}))).collect::<Result<Vec<_>,AnalysisError>>()?}),
    )
}
fn adjust_curve(flows: &[Flow], points: &mut [Value]) -> Result<(), AnalysisError> {
    let Some(base) = points.first() else {
        return Ok(());
    };
    let mut previous_time = timestamp(base, "observed_at")?;
    let mut previous_equity = base["account_equity"].as_f64();
    let mut factor = Some(1.0);
    let mut adjacent_valid = previous_equity.is_some();
    for p in points.iter_mut().skip(1) {
        let time = timestamp(p, "observed_at")?;
        let equity = p["account_equity"].as_f64();
        let ret = match (previous_equity, equity) {
            (Some(a), Some(b)) if time > previous_time => {
                interval(flows, previous_time, time, a, b)
            }
            (_, Some(_)) if time == previous_time => Some(0.0),
            _ => None,
        };
        if equity.is_some() {
            factor = factor
                .zip(ret)
                .map(|(v, r)| v * (1.0 + r))
                .filter(|v| v.is_finite());
        }
        p["account_return"] = json!(equity.and(factor).map(|f| f - 1.0));
        p["account_daily_return"] = json!(ret.filter(|_| adjacent_valid && time > previous_time));
        p["difference"] = json!(p["account_return"]
            .as_f64()
            .zip(p["portfolio_return"].as_f64())
            .map(|(a, b)| a - b));
        adjacent_valid = equity.is_some();
        if equity.is_some() {
            previous_equity = equity;
            previous_time = time;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_daily_pnl_uses_opening_then_previous_mark() {
        let c = crate::migrations::test_database();
        for (at, amount, source) in [
            ("2026-11-27T09:00:00+08:00", 100000.0, "signal_opening"),
            ("2026-11-27T14:40:39+08:00", 99883.63, "signal_follow"),
        ] {
            let request = json!({"account_assets":{"total_asset":amount,"source":source}});
            crate::asset_ops::write_manual_snapshot(&c, 1, at, &request).unwrap();
        }
        deposit(&c, "2026-11-30T12:00:00+08:00", 500.0);
        let mut pnl = SignalDailyPnl::new(&c, 1).unwrap();
        let first = pnl.evaluate("2026-11-27T14:40:39+08:00", 99883.63).unwrap();
        assert_eq!(first["basis"], "opening");
        assert_eq!(first["amount"], -116.37);
        let second = pnl.evaluate("2026-11-30T10:00:00+08:00", 99900.0).unwrap();
        assert_eq!(second["basis"], "previous_mark");
        assert_eq!(second["amount"], 16.37);
        let later = pnl.evaluate("2026-11-30T14:40:39+08:00", 99883.63).unwrap();
        assert_eq!(later["unavailable_reason"], "cash_flow");
    }

    #[test]
    fn settlement_deposit_does_not_become_profit_before_1515() {
        let c = crate::migrations::test_database();
        let item = json!({"day":"2026-11-27","amount":20000.0});
        let now = time_us::parse("2026-11-27T16:00:00+08:00").unwrap();
        let mut points = [
            json!({"date":"2026-11-26","observed_at":"2026-11-26T15:00:00+08:00","account_equity":100000.0}),
            json!({"date":"2026-11-27","observed_at":"2026-11-27T14:58:00+08:00","account_equity":121000.0}),
        ];
        apply_statement(&c, 1, &item, now).unwrap();
        adjust(&c, 1, &mut points).unwrap();
        assert_eq!(points[1]["account_daily_return"], 0.01);
        let observation =
            json!({"created_at":points[1]["observed_at"],"assets":{"total_asset":121000.0}});
        let pnl = live_pnl(&c, 1, &observation, &json!({"points":points}))
            .unwrap()
            .unwrap();
        assert_eq!(pnl.amount, 1000.0);
        assert_eq!(pnl.rate(), 0.01);
    }

    fn deposit(c: &Connection, at: &str, amount: f64) {
        c.execute(
            "INSERT INTO account_cash_flow(account_id,direction,amount,occurred_at_us,
                 source,status,created_at_us,updated_at_us)
             VALUES(1,'deposit',?1,?2,'manual','active',?2,?2)",
            params![amount, time_us::parse(at).unwrap()],
        )
        .unwrap();
    }

    #[test]
    fn live_pnl_waits_for_post_deposit_equity_and_weights_capital() {
        let c = crate::migrations::test_database();
        let summary = json!({"points":[
            {"date":"2026-11-26","observed_at":"2026-11-26T18:00:00+08:00","account_equity":100.0}
        ]});
        let before =
            json!({"created_at":"2026-11-27T05:00:00+08:00","assets":{"total_asset":100.0}});
        let after =
            json!({"created_at":"2026-11-27T18:00:00+08:00","assets":{"total_asset":155.0}});
        deposit(&c, "2026-11-27T06:00:00+08:00", 50.0);

        assert!(live_pnl(&c, 1, &before, &summary).unwrap().is_none());
        let pnl = live_pnl(&c, 1, &after, &summary).unwrap().unwrap();
        assert_eq!(pnl.amount, 5.0);
        assert_eq!(pnl.rate(), 0.04);
    }

    #[test]
    fn full_withdrawal_then_deposit_keeps_cumulative_returns() {
        let flows = [
            Flow {
                statement: false,
                time: time_us::parse("2026-01-02T09:00:00+08:00").unwrap(),
                amount: -100.0,
            },
            Flow {
                statement: false,
                time: time_us::parse("2026-01-02T21:00:00+08:00").unwrap(),
                amount: 100.0,
            },
        ];
        let mut points = [(1, 100.0), (2, 0.0), (3, 110.0), (4, 121.0)]
            .into_iter()
            .map(|(day, equity)| {
                json!({"observed_at":format!("2026-01-{day:02}T09:00:00+08:00"),"account_equity":equity})
            })
            .collect::<Vec<_>>();
        adjust_curve(&flows, &mut points).unwrap();
        for (point, expected) in points.iter().skip(1).zip([0.0, 0.2, 0.32]) {
            let actual = point["account_return"]
                .as_f64()
                .expect("valid invested capital");
            assert!((actual - expected).abs() < 1e-12, "{point}");
        }
        // The mid-period deposit contributes 50 of invested capital for a gain of 10.
        assert_eq!(points[2]["account_daily_return"], 0.2);
        assert_eq!(points[3]["account_daily_return"], 0.1);
    }
}

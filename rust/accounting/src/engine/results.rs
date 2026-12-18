//! 只在对外输出时生成订单及逐笔明细。结算直接读取执行归属和当前账本。
use super::*;
use crate::activity::{OrderRow, TradeRow};

pub type EvidenceView = (String, String, String, String, f64, f64, String, f64);
type Quantities = (
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<bool>,
);
pub type ResultRow = (
    String,
    &'static str,
    Quantities,
    Option<(String, String)>,
    Vec<OrderRow>,
    Vec<TradeRow>,
);

/// 自有快照。外部模型和渠道回调只在释放账本借用后构造。
pub struct Summary {
    pub rows: Vec<(
        ResultRow,
        crate::conclusion::Decision,
        Option<crate::sizing::Sizing>,
    )>,
    pub status: &'static str,
    pub error: Option<String>,
    pub reason_code: Option<String>,
    pub outcome_reason: Option<String>,
    pub refresh_error: Option<String>,
    pub unavailable: bool,
    pub empty_clear: bool,
}
pub(super) use crate::conclusion::CLOSED;

fn reason(row: &ResultRow) -> Option<&str> {
    row.3.as_ref().map(|r| r.0.as_str())
}

fn skipped(r: &ResultRow) -> bool {
    crate::conclusion::normal_skip(
        r.1,
        reason(r) == Some(CLOSED),
        !r.4.is_empty() || !r.5.is_empty(),
    )
}

fn summarize(
    rows: &[ResultRow],
    refresh: Option<&Failure>,
) -> (&'static str, Option<String>, Option<String>) {
    let failed: Vec<_> = rows
        .iter()
        .filter(|r| !crate::conclusion::success(r.1))
        .collect();
    let n = failed.len();
    let only_closed = n > 0
        && failed.iter().all(|r| {
            r.1 == "BLOCKED" && reason(r) == Some(CLOSED) && r.4.is_empty() && r.5.is_empty()
        });
    let success = rows.iter().any(|r| r.1 == "SUCCEEDED");
    let status = if rows.iter().any(|r| r.1 == "PARTIAL")
        || n > 0 && success
        || only_closed && rows.len() > n
    {
        "PARTIAL"
    } else if failed.iter().any(|r| r.1 == "FAILED") {
        "FAILED"
    } else if n > 0 {
        "BLOCKED"
    } else if success {
        "SUCCEEDED"
    } else {
        "NOOP"
    };
    let mut message = if only_closed && status == "PARTIAL" {
        Some(format!("部分品种休市，{n} 个品种未处理"))
    } else if n == 0 {
        None
    } else if n == 1 {
        failed[0].3.as_ref().map(|r| r.1.clone())
    } else if status == "BLOCKED" {
        if failed.iter().all(|r| r.3 == failed[0].3) {
            failed[0]
                .3
                .as_ref()
                .map(|r| format!("{}，{n} 个品种未执行", r.1))
        } else {
            Some(format!("{n} 个品种执行受阻"))
        }
    } else {
        Some(format!("{n} 个品种执行未成功"))
    };
    if let Some(err) = refresh {
        let independent = !rows.is_empty()
            && (rows.iter().all(skipped)
                || rows
                    .iter()
                    .all(|r| r.2 .3.is_some() && crate::conclusion::success(r.1)));
        if !independent && !matches!(status, "BLOCKED" | "FAILED") {
            let progress = success
                || status == "PARTIAL"
                || rows.iter().any(|r| !r.4.is_empty() || !r.5.is_empty());
            message.get_or_insert_with(|| err.message.clone());
            return (
                if progress { "PARTIAL" } else { "FAILED" },
                message,
                Some(err.code.clone()),
            );
        }
    }
    let code = if (only_closed && status == "PARTIAL" && refresh.is_none())
        || (n == 0 && rows.iter().any(skipped))
    {
        Some(CLOSED.to_owned())
    } else if status == "BLOCKED" && failed.iter().all(|r| reason(r) == reason(failed[0])) {
        reason(failed[0]).map(str::to_owned)
    } else {
        None
    };
    (status, message, code)
}

impl Resident {
    pub(super) fn trade_rows<'a>(&self, keys: impl Iterator<Item = &'a Key>) -> Vec<TradeRow> {
        let mut rows = Vec::new();
        for k in keys {
            let order = self.account.orders[k].read();
            for (id, entity) in &order.fills {
                let t = entity.read();
                rows.push((t.booked, order.fill_row(id, &t)));
            }
        }
        rows.sort_by_key(|row| row.0);
        rows.into_iter().map(|(_, t)| t).collect()
    }

    pub fn engine_results(&self, run: &str) -> LedgerResult<Summary> {
        let d = self.driver(run)?;
        if d.stage != Stage::Finish {
            return Err(runtime("账户尚未完成执行"));
        }
        let unavailable = (!self.readable(None)).then(|| {
            Failure::blocked(
                "COMMON.POSITION.UNCONFIRMED",
                "委托与成交尚未核清，暂不可用整户持仓",
            )
        });
        let refresh = d.refresh_error.as_ref().or(unavailable.as_ref());
        let mut rows = Vec::new();
        for (symbol, target, code, message, blocked) in &d.rejections {
            let orders = self.pending(Some(symbol));
            let status = if code == CLOSED && orders.is_empty() {
                "NOOP"
            } else if *blocked {
                "BLOCKED"
            } else {
                "FAILED"
            };
            rows.push((
                symbol.clone(),
                status,
                (None, *target, None, None, None),
                Some((code.clone(), message.clone())),
                orders,
                vec![],
            ));
        }
        let degraded = refresh.is_some() && self.account.settled(None);
        let mut by_symbol: HashMap<_, Vec<_>> = HashMap::new();
        for (key, owner) in &self.session.execution.owned {
            by_symbol.entry(&key.0).or_default().push((key, owner.seq));
        }
        for job in &d.jobs {
            let mut owned = by_symbol.remove(&job.symbol).unwrap_or_default();
            owned.sort_unstable_by_key(|(_, seq)| *seq);
            let mut evidence = Vec::new();
            let mut orders = Vec::new();
            let mut keys = Vec::with_capacity(owned.len());
            for (key, _) in owned {
                if let Some(o) = self.account.orders.get(key) {
                    keys.push(key);
                    let o = o.read();
                    orders.push(o.row(key));
                    evidence.push(o.evidence(key));
                }
            }
            self.session.activity.enrich(&mut orders, &self.account)?;
            let trades = self.trade_rows(keys.into_iter());
            let task = self.session.execution.symbols.get(&job.symbol);
            let start = task.map(|t| t.baseline);
            let target = job.opening.or_else(|| task.and_then(|t| t.goal()));
            let (net, outcome) = self.settlement(&job.symbol, &evidence, degraded);
            let (expected, confirmed, terminal, progress, rejected, reached) = outcome;
            let actual = (net.is_finite() && confirmed != Some(false)).then_some(net);
            let mut failure = job.error.clone();
            let resting = job.resting && !terminal;
            if failure.is_none() {
                failure = if rejected {
                    Some(Failure::failed("报单被拒绝"))
                } else if resting {
                    Some(Failure::blocked(
                        "COMMON.ORDER.RESTING",
                        "限价单继续排队，目标尚未成交",
                    ))
                } else if !terminal {
                    Some(Failure::failed("订单最终状态尚未确认（含撤单结果未知）"))
                } else if job.option {
                    (!job.leg.exercise_done && target.is_some_and(|v| v > 0.))
                        .then(|| Failure::failed("期权指令未确认"))
                } else if actual.is_none() {
                    Some(refresh.cloned().unwrap_or_else(|| {
                        Failure::blocked("COMMON.POSITION.UNCONFIRMED", "最终持仓尚未确认")
                    }))
                } else if !reached || job.opening.is_some() {
                    Some(Failure::blocked(
                        "COMMON.TARGET.NOT_REACHED",
                        match (actual, target) {
                            (Some(net), Some(goal)) => {
                                format!("目标未完成，持仓 {net}，目标 {goal}")
                            }
                            _ => "目标未完成".to_owned(),
                        },
                    ))
                } else {
                    None
                };
            }
            let status = match &failure {
                None if orders.is_empty() && trades.is_empty() && !job.leg.exercise_done => "NOOP",
                None => "SUCCEEDED",
                Some(_) if progress && task.is_some() => "PARTIAL",
                Some(f)
                    if f.blocked && orders.is_empty() && f.code != "COMMON.TARGET.NOT_REACHED" =>
                {
                    "BLOCKED"
                }
                Some(_) => "FAILED",
            };
            let quantities = if job.option {
                (None, target, None, None, None)
            } else {
                (start, target, actual, expected, confirmed)
            };
            rows.push((
                job.symbol.clone(),
                status,
                quantities,
                failure.map(|f| (f.code, f.message)),
                orders,
                trades,
            ));
        }
        let resolved = self.resolved_positions();
        let clear = d.clearing && refresh.is_none();
        let mut first = HashMap::new();
        if clear || !d.unresolved.is_empty() || !resolved.is_empty() {
            for (i, row) in rows.iter().enumerate() {
                first.entry(row.0.clone()).or_insert(i);
            }
        }
        for (symbol, qty) in &d.unresolved {
            let issue = Some((
                "COMMON.POSITION.UNCONFIRMED".to_owned(),
                format!("前次执行预期持仓 {qty} 尚未确认"),
            ));
            if let Some(&i) = first.get(symbol) {
                let row = &mut rows[i];
                row.1 = "BLOCKED";
                row.3 = issue;
                row.2 .2 = None;
            } else {
                first.insert(symbol.clone(), rows.len());
                rows.push((
                    symbol.clone(),
                    "BLOCKED",
                    (None, None, None, None, None),
                    issue,
                    vec![],
                    vec![],
                ));
            }
        }
        if clear {
            let mut remaining: Vec<_> = self
                .held_symbols()?
                .into_iter()
                .filter(|s| !d.targets.excluded(s) && !first.contains_key(s))
                .collect();
            remaining.sort_unstable();
            for s in remaining {
                let issue = Some((
                    "COMMON.TARGET.NOT_REACHED".to_owned(),
                    "清仓收尾时发现未纳入计划的持仓".to_owned(),
                ));
                first.insert(s.clone(), rows.len());
                rows.push((
                    s,
                    "FAILED",
                    (None, Some(0.), None, None, None),
                    issue,
                    vec![],
                    vec![],
                ));
            }
        }
        for (symbol, qty) in resolved {
            if let Some(&i) = first.get(&symbol) {
                let row = &mut rows[i];
                if row.4.is_empty() {
                    row.2 .2 = Some(qty);
                    row.2 .3 = Some(qty);
                    row.2 .4 = Some(true);
                }
            } else {
                rows.push((
                    symbol,
                    "NOOP",
                    (None, None, Some(qty), Some(qty), Some(true)),
                    None,
                    vec![],
                    vec![],
                ));
            }
        }
        let (status, error, code) = summarize(&rows, refresh);
        let empty_clear = clear && rows.is_empty();
        let outcome = crate::conclusion::outcome_from_status(status);
        let skipped = if crate::conclusion::success(status) {
            rows.iter().filter(|r| skipped(r)).count()
        } else {
            0
        };
        let outcome_reason = crate::conclusion::skip_message(skipped).or_else(|| {
            rows.iter()
                .filter(|r| crate::conclusion::outcome_from_status(r.1) == outcome)
                .filter_map(|r| r.3.as_ref().map(|v| &v.1))
                .find(|text| !text.is_empty())
                .cloned()
        });
        let rows = rows
            .into_iter()
            .map(|row| {
                let plan = d.evidence.get(&row.0);
                let decision = crate::conclusion::decision(
                    &row,
                    plan.is_some_and(|p| p.strategy),
                    plan.is_some(),
                );
                let sizing = plan
                    .and_then(|p| p.sizing.as_ref())
                    .filter(|s| s.mode != "delta")
                    .cloned();
                (row, decision, sizing)
            })
            .collect();
        Ok(Summary {
            rows,
            status,
            error,
            reason_code: code,
            outcome_reason,
            refresh_error: refresh.map(|e| e.message.clone()),
            unavailable: unavailable.is_some(),
            empty_clear,
        })
    }
}

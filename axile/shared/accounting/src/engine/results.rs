//! 执行结论与委托。逐笔明细由账户账本提供。
use super::*;
use crate::activity::OrderRow;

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
);

/// 自有快照。外部模型和交易接口回调只在释放账本借用后构造。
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
    pub unavailable: bool,
    pub empty_clear: bool,
}
pub(super) use crate::conclusion::CLOSED;

fn reason(row: &ResultRow) -> Option<&str> {
    row.3.as_ref().map(|r| r.0.as_str())
}

fn skipped(r: &ResultRow) -> bool {
    crate::conclusion::normal_skip(r.1, reason(r) == Some(CLOSED), !r.4.is_empty())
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
        && failed
            .iter()
            .all(|r| r.1 == "BLOCKED" && reason(r) == Some(CLOSED) && r.4.is_empty());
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
            let progress = success || status == "PARTIAL" || rows.iter().any(|r| !r.4.is_empty());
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
    pub(super) fn settlement_issue(&self) -> Option<Failure> {
        (!self.readable(None)).then(|| {
            Failure::blocked(
                "COMMON.POSITION.UNCONFIRMED",
                "委托与成交尚未核清，暂不可用整户持仓",
            )
        })
    }

    pub fn result_orders(
        &self,
        symbol: Option<&str>,
    ) -> (Vec<OrderRow>, Vec<crate::execution::Evidence>) {
        let mut owned: Vec<_> = self
            .session
            .execution
            .owned
            .iter()
            .filter(|(k, _)| symbol.is_none_or(|s| k.0 == s))
            .collect();
        owned.sort_unstable_by_key(|(_, o)| o.seq);
        let mut orders = Vec::new();
        let mut evidence = Vec::new();
        for (key, _) in owned {
            if let Some(o) = self.account.orders.get(key) {
                let o = o.read();
                orders.push(o.row(key));
                evidence.push(o.evidence(key));
            }
        }
        self.session.activity.enrich(&mut orders, &self.account);
        (orders, evidence)
    }
}

impl Driver {
    pub fn engine_results(&self, book: &Resident, run: &str) -> LedgerResult<Summary> {
        self.require_owner(book, run)?;
        if self.stage != Stage::Finish {
            return Err(runtime("账户尚未完成执行"));
        }
        let unavailable = book.settlement_issue();
        let refresh = self.refresh_error.as_ref().or(unavailable.as_ref());
        let degraded = refresh.is_some() && book.settled();
        let mut rows = Vec::new();
        for (symbol, (start, base)) in &self.retained {
            let actual = book.settlement_position(symbol, degraded).map(|p| p.0);
            rows.push((
                symbol.clone(),
                "NOOP",
                (Some(*start), Some(*base), actual, None, None),
                None,
                vec![],
            ));
        }
        for (symbol, target, code, message, blocked) in &self.rejections {
            let orders = book.session.active(Some(symbol), true);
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
            ));
        }
        for job in &self.jobs {
            let (orders, evidence) = book.result_orders(Some(&job.instance.symbol));
            let task = job.target.plan.baseline.map(|_| &job.target.plan);
            let start = job.target.plan.baseline;
            let previous = job.reduction.as_ref().and_then(|r| r.original_target);
            let target = previous
                .or(job.opening)
                .or_else(|| task.and_then(|t| t.goal()));
            let (net, outcome) = book.settlement(&job.instance.symbol, task, &evidence, degraded);
            let (expected, confirmed, terminal, progress, rejected, reached) = outcome;
            let actual = (net.is_finite() && confirmed != Some(false)).then_some(net);
            let mut failure = job.instance.error.clone();
            let resting = job.instance.resting && !terminal;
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
                } else if job.instance.option {
                    (!job.instance.exercise_done && target.is_some_and(|v| v > 0.))
                        .then(|| Failure::failed("期权指令未确认"))
                } else if confirmed == Some(false) || actual.is_none() {
                    Some(refresh.cloned().unwrap_or_else(|| {
                        Failure::blocked("COMMON.POSITION.UNCONFIRMED", "最终持仓尚未确认")
                    }))
                } else if !reached || job.opening.is_some() {
                    let effective = job.opening.or_else(|| task.and_then(|t| t.goal()));
                    Some(Failure::blocked(
                        "COMMON.TARGET.NOT_REACHED",
                        match (actual, effective) {
                            (Some(_), Some(0.0)) if job.target.plan.clear_sides => {
                                let (_, long, short, ..) =
                                    book.position_quantities(&job.instance.symbol)?;
                                format!("清仓未完成，剩余多仓 {long}，空仓 {short}")
                            }
                            (Some(net), Some(goal)) => {
                                format!("目标未完成，持仓 {net}，目标 {goal}")
                            }
                            _ => "目标未完成".to_owned(),
                        },
                    ))
                } else if previous.is_some() {
                    Some(Failure::blocked(
                        "COMMON.TARGET.PREEMPTED",
                        "原调仓目标已被接管，减仓目标已完成",
                    ))
                } else {
                    None
                };
            }
            let status = match &failure {
                None if orders.is_empty() && !job.instance.exercise_done => "NOOP",
                None => "SUCCEEDED",
                Some(_) if progress && task.is_some() => "PARTIAL",
                Some(f)
                    if f.blocked && orders.is_empty() && f.code != "COMMON.TARGET.NOT_REACHED" =>
                {
                    "BLOCKED"
                }
                Some(_) => "FAILED",
            };
            let quantities = if job.instance.option {
                (None, target, None, None, None)
            } else {
                (start, target, actual, expected, confirmed)
            };
            rows.push((
                job.instance.symbol.clone(),
                status,
                quantities,
                failure.map(|f| (f.code, f.message)),
                orders,
            ));
        }
        for direct in &self.direct {
            let instance = &direct.instance;
            let symbol = &instance.symbol;
            let (orders, evidence) = book.result_orders(Some(symbol));
            let net = book
                .settlement_position(symbol, degraded)
                .map_or(f64::NAN, |p| p.0);
            let (expected, confirmed, terminal, progress, rejected, _) =
                crate::execution::outcome(direct.baseline, net, None, &evidence);
            let failure = instance.error.clone().or_else(|| {
                if rejected {
                    Some(Failure::failed("自主委托被拒绝"))
                } else if !terminal || !net.is_finite() || confirmed == Some(false) {
                    Some(Failure::blocked(
                        "COMMON.POSITION.UNCONFIRMED",
                        "自主交易终态或持仓未核清",
                    ))
                } else {
                    None
                }
            });
            let status = match &failure {
                None if orders.is_empty() => "NOOP",
                None => "SUCCEEDED",
                Some(_) if progress => "PARTIAL",
                Some(f) if f.blocked => "BLOCKED",
                Some(_) => "FAILED",
            };
            rows.push((
                symbol.clone(),
                status,
                (
                    Some(direct.baseline),
                    None,
                    (net.is_finite() && confirmed != Some(false)).then_some(net),
                    expected,
                    confirmed,
                ),
                failure.map(|f| (f.code, f.message)),
                orders,
            ));
        }
        if self.clearing && refresh.is_none() {
            let targets = self.targets()?;
            let mut remaining: Vec<_> = book
                .held_symbols()?
                .into_iter()
                .filter(|s| !targets.excluded(s) && !rows.iter().any(|r| &r.0 == s))
                .collect();
            remaining.sort_unstable();
            for s in remaining {
                let issue = Some((
                    "COMMON.TARGET.NOT_REACHED".to_owned(),
                    "清仓收尾时发现未纳入计划的持仓".to_owned(),
                ));
                rows.push((
                    s,
                    "FAILED",
                    (None, Some(0.), None, None, None),
                    issue,
                    vec![],
                ));
            }
        }
        let (status, error, code) = summarize(&rows, refresh);
        let empty_clear = self.clearing && rows.is_empty() && refresh.is_none();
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
                let plan = self.evidence.get(&row.0);
                let mut decision = crate::conclusion::decision(
                    &row,
                    !self.direct.is_empty() || plan.is_some_and(|p| p.strategy),
                    plan.is_some(),
                );
                if !self.direct.is_empty() {
                    decision.confirmation = false;
                }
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
            unavailable: refresh.is_some(),
            empty_clear,
        })
    }
}

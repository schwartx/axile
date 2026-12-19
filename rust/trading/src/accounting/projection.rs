use super::*;
use axile_accounting::control::{Receipt, Rules};

#[derive(Default)]
pub(super) struct Projection {
    seq: u64,
    fields: HashMap<usize, Py<PyDict>>,
}

pub(super) type Records<'py> = (Vec<Bound<'py, PyDict>>, Vec<Bound<'py, PyDict>>);

macro_rules! dict {
    ($py:expr, $($k:literal => $v:expr),* $(,)?) => {{
        let d = PyDict::new($py);
        $(d.set_item($k,$v)?;)*
        d
    }}
}

pub(super) fn wait_info(receipt: &Receipt) -> (i64, Vec<String>) {
    (
        (receipt.1 - receipt.0 .4).max(0),
        receipt
            .2
            .iter()
            .map(|(_, h)| format!("{}.{}", h.1, h.2 .0))
            .collect(),
    )
}

impl PyLedger {
    fn control_deltas(
        &self,
        id: &str,
        index: Option<usize>,
    ) -> PyResult<Vec<((Bucket, String), (i64, i64))>> {
        let session = self.0.control(id).map_err(error)?;
        if let Some(i) = index {
            let (receipt, source, _, _) = session
                .events
                .get(&i)
                .ok_or_else(|| PyRuntimeError::new_err("流控记录已过期"))?;
            let (_, _, op, symbol, _) = &receipt.0;
            let w = session.window(receipt.1).map_err(error)?;
            let mut rows = Vec::new();
            for local in [None, symbol.clone()]
                .into_iter()
                .take(1 + usize::from(symbol.is_some()))
            {
                for (kind, start) in [("day", &w.1), ("minute", &w.2)] {
                    let key = (
                        (
                            w.0.clone(),
                            local.clone(),
                            kind.to_string(),
                            start.clone(),
                            op.clone(),
                        ),
                        source.clone(),
                    );
                    if let Some(count) = session.deltas.get(&key) {
                        rows.push((key, *count));
                    }
                }
            }
            return Ok(rows);
        }
        Ok(session
            .deltas
            .iter()
            .map(|(key, n)| (key.clone(), *n))
            .collect())
    }
    pub(super) fn remember_fields(
        &mut self,
        id: &str,
        index: usize,
        fields: &Bound<'_, PyDict>,
    ) -> PyResult<()> {
        let state = self
            .1
            .get_mut(id)
            .ok_or_else(|| PyRuntimeError::new_err("流控会话已结束"))?;
        for i in self.0.controls.get_mut(id).unwrap().expired.drain(..) {
            state.fields.remove(&i);
        }
        if !fields.is_empty() {
            let data = state
                .fields
                .entry(index)
                .or_insert_with(|| PyDict::new(fields.py()).unbind())
                .bind(fields.py());
            for (key, value) in fields.iter() {
                if !matches!(
                    key.extract::<String>()?.as_str(),
                    "account_control_hit" | "account_control_wait_hits" | "quota_warning"
                ) {
                    data.set_item(key, value)?;
                }
            }
        }
        Ok(())
    }
    pub(super) fn update_for<'py>(
        &mut self,
        io: &Bound<'py, PyAny>,
        index: usize,
        outcome: String,
        metadata: &Bound<'py, PyDict>,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        let id = io.getattr("instance_id")?.extract::<String>()?;
        // 回报可能与 CTP 关联表淘汰并发，过期回报不再更新。
        if !self
            .0
            .control(&id)
            .map_err(error)?
            .events
            .contains_key(&index)
        {
            return Ok(None);
        }
        self.remember_fields(&id, index, metadata)?;
        let rejected = matches!(outcome.as_str(), "broker_rejected" | "broker_sync_rejected");
        self.control_outcome(&id, index, outcome)?;
        if !rejected {
            return Ok(None);
        }
        let session = self.0.control(&id).map_err(error)?;
        self.event(io, &id, session, index, &session.events[&index])
            .map(Some)
    }
    pub(super) fn blocked_for<'py>(
        &self,
        io: &Bound<'py, PyAny>,
        id: &str,
        index: usize,
        hit: &Hit,
    ) -> PyResult<(Bound<'py, PyDict>, String)> {
        let session = self.0.control(id).map_err(error)?;
        let (request, ms, ..) = &session.events[&index].0;
        let data = detail(io, session, &request.2, request.3.as_deref(), *ms, hit)?;
        let message = data.get_item("message")?.unwrap().extract()?;
        Ok((data, message))
    }
    pub(super) fn deltas_for<'py>(
        &self,
        io: &Bound<'py, PyAny>,
        id: &str,
        index: Option<usize>,
    ) -> PyResult<Vec<Bound<'py, PyDict>>> {
        let execution = io.getattr("execution_id")?.extract::<String>()?;
        self.control_deltas(id, index)?
            .into_iter()
            .map(
                |(((date, symbol, kind, start, op), source), (count, last))| {
                    let scope = if symbol.is_some() {
                        "symbol"
                    } else {
                        "account"
                    };
                    let uid = format!(
                        "{execution}:{id}:{date}:{kind}:{start}:{scope}:{}:{op}:{source}",
                        symbol.as_deref().unwrap_or("-")
                    );
                    Ok(dict!(
                        io.py(),
                        "account_id" => io.getattr("account_id")?,
                        "execution_id" => &execution,
                        "context_kind" => io.getattr("context_kind")?,
                        "source" => source,
                        "control_date" => date,
                        "bucket_type" => kind,
                        "bucket_start" => start,
                        "scope_type" => scope,
                        "symbol" => symbol,
                        "operation" => op,
                        "delta_count" => count,
                        "last_allowed_ms" => last,
                        "delta_uid" => uid,
                    ))
                },
            )
            .collect()
    }
    pub(super) fn records_for<'py>(&self, io: &Bound<'py, PyAny>) -> PyResult<Records<'py>> {
        let id = io.getattr("instance_id")?.extract::<String>()?;
        let session = self.0.control(&id).map_err(error)?;
        let mut records = Vec::new();
        for (&i, row) in &session.events {
            if ControlSession::diagnostic(row) {
                records.push(self.event(io, &id, session, i, row)?);
            }
        }
        Ok((self.deltas_for(io, &id, None)?, records))
    }
    pub(super) fn event<'py>(
        &self,
        io: &Bound<'py, PyAny>,
        id: &str,
        session: &ControlSession,
        i: usize,
        row: &AuditRow,
    ) -> PyResult<Bound<'py, PyDict>> {
        let (receipt, source, outcome, order) = row;
        let ((_, priority, op, symbol, entered), ms, waits, blocked, warning) = receipt;
        let py = io.py();
        let data = match self.1[id].fields.get(&i) {
            Some(d) => d.bind(py).copy()?,
            None => PyDict::new(py),
        };
        if let Some(order) = order {
            data.set_item("order_id", order)?;
        }
        let groups = session.groups_for(op);
        if !waits.is_empty() || !groups.is_empty() || *priority != 100 || ms > entered {
            let (elapsed, labels) = wait_info(receipt);
            data.set_item("waited_ms", elapsed)?;
            data.set_item("rules", labels)?;
            data.set_item("priority", priority)?;
            data.set_item("groups", groups)?;
        }
        if !waits.is_empty() {
            data.set_item(
                "account_control_wait_hits",
                waits
                    .iter()
                    .map(|(at, h)| detail(io, session, op, symbol.as_deref(), *at, h))
                    .collect::<PyResult<Vec<_>>>()?,
            )?;
        }
        if let Some(h) = blocked {
            data.set_item(
                "account_control_hit",
                detail(io, session, op, symbol.as_deref(), *ms, h)?,
            )?;
        }
        let (date, created) = session.control_timestamp(*ms).map_err(error)?;
        let execution = io.getattr("execution_id")?.extract::<Option<String>>()?;
        let account = io.getattr("account_id")?;
        if let Some((used, limit, percent, threshold)) = warning {
            data.set_item(
                "quota_warning",
                dict!(
                    py,
                    "account_id" => &account,
                    "execution_id" => &execution,
                    "operation" => op,
                    "control_date" => &date,
                    "timezone" => session.timezone.name(),
                    "occurred_at_ms" => ms,
                    "used" => used,
                    "limit" => limit,
                    "warning_percent" => percent,
                    "threshold_count" => threshold,
                    "remaining" => (*limit-*used).max(0),
                    "source" => "axile_local_allowed",
                ),
            )?;
        }
        let decision = if blocked.is_some() {
            "blocked"
        } else {
            "allowed"
        };
        let seq = i + 1;
        let uid = format!(
            "{}:{id}:{seq}:{op}:{}:{decision}",
            execution.as_deref().unwrap_or("None"),
            symbol.as_deref().unwrap_or("-")
        );
        Ok(dict!(
            py,
            "account_id" => account,
            "execution_id" => execution,
            "context_kind" => io.getattr("context_kind")?,
            "channel" => io.getattr("channel")?,
            "source" => source,
            "seq" => seq,
            "control_date" => date,
            "created_at" => created,
            "occurred_at_ms" => ms,
            "event_uid" => uid,
            "outcome" => outcome,
            "operation" => op,
            "symbol" => symbol,
            "decision" => decision,
            "counted" => blocked.is_none(),
            "metadata" => data,
        ))
    }
    pub(super) fn snapshot_for<'py>(
        &mut self,
        io: &Bound<'py, PyAny>,
        ms: i64,
        display: bool,
    ) -> PyResult<Bound<'py, PyDict>> {
        let id = io.getattr("instance_id")?.extract::<String>()?;
        let session = self.0.control(&id).map_err(error)?;

        let w = session.window(ms).map_err(error)?;
        let py = io.py();
        let state = self.1.get_mut(&id).unwrap();
        state.seq += 1;
        let seq = state.seq;
        let mut records = Vec::new();
        let mut warnings = Vec::new();
        let first = session
            .sequence
            .saturating_sub(if display { 100 } else { 0 });
        for (&i, row) in session.events.iter().rev() {
            if i < first && row.0 .4.is_none() {
                continue;
            }
            let event = self.event(io, &id, session, i, row)?;
            if row.0 .4.is_some() {
                warnings.push(
                    event
                        .get_item("metadata")?
                        .unwrap()
                        .get_item("quota_warning")?,
                );
            }
            if i >= first {
                records.push(event);
            }
        }
        let waiting = if display {
            self.0.quota.waiting()
        } else {
            Vec::new()
        };
        let mut queue = Vec::new();
        for ((ticket, priority, op, symbol, entered), hit) in waiting.iter().take(100) {
            let item = dict!(
                py,
                "id" => ticket,
                "priority" => priority,
                "operation" => op,
                "symbol" => symbol,
                "entered_at_ms" => entered,
                "waited_ms" => (ms-entered).max(0),
                "kind" => if hit.is_some() { "quota" } else { "queue" },
            );
            let mut hits = Vec::new();
            if let Some((at, h)) = hit {
                item.set_item("estimated_wait_ms", (h.2 .4 - (ms - at)).max(0))?;
                hits.push(detail(io, session, op, symbol.as_deref(), *at, h)?);
            }
            item.set_item("hits", hits)?;
            queue.push(item);
        }
        let rules = if display {
            rules(py, &self.0.quota.snapshot(&w), session, &w, &waiting)?
        } else {
            Vec::new()
        };
        let run = io.getattr("execution_id")?;
        Ok(dict!(
            py,
            "account_id" => io.getattr("account_id")?,
            "execution_id" => &run,
            "instance_id" => id,
            "seq" => seq,
            "incomplete" => io.getattr("monitor_incomplete")?,
            "risk_operations_blocked" => false,
            "sampled_at_ms" => ms,
            "status" => if run.is_none() { "disabled" } else { "running" },
            "timezone" => session.timezone.name(),
            "control_date" => w.0,
            "minute_start" => w.2,
            "rules" => rules,
            "waiting" => queue,
            "waiting_total" => waiting.len(),
            "records" => records,
            "quota_warnings" => warnings,
        ))
    }
}

pub(super) fn history<'py>(
    policy: &Bound<'py, PyAny>,
    baseline: Baseline,
    ms: i64,
) -> PyResult<Vec<Bound<'py, PyDict>>> {
    let session =
        ControlSession::from_policy(policy.call_method0("flow_input")?.extract()?, String::new())
            .map_err(error)?;
    let window = session.window(ms).map_err(error)?;
    let mut quota = Quota::default();
    baseline.restore(&mut quota, &window);
    rules(policy.py(), &quota, &session, &window, &[])
}

fn rules<'py>(
    py: Python<'py>,
    quota: &Quota,
    session: &ControlSession,
    w: &Window,
    waiting: &[QueueRow],
) -> PyResult<Vec<Bound<'py, PyDict>>> {
    let (mut ops, mut symbols) = quota.names();
    ops.extend(session.operations.keys().map(String::as_str));
    ops.extend(["place_order", "cancel_order"]);
    symbols.extend(waiting.iter().filter_map(|(q, _)| q.3.as_deref()));
    let mut result = Vec::new();
    let mut append = |scope: &str,
                      op: &str,
                      members: &[String],
                      symbol: Option<&str>,
                      rules: Rules|
     -> PyResult<()> {
        let template = scope == "symbol" && symbol.is_none();
        for (i, key) in ["per_day", "per_minute", "min_interval_ms"]
            .into_iter()
            .enumerate()
        {
            let rule = rules[i];
            if i == 2 && rule.is_none() {
                continue;
            }
            let limit = rule.map(|r| r.0);
            let value = if template {
                None
            } else if i == 2 {
                quota.last(members, symbol).map(|t| (w.3 - t).max(0))
            } else {
                let (kind, start) = if i == 0 {
                    ("day", &w.1)
                } else {
                    ("minute", &w.2)
                };
                Some(quota.count(members, symbol, &w.0, kind, start))
            };
            let diff = limit.zip(value).map(|(l, v)| (l - v).max(0));
            let label = if template {
                Some("每个合约")
            } else {
                symbol
            };
            result.push(dict!(
                py,
                "id" => format!("{}:{op}:{key}",label.unwrap_or(scope)),
                "operation" => op,
                "scope" => scope,
                "symbol" => label,
                "rule" => key,
                "value" => value,
                "limit" => limit,
                "remaining" => if i == 2 { None } else { diff },
                "estimated_wait_ms" => if i == 2 { diff.unwrap_or(0) } else { 0 },
                "on_trigger" => rule.map(|(_,block)|if block { "block" } else { "wait" }),
            ));
        }
        Ok(())
    };
    for op in ops {
        if matches!(op, "order_calls" | "cancel_calls") {
            continue;
        }
        let policy = session.operations.get(op);
        let members = [op.to_owned()];
        append(
            "account",
            op,
            &members,
            None,
            policy.map_or([None; 3], |p| p.1),
        )?;
        if let Some(local) = policy.and_then(|p| p.2) {
            if symbols.is_empty() {
                append("symbol", op, &members, None, local)?;
            }
            for &symbol in &symbols {
                append("symbol", op, &members, Some(symbol), local)?;
            }
        }
    }
    for (group, (limits, members)) in &session.groups {
        append("group", group, members, None, *limits)?;
    }
    for metric in ["order_calls", "cancel_calls"] {
        let value = quota.count(&[metric.to_owned()], None, &w.0, "day", &w.1);
        result.push(dict!(py,"operation"=>metric,"value"=>value,"scope"=>"calls"));
    }
    Ok(result)
}

fn detail<'py>(
    io: &Bound<'py, PyAny>,
    session: &ControlSession,
    operation: &str,
    symbol: Option<&str>,
    ms: i64,
    hit: &Hit,
) -> PyResult<Bound<'py, PyDict>> {
    let (scope, key, (rule, limit, value, blocked, delay)) = hit;
    let interval = matches!(*rule, "min_interval_ms" | "broker");
    let (date, at) = session.control_timestamp(ms).map_err(error)?;
    let (start, end) = if interval {
        (None, None)
    } else {
        let w = session.window(ms).map_err(error)?;
        let (duration, elapsed) = if *rule == "per_day" {
            (86_400_000, w.4)
        } else {
            (60_000, w.4 % 60_000)
        };
        let start = ms - elapsed;
        (
            Some(session.control_timestamp(start).map_err(error)?.1),
            Some(
                session
                    .control_timestamp(start + duration)
                    .map_err(error)?
                    .1,
            ),
        )
    };
    let account = io.getattr("account_id")?.extract::<Option<i64>>()?;
    let action = if *blocked { "block" } else { "wait" };
    let label = operation_label(operation);
    let mut message = if *blocked {
        "账户风控拦截"
    } else {
        "账户风控等待额度"
    }
    .to_string();
    if let Some(id) = account {
        message.push_str(&format!("；账户 {id}"));
    }
    if let Some(s) = symbol {
        message.push_str(&format!("；合约 {s}"));
    }
    let scope_label = match *scope {
        "symbol" => "合约级",
        "group" => "账户共享操作组：CTP 交易柜台共享操作组",
        _ => "账户级",
    };
    message.push_str(&format!("；{label}；{scope_label}，"));
    let op = if *scope == "group" {
        "共享操作"
    } else {
        label
    };
    match *rule {
        "broker" => message.push_str(&format!("柜台限流；柜台要求等待 {delay} 毫秒")),
        "min_interval_ms" => message.push_str(&format!(
            "最小{op}间隔不足；已间隔 {value} 毫秒，要求至少 {limit} 毫秒，还需等待 {delay} 毫秒"
        )),
        _ => {
            let period = if *rule == "per_day" {
                "每日"
            } else {
                "每分钟"
            };
            message.push_str(&format!(
                "{period}{op}次数已达上限；当前已用 {value} 次，上限 {limit} 次"
            ));
            if *limit == 0 {
                message.push_str("；配置上限为 0，当前规则禁止该操作");
            }
            if let (Some(start), Some(end)) = (&start, &end) {
                message.push_str(&format!(
                    "；统计日期 {date}，统计窗口 {start} 至 {end}（{}）",
                    session.timezone
                ));
                if *limit != 0 {
                    message.push_str(&format!("；重置时间 {end}"));
                    if !blocked {
                        message.push_str(&format!("；预计等待 {delay} 毫秒后重新评估"));
                    }
                }
            }
        }
    }
    message.push_str(if *blocked {
        "；本次请求未提交"
    } else {
        "；等待后重新评估额度"
    });
    Ok(dict!(
        io.py(),
        "rule_kind" => rule,
        "scope_type" => scope,
        "scope_key" => key,
        "scope_symbol" => if *scope == "symbol" { symbol } else { None },
        "operation" => operation,
        "current_value" => value,
        "limit" => limit,
        "unit" => if interval{"milliseconds"}else{"count"},
        "action" => action,
        "evaluated_at" => at,
        "account_id" => account,
        "symbol" => symbol,
        "control_date" => (!interval).then_some(date),
        "timezone" => session.timezone.name(),
        "window_start" => start,
        "window_end" => end,
        "retry_after_ms" => (*limit!=0).then_some(*delay),
        "message" => message,
    ))
}

fn operation_label(op: &str) -> &str {
    match op {
        "place_order" => "下单",
        "cancel_order" => "撤单",
        "cancel_order_ctp" => "撤单",
        "query_order" => "查询订单",
        "query_orders" => "查询订单",
        "query_trades" => "查询成交",
        "ctp_query_trades" => "查询成交",
        "query_account" => "查询账户",
        "query_positions" => "查询持仓",
        "query_depth_market_data" => "查询行情快照",
        "query_commission_rates" => "查询手续费率",
        "query_margin_rates" => "查询保证金率",
        "query_instruments" => "查询合约",
        "authenticate" => "认证",
        "trader_login" => "交易登录",
        "query_settlement_status" => "查询结算状态",
        "confirm_settlement" => "确认结算",
        "query_settlement_info" => "查询结算信息",
        "option_exercise" => "期权行权",
        "option_abandon" => "放弃期权行权",
        "option_self_close" => "期权自对冲",
        "cancel_option_exercise" => "撤销期权行权",
        "cancel_option_abandon" => "撤销放弃期权行权",
        "cancel_option_self_close" => "撤销期权自对冲",
        _ => op,
    }
}

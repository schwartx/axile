//! 额度监控采样及规则命中详情。
use super::*;

impl Counters {
    // 同一账户的队列可以包含多个不同配置的会话。命中详情使用各自的时区和规则。
    pub(crate) fn waiting_for(
        &self,
        account: Option<u128>,
        ms: i64,
    ) -> Result<(Vec<wire::Waiting>, u64)> {
        let waiting = self.flow.quota.waiting_entries();
        let total = waiting.len() as u64;
        let mut queue = Vec::new();
        for (owner, (ticket, priority, op, symbol, entered), hit) in waiting.take(100) {
            let mut item = wire::Waiting {
                id: *ticket,
                priority: *priority,
                operation: op.clone(),
                symbol: symbol.clone(),
                entered_at_ms: *entered,
                waited_ms: (ms - entered).max(0),
                kind: if hit.is_some() { "quota" } else { "queue" }.into(),
                ..Default::default()
            };
            if let Some((at, h)) = hit {
                item.estimated_wait_ms = Some((h.2 .4 - (ms - at)).max(0));
                item.hits.push(detail(
                    account,
                    self.flow.control(owner)?,
                    op,
                    symbol.as_deref(),
                    *at,
                    h,
                )?);
            }
            queue.push(item);
        }
        Ok((queue, total))
    }

    pub(super) fn snapshot_for(
        &mut self,
        io: &Identity,
        ms: i64,
        display: bool,
    ) -> Result<wire::Snapshot> {
        let id = io.instance_id.clone();
        let session = self.flow.control(&id)?;
        let w = session.window(ms)?;
        let state = self.snapshots.get_mut(&id).unwrap();
        state.seq += 1;
        let (seq, incomplete) = (state.seq, state.incomplete);
        let mut records = Vec::new();
        let mut warnings = Vec::new();
        let first = session
            .sequence
            .saturating_sub(if display { 100 } else { 0 });
        for (&i, row) in session.events.iter().rev() {
            if i < first && row.0 .4.is_none() {
                continue;
            }
            let event = Self::event(io, session, i, row)?;
            if let Some(warning) = event
                .metadata
                .as_ref()
                .and_then(|m| m.quota_warning.as_ref())
            {
                warnings.push(warning.clone());
            }
            if i >= first {
                records.push(event);
            }
        }
        let (queue, waiting_total, rules) = if display {
            let (queue, total) = self.waiting_for(io.account_id, ms)?;
            let rules = axile_storage::quota_rules(
                &self.flow.quota,
                session,
                &w,
                &self.flow.quota.waiting(),
            );
            (queue, total, rules)
        } else {
            Default::default()
        };
        let run = &io.execution_id;
        Ok(wire::Snapshot {
            account_id: io.account_id.unwrap() as i64,
            execution_id: run.clone(),
            instance_id: id,
            seq,
            incomplete,
            sampled_at_ms: ms,
            status: if run.is_none() { "disabled" } else { "running" }.into(),
            timezone: session.timezone.name().into(),
            control_date: w.0,
            minute_start: w.2,
            rules,
            waiting: queue,
            waiting_total,
            records,
            quota_warnings: warnings,
            ..Default::default()
        })
    }
}

pub(super) fn detail(
    account: Option<u128>,
    session: &ControlSession,
    operation: &str,
    symbol: Option<&str>,
    ms: i64,
    hit: &Hit,
) -> Result<wire::Hit> {
    let (scope, key, (rule, limit, value, blocked, delay)) = hit;
    let interval = matches!(*rule, "min_interval_ms" | "broker");
    let (date, at) = session.control_timestamp(ms)?;
    let (start, end) = if interval {
        (None, None)
    } else {
        let w = session.window(ms)?;
        let (duration, elapsed) = if *rule == "per_day" {
            (86_400_000, w.4)
        } else {
            (60_000, w.4 % 60_000)
        };
        let start = ms - elapsed;
        (
            Some(session.control_timestamp(start)?.1),
            Some(session.control_timestamp(start + duration)?.1),
        )
    };
    let action = if *blocked { "block" } else { "wait" };
    let label = axile_storage::operation_label(operation);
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
        "group" => "账户共享操作组",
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
    Ok(wire::Hit {
        rule_kind: (*rule).into(),
        scope_type: (*scope).into(),
        scope_key: key.clone(),
        scope_symbol: symbol.filter(|_| *scope == "symbol").map(str::to_owned),
        operation: operation.into(),
        current_value: *value,
        limit: *limit,
        unit: if interval { "milliseconds" } else { "count" }.into(),
        action: action.into(),
        evaluated_at: at,
        account_id: account.map(|id| id as i64),
        symbol: symbol.map(str::to_owned),
        control_date: (!interval).then_some(date),
        timezone: session.timezone.name().into(),
        window_start: start,
        window_end: end,
        retry_after_ms: (*limit != 0).then_some(*delay),
        message,
    })
}

//! 额度监控采样及规则命中详情。
use super::*;

impl PyRisk {
    pub(super) fn snapshot_for(
        &mut self,
        io: &Bound<'_, PyAny>,
        ms: i64,
        display: bool,
    ) -> PyResult<Value> {
        let id = io.getattr("instance_id")?.extract::<String>()?;
        let session = self.0.control(&id).map_err(error)?;
        let w = session.window(ms).map_err(error)?;
        let state = self.1.get_mut(&id).unwrap();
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
            let event = self.event(io, &id, session, i, row)?;
            if row.0 .4.is_some() {
                warnings.push(event["metadata"]["quota_warning"].clone());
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
            let mut item = json!({
                "id":ticket,"priority":priority,"operation":op,"symbol":symbol,
                "entered_at_ms":entered,"waited_ms":(ms-entered).max(0),
                "kind":(if hit.is_some() {"quota"} else {"queue"}),"hits":[],
            });
            if let Some((at, h)) = hit {
                item["estimated_wait_ms"] = json!((h.2 .4 - (ms - at)).max(0));
                item["hits"] =
                    Value::Array(vec![detail(io, session, op, symbol.as_deref(), *at, h)?]);
            }
            queue.push(item);
        }
        let rules = if display {
            axile_storage::quota_rules(&self.0.quota, session, &w, &waiting)
        } else {
            Vec::new()
        };
        let run = io.getattr("execution_id")?.extract::<Option<String>>()?;
        Ok(json!({
            "account_id":io.getattr("account_id")?.extract::<Option<u128>>()?,
            "execution_id":run,"instance_id":id,"seq":seq,"incomplete":incomplete,
            "risk_operations_blocked":false,"sampled_at_ms":ms,
            "status":(if run.is_none() {"disabled"} else {"running"}),
            "timezone":session.timezone.name(),"control_date":w.0,"minute_start":w.2,
            "rules":rules,"waiting":queue,"waiting_total":waiting.len(),"records":records,
            "quota_warnings":warnings,
        }))
    }
}

pub(super) fn detail<'py>(
    io: &Bound<'py, PyAny>,
    session: &ControlSession,
    operation: &str,
    symbol: Option<&str>,
    ms: i64,
    hit: &Hit,
) -> PyResult<Value> {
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
    let account = io.getattr("account_id")?.extract::<Option<u128>>()?;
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
    Ok(json!({
        "rule_kind": rule,
        "scope_type": scope,
        "scope_key": key,
        "scope_symbol": (if *scope == "symbol" { symbol } else { None }),
        "operation": operation,
        "current_value": value,
        "limit": limit,
        "unit": (if interval{"milliseconds"}else{"count"}),
        "action": action,
        "evaluated_at": at,
        "account_id": account,
        "symbol": symbol,
        "control_date": ((!interval).then_some(date)),
        "timezone": (session.timezone.name()),
        "window_start": start,
        "window_end": end,
        "retry_after_ms": ((*limit!=0).then_some(*delay)),
        "message": message,
    }))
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

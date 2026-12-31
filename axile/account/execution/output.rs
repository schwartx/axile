//! 账户执行结论取自同一批品种结果，保留委托和首笔行情的原生快照。
use super::driver::Run;
use super::ledger::snapshot;
use axile_accounting::{
    assets::Conversion,
    conclusion,
    engine::{ResultRow, Summary},
    sizing::Sizing,
};
use axile_storage::number_value;
use serde_json::{json, Value};

fn summary_fields(summary: &Summary, empty: bool) -> Value {
    let memory = if summary.empty_clear && empty {
        json!({"message":"当前账户无持仓，无需清仓"})
    } else {
        json!({})
    };
    json!({
        "status":summary.status, "error":summary.error, "reason_code":summary.reason_code,
        "outcome_reason":summary.outcome_reason, "memory":memory, "symbol_results":{}
    })
}

fn number(value: Option<f64>) -> Value {
    value.map_or(Value::Null, number_value)
}

fn symbol_fields(
    row: &ResultRow,
    decision: &conclusion::Decision,
) -> crate::runtime::Result<Value> {
    let (symbol, state, (start, target, final_volume, expected, confirmed), issue, _) = row;
    let outcome = conclusion::outcome_from_status(state)
        .ok_or_else(|| crate::runtime::Error::invalid("无效执行状态"))?;
    Ok(json!({
        "symbol":symbol, "status":state, "start_volume":number(*start),
        "target_volume":number(*target), "final_volume":number(*final_volume),
        "expected_volume":number(*expected), "position_confirmed":confirmed,
        "reason_code":issue.as_ref().map(|v| &v.0), "outcome_reason":issue.as_ref().map(|v| &v.1),
        "error":decision.error, "reason_family":decision.family, "outcome":outcome
    }))
}

pub fn sizing_reason<'a>(broker: &str, code: &'a str) -> std::borrow::Cow<'a, str> {
    match code {
        "MISSING_QUANTITY_STEP" | "PURE_REDUCE_BELOW_MIN_NOTIONAL" | "BELOW_MIN_NOTIONAL" => {
            format!("{}.SIZING.{code}", broker.to_ascii_uppercase()).into()
        }
        _ => code.into(),
    }
}

pub fn sizing_row(
    symbol: &str,
    size: &Sizing,
    conversion: Option<&Conversion>,
    broker: &str,
) -> Value {
    let (equity, raw, target, current, step, unit, value, minimum, reason) = size.values;
    json!({
        "symbol":symbol, "sizing_mode":size.mode, "account_weight":number_value(size.weight),
        "equity":number_value(equity), "reference_price":number(size.price),
        "unit_multiplier":number(size.multiplier), "unit_notional":number(unit),
        "target_notional":number(value), "raw_quantity":number(raw), "target_quantity":number(target),
        "current_quantity":number(current), "quantity_step":number(step), "min_quantity":number(size.minimum),
        "min_notional":number(minimum), "reason_code":sizing_reason(broker, reason),
        "status":if target.is_some() {"SIZED"} else {"UNAVAILABLE"},
        "value_conversion":conversion.filter(|_| target.is_some()).map(snapshot::conversion)
    })
}

pub(super) fn result(
    run: &Run,
    summary: Summary,
    assets: Option<axile_accounting::assets::BasisRow>,
) -> crate::runtime::Result<Value> {
    let mut result = summary_fields(&summary, assets.as_ref().is_some_and(|a| a.1.is_empty()));
    result["account_assets"] = match assets {
        Some(row) => snapshot::basis_json(&row),
        None => snapshot::assets(
            &snapshot::unavailable(run.control.clock.now()),
            std::iter::empty(),
        ),
    };
    let strategies = std::mem::take(&mut *run.strategies.lock().unwrap());
    for (row, decision, sizing) in summary.rows {
        let mut fields = symbol_fields(&row, &decision)?;
        let symbol = &row.0;
        if fields["reason_code"] == "COMMON.TARGET.NOT_REACHED"
            && run
                .broker
                .account()?
                .protection_took_over(&run.key, symbol)?
        {
            let reason = format!("条件单已接管 {symbol}，原调仓目标未完成");
            fields["outcome_reason"] = json!(reason);
            fields["error"] = json!(reason);
        }
        let strategy = strategies.get(symbol);
        fields["orders"] = Value::Array(
            row.4
                .iter()
                .map(|order| snapshot::order(order, None))
                .collect(),
        );
        fields["algorithm"] = if decision.confirmation {
            json!("POSITION-CONFIRMATION")
        } else if let Some(s) = strategy {
            json!(s.name)
        } else {
            super::planning::algorithm(run, symbol)?["method"].clone()
        };
        fields["first_tick"] = Value::Null;
        fields["memory"] = json!({});
        if let Some(s) = strategy {
            if let Some(initial) = &s.initial {
                fields["first_tick"] = initial.payload();
            }
            fields["memory"] = run.algorithms.memory(symbol)?;
            if let Some((id, status)) = &s.option {
                fields["memory"]["option_action"] = json!({"order_ref":id,"final_status":status});
            }
            if let Some((price, timestamp)) = s.reference {
                if price != 0. && !s.initial.as_ref().is_some_and(|q| q.book_valid()) {
                    result["replay_reference_quotes"][symbol] =
                        json!({"price": price, "timestamp": timestamp});
                }
            }
        }
        let broker = &run.session.identity.broker_type;
        fields["sizing"] = if let Some(rejection) = strategy.and_then(|s| s.rejection.as_ref()) {
            sizing_row(symbol, rejection, None, broker)
        } else if let Some(size) = sizing {
            sizing_row(
                symbol,
                &size,
                strategy.and_then(|s| s.conversion.as_deref()),
                broker,
            )
        } else {
            Value::Null
        };
        if let Some(r) = run
            .engine
            .driver()
            .reductions()
            .find(|r| &r.request.symbol == symbol)
        {
            fields["memory"]["reduction"] = json!({
                "request_id": r.request.id,
                "side": match r.request.side {
                    axile_accounting::engine::PositionSide::Long => "LONG",
                    axile_accounting::engine::PositionSide::Short => "SHORT",
                },
                "quantity": number(r.request.quantity),
                "original_target": number(r.original_target),
                "original_algorithm": strategy.and_then(|s| s.previous_algorithm.as_ref()),
                "previous_leg": r.previous_leg,
                "previous_error": r.previous_failure.as_ref().map(|f| &f.code),
                "closing_leg": r.closing_leg,
                "held_at_trigger": number_value(r.held_at_trigger),
                "held_at_handoff": number(r.held_at_handoff),
                "target_held": number(r.target_held)
            });
        }
        result["symbol_results"][symbol] = fields;
    }
    Ok(result)
}

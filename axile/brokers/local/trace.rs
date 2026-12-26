//! Only select the settlement scalars while the report is borrowed.
use super::*;

fn number(value: &Value) -> Option<f64> {
    value.as_f64()
}

pub(super) fn settlement(data: &Value) {
    let report = &data["report"];
    // @trace 已生成结算报告
    trace!(number(report) {fee, funding, realized, settlement, liquidation_fee, shortfall},
        status=data["status"].as_str(),margin=number(&data["margin"]),maintenance=number(&data["maintenance"]),
        unrealized=number(&data["unrealized"]),liquidated=report["liquidated"].as_bool());
}

pub(super) fn position(key: &str, leg: &Value, detail: &Value) {
    trace!(number(detail){notional,margin,maintenance,unrealized},
        key,mark=number(&leg["mark"]),pending=leg["pending"].as_bool());
}

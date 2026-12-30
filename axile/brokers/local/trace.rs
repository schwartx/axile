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

// 限价单可随盘口多次撮合。记录本轮开始时的已成交量和对手盘。
pub(super) fn depth(row: &Record, quote: &Value, prior_key: Option<i64>, prior: Option<f64>) {
    let buy = row.direction == "BUY";
    let levels = quote[if buy { "asks" } else { "bids" }].as_array();
    // @trace {symbol} 本次委托 {volume}，对手盘 {count} 档
    trace!(
        row.symbol,
        buy,
        row.volume,
        filled = row.fill.volume,
        limit = row.limit(),
        time = quote["timestamp"].as_i64(),
        depth_id = quote["depth_id"].as_i64(),
        prior_key,
        prior,
        count = levels.map(Vec::len)
    );
    for (level, entry) in levels.into_iter().flatten().enumerate() {
        let (price, volume) = (number(&entry[0]), number(&entry[1]));
        trace!(level, price, volume);
    }
}

pub(super) fn contract(contract: &Value, streaming: bool) {
    let book = &contract["book"];
    trace!(number(contract){mark,unit,step,min_qty,max_qty,min_value,long_ratio,short_ratio,
        long_per_lot,short_per_lot,open_ratio,open_per_lot,close_ratio,close_per_lot,
        close_today_ratio,close_today_per_lot,maintenance_factor},
        streaming, today_first=contract["today_first"].as_bool(), single_side_margin=contract["single_side_margin"].as_bool(),
        lower=number(&book["lower"]),upper=number(&book["upper"]));
}

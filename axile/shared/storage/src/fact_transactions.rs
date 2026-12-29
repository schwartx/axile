//! Final symbol/side transaction rows derived from this execution's fills.

use crate::fact_symbols::Sizing;
use crate::fact_trades::Trade;
use serde_json::{json, Value};
use std::collections::HashMap;

fn finite(v: Option<f64>) -> Option<f64> {
    v.filter(|v| v.is_finite())
}

pub(crate) struct TransactionPage {
    pub total: usize,
    pub transactions: Value,
    pub fees: Value,
}

pub(crate) fn page(
    fills: &[Trade],
    sizing: &Sizing,
    offset: usize,
    limit: usize,
) -> TransactionPage {
    // 只用索引定位组号，分页仍按品种和方向首次出现的顺序。
    let mut indices = HashMap::new();
    let mut groups = Vec::new();
    for trade in fills.iter().filter(|trade| trade.quantity.is_some()) {
        let key = (trade.symbol.as_str(), trade.side.as_str());
        let idx = *indices.entry(key).or_insert_with(|| {
            let idx = groups.len();
            groups.push(Vec::new());
            idx
        });
        groups[idx].push(trade);
    }
    // 分组后才分页，同组的所有成交共同决定均价、费用和时间范围。
    let total = groups.len();
    let mut rows = Vec::new();
    let mut fees = Vec::new();
    for (idx, trades) in groups.into_iter().enumerate().skip(offset).take(limit) {
        let symbol = trades[0].symbol.as_str();
        let side = trades[0].side.as_str();
        let quantity: f64 = trades.iter().map(|trade| trade.quantity.unwrap()).sum();
        let price = trades.iter().all(|trade| trade.price.is_some()).then(|| {
            trades
                .iter()
                .map(|trade| trade.price.unwrap() * trade.quantity.unwrap())
                .sum::<f64>()
                / quantity
        });
        let reference = trades
            .iter()
            .all(|trade| trade.reference == trades[0].reference)
            .then_some(trades[0].reference)
            .flatten();
        let time = trades
            .iter()
            .map(|trade| trade.time)
            .min()
            .expect("nonempty trade group");
        let end = trades
            .iter()
            .map(|trade| trade.time)
            .max()
            .expect("nonempty trade group");
        let mut summary = crate::cost_summary::Summary::empty();
        for trade in &trades {
            summary.push(*trade);
        }
        let (before, target_quantity) = sizing.get(symbol).copied().unwrap_or_default();
        rows.push(json!([
            idx,
            symbol,
            side,
            quantity,
            finite(price),
            finite(reference),
            trades[0].reference_source,
            time as f64 / 1000.0,
            end as f64 / 1000.0,
            trades.iter().any(|t| t.estimated),
            before,
            target_quantity,
            summary.value,
            summary.cost,
            summary.loss_bp(),
            summary.coverage(),
            summary.covered,
            summary.count,
            summary.amount_complete(),
            summary.fee_count
        ]));
        for (currency, (amount, _)) in summary.fees {
            fees.push(json!([idx, currency, amount]));
        }
    }
    TransactionPage {
        total,
        transactions: json!({"columns":[
                "idx","symbol","side","quantity","price","reference","reference_source",
                "time","end_time","time_estimated","before","target","value","cost","loss_bp",
                "coverage","covered","count","amount_complete","fee_covered"
            ],"rows":rows}),
        fees: json!({"columns":["transaction_idx","currency","value"],"rows":fees}),
    }
}

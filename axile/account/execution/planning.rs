//! 执行目标、品种交易窗口和委托限制在同一轮计划上冻结。
use crate::runtime::ledger::Ledger;
use axile_accounting::engine::{self,Plan,Rules};
use std::{collections::{HashMap,HashSet},sync::Arc};
use serde_json::Value;
pub(crate) type Market=(String,bool,i64,u16,Option<i64>);
pub(crate) struct PreparedExecution{
    pub start:Option<engine::Start>,
    pub deadlines:Arc<engine::Deadlines>,
    pub all_closed:bool,
}
impl PreparedExecution{
    pub fn closed_symbols(&self)->Vec<String>{self.start.as_ref().map(|s|s.targets.closed_symbols()).unwrap_or_default()}
}
pub(crate) struct Inputs{
    pub facts:Value,
    pub trigger:String,
    pub account_id:i64,
    pub deadlines:Arc<engine::Deadlines>,
}
impl Inputs{
    pub fn allows(&self,symbol:&str,now:f64)->bool{
        self.deadlines.get(symbol).is_some_and(|end|end.is_none_or(|t|now<t as f64))
    }
    pub fn algorithm(&self,product:Option<&str>)->&Value{
        product.and_then(|code|self.facts["product_algorithms"].get(code)).unwrap_or(&self.facts["algorithm"])
    }
    pub fn rules(&self,symbol:&str)->Value{
        let mut rule=self.facts["trade_rules"].get(symbol).cloned().unwrap_or_else(||serde_json::json!({}));
        if self.facts["target_mode"]=="quantity"{rule["sizing_mode"]="quantity".into();}
        rule
    }
}
pub(crate) fn deadlines(market: Market, symbols: Vec<String>) -> Result<engine::Deadlines, String> {
    let (broker_type, open, midnight, now, end) = market;
    if !open {
        return Ok(HashMap::new());
    }
    if !matches!(broker_type.as_str(), "ctp" | "tq") {
        return Ok(symbols.into_iter().map(|s| (s, end)).collect());
    }
    let mut allowed = HashMap::new();
    for symbol in symbols {
        let unknown = || format!("{symbol} 未配置合约交易时段");
        // 风控范围可以写品种代码，报单窗口只接受带月份的合约。
        let local = symbol.rsplit('.').next().unwrap_or_default();
        axile_accounting::futures::contract_prefix(local).ok_or_else(unknown)?;
        let (_, _, windows) =
            axile_accounting::china_futures::scope(&symbol).ok_or_else(unknown)?;
        if let Some(stop) = windows
            .iter()
            .find_map(|&(start, end)| engine::session_end(start, end, now))
        {
            let close = midnight + i64::from(stop) * 60;
            allowed.insert(symbol, Some(close));
        }
    }
    Ok(allowed)
}

pub(crate) fn prepare_plan(
    book: &Ledger,
    facts: &serde_json::Value,
    clearing: bool,
    market: Market,
) -> crate::runtime::Result<PreparedExecution> {
    let current = facts["curr_target"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(symbol, quantity)| (symbol.clone(), quantity.as_f64().unwrap()))
        .collect();
    let previous = facts["last_target"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    let codes = |field: &str| {
        facts[field]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect()
    };
    let inputs: engine::Input = (
        current,
        previous,
        codes("portfolio_closed_symbols"),
        codes("forbidden_symbols"),
        codes("risk_symbols"),
        matches!(facts["broker_type"].as_str(), Some("ctp" | "tq")),
    );
    let held = book.lock().held_symbols()?;
    prepare(
        engine::Start {
            targets: inputs.into(),
            clearing,
        },
        held,
        market,
    )
}

pub(crate) fn prepare(
    mut start: engine::Start,
    held: HashSet<String>,
    market: Market,
) -> crate::runtime::Result<PreparedExecution> {
    let rows = start.targets.candidates(&held, |_| true);
    let symbols = rows.iter().filter(|r| !r.3).map(|r| r.0.clone()).collect();
    let deadlines = Arc::new(deadlines(market,symbols).map_err(crate::runtime::Error::invalid)?);
    let all_closed = !rows.is_empty() && deadlines.is_empty();
    start.targets.restrict(deadlines.clone(), rows);
    Ok(PreparedExecution {
        start: Some(start),
        deadlines,
        all_closed,
    })
}

pub(crate) type ErrorRow = (String, String, bool, Option<f64>);
pub(crate) type Bounds = (Option<u64>, Option<u64>);
pub(crate) type PolicyRow = (String, HashMap<String, String>, String, Vec<String>);
pub(crate) type PlanRow = (
    String,
    axile_accounting::sizing::Specification,
    String,
    String,
    Option<f64>,
    Bounds,
    Bounds,
    Option<u64>,
    Option<PolicyRow>,
);
pub(crate) type Answer = (
    Option<ErrorRow>,
    Option<String>,
    Option<Vec<PlanRow>>,
    Vec<engine::PricingIssue>,
    Option<String>,
);
pub(crate) fn volume_bounds(bounds: Bounds, cap: Option<u64>) -> Result<Bounds,String> {
    let (min, max) = bounds;
    let max = max.into_iter().chain(cap).min();
    if let (Some(low), Some(high)) = (min, max) {
        if low > high {
            return Err(format!(
                "有效数量限制冲突: 最小 {low} > 最大 {high}"
            ));
        }
    }
    Ok((min, max))
}

fn plan(
    (symbol, pricing, model, method, tick, limit, market, cap, policy): PlanRow,
) -> Result<Plan,String> {
    let close = policy.map(|(exchange, overrides, fallback, avoid)| {
        crate::futures_close::policy(&symbol, &exchange, &overrides, fallback, &avoid)
    });
    Ok(Plan {
        symbol,
        pricing,
        option: method == "CTP_OPTION_EXERCISE",
        rules: Rules {
            offset: model == "offset",
            dual: model == "position_side",
            tick,
            limit: volume_bounds(limit, cap)?,
            market: volume_bounds(market, cap)?,
            close,
            ..Rules::default()
        },
    })
}

pub(crate) fn failure((code, message, blocked, retry_after): ErrorRow) -> engine::Failure {
    engine::Failure {
        code,
        message,
        blocked,
        retry_after,
    }
}
pub(crate) fn answer((issue, id, plans, rejections, exercise_status): Answer) -> Result<engine::Reply,String> {
    Ok(engine::Reply {
        failure: issue.map(failure),
        id,
        plans: plans
            .map(|p| p.into_iter().map(plan).collect::<Result<_,_>>())
            .transpose()?,
        rejections: rejections
            .into_iter()
            .map(engine::pricing_rejection)
            .collect(),
        exercise_status,
    })
}

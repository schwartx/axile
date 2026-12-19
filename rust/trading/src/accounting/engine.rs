//! 执行命令在同一进程内传递。只有实际需要该命令的 I/O 适配器才提取载荷。
use axile_accounting::engine::{
    self, Action, Cleanup, Command, Condition, Intent, Plan, Reply, Rules,
};
use axile_accounting::resident::Key;
use axile_accounting::sizing::Sizing;
use pyo3::types::PyDict;
use pyo3::{exceptions::PyValueError, prelude::*};
use std::collections::HashMap;

#[pyclass(frozen, name = "OrderState", module = "axile.server._native._trading")]
pub(super) struct PyOrderState {
    pub row: engine::OrderView,
}

super::facts::view! { PyOrderState {
    ids: Vec<String> = (0),
    status: str = (1),
    quantity: f64 = (2),
    filled_quantity: f64 = (3),
    pending: f64 = (4),
    price: f64 = (5),
    initial_price: f64 = (6),
}
    #[getter]
    fn filled(&self) -> bool {
        self.row.1 == "filled"
    }
}

#[pyclass(
    frozen,
    name = "PositionQuantities",
    module = "axile.server._native._trading"
)]
pub(super) struct PyQuantities {
    pub row: axile_accounting::resident::PositionQuantities,
}

super::facts::view! { PyQuantities {
    net: f64 = (0),
    long: f64 = (1),
    short: f64 = (2),
    available_long: f64 = (3),
    available_short: f64 = (4),
} }

#[pyclass(frozen, name = "Progress", module = "axile.server._native._trading")]
pub(super) struct PyProgress {
    pub row: engine::PositionView,
}

// 持仓和可用量取自同一轮计算。只读进度时无须构造单独的持仓对象。
super::facts::view! { PyProgress {
    setup: (f64, f64, f64, bool, bool, bool) = (1),
    filled: f64 = (2,0),
    pending: f64 = (2,1),
    remaining: f64 = (2,2),
    available: f64 = (2,3),
    finished: bool = (2,4),
}
    #[getter]
    fn position(&self) -> Option<PyQuantities> {
        self.row.0.map(|row| PyQuantities { row })
    }
}

// 在账本借用结束后才实例化公共 Python 模型。
pub(super) fn sizing_model<'py>(
    py: Python<'py>,
    symbol: &str,
    sizing: &Sizing,
) -> PyResult<Bound<'py, PyAny>> {
    let model = py.import("axile.executor.models.execution_result")?;
    let (equity, raw, target, current, step, unit, value, minimum, reason) = sizing.values;
    let fields = PyDict::new(py);
    fields.set_item("symbol", symbol)?;
    fields.set_item("sizing_mode", &sizing.mode)?;
    fields.set_item("account_weight", sizing.weight)?;
    fields.set_item("equity", equity)?;
    fields.set_item("reference_price", sizing.price)?;
    fields.set_item("unit_multiplier", sizing.multiplier)?;
    fields.set_item("unit_notional", unit)?;
    fields.set_item("target_notional", value)?;
    fields.set_item("raw_quantity", raw)?;
    fields.set_item("target_quantity", target)?;
    fields.set_item("current_quantity", current)?;
    fields.set_item("quantity_step", step)?;
    fields.set_item("min_quantity", sizing.minimum)?;
    fields.set_item("min_notional", minimum)?;
    fields.set_item("reason_code", reason)?;
    let status = if target.is_some() {
        "SIZED"
    } else {
        "UNAVAILABLE"
    };
    fields.set_item(
        "status",
        model.getattr("TargetSizingStatus")?.getattr(status)?,
    )?;
    model
        .getattr("TargetSizingDecision")?
        .call((), Some(&fields))
}

type BrokerSubmission = (
    bool,
    bool,
    f64,
    f64,
    &'static str,
    Option<&'static str>,
    bool,
    Option<(String, f64)>,
    &'static str,
);
pub(super) type ErrorRow = (String, String, bool, Option<f64>);
pub(super) type Bounds = (Option<u64>, Option<u64>);
type PolicyRow = (String, HashMap<String, String>, String, Vec<String>);
pub(super) type PlanRow = (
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
pub(super) type Answer = (
    Option<ErrorRow>,
    Option<String>,
    Option<Vec<PlanRow>>,
    Vec<engine::PricingIssue>,
    Option<String>,
);
pub(super) type Notification = (
    u64,
    &'static str,
    u64,
    Option<ErrorRow>,
    Option<super::facts::PyTrade>,
);

#[pyfunction]
pub(super) fn volume_bounds(bounds: Bounds, cap: Option<u64>) -> PyResult<Bounds> {
    let (min, max) = bounds;
    let max = max.into_iter().chain(cap).min();
    if let (Some(low), Some(high)) = (min, max) {
        if low > high {
            return Err(PyValueError::new_err(format!(
                "有效数量限制冲突: 最小 {low} > 最大 {high}"
            )));
        }
    }
    Ok((min, max))
}

fn plan(
    (symbol, pricing, model, method, tick, limit, market, cap, policy): PlanRow,
) -> PyResult<Plan> {
    let offset = model == "offset";
    let mut protect = false;
    let close = policy.map(|(exchange, overrides, fallback, avoid)| {
        protect = axile_accounting::futures::product(&symbol).is_some_and(|p| avoid.contains(&p));
        crate::futures_close::policy(&symbol, &exchange, &overrides, fallback)
    });
    Ok(Plan {
        symbol,
        pricing,
        option: method == "CTP_OPTION_EXERCISE",
        rules: Rules {
            offset,
            dual: model == "position_side",
            protect,
            tick,
            limit: volume_bounds(limit, cap)?,
            market: volume_bounds(market, cap)?,
            close,
            ..Rules::default()
        },
    })
}

pub(super) fn failure((code, message, blocked, retry_after): ErrorRow) -> engine::Failure {
    engine::Failure {
        code,
        message,
        blocked,
        retry_after,
    }
}
pub(super) fn answer((issue, id, plans, rejections, exercise_status): Answer) -> PyResult<Reply> {
    Ok(Reply {
        failure: issue.map(failure),
        id,
        plans: plans
            .map(|p| p.into_iter().map(plan).collect::<PyResult<_>>())
            .transpose()?,
        rejections: rejections
            .into_iter()
            .map(engine::pricing_rejection)
            .collect(),
        exercise_status,
    })
}
pub(super) fn condition(kind: &str, ref_id: u64, ready: bool) -> PyResult<Condition> {
    Ok(match kind {
        "time" => Condition::Until,
        "order" => Condition::Order(ref_id, None),
        "order_quote" => Condition::Order(ref_id, Some(ready)),
        "quote" => Condition::Quote(ready),
        "market" => Condition::Market(ready),
        "trade" => Condition::Trade,
        _ => return Err(PyValueError::new_err("未知等待条件")),
    })
}
pub(super) type Request = (Option<f64>, f64, bool, bool);
pub(super) fn intent(kind: &str, handle: u64, q: Request) -> PyResult<Intent> {
    Ok(match kind {
        "submit" => Intent::Submit(q),
        "replace" => Intent::Replace(handle, q),
        "cancel" => Intent::Cancel(handle),
        _ => return Err(PyValueError::new_err("未知委托操作")),
    })
}

#[pyclass(
    frozen,
    name = "ExecutionCommand",
    module = "axile.server._native._trading"
)]
pub(super) struct PyCommand(pub(super) Command);

#[pymethods]
impl PyCommand {
    #[getter]
    fn ticket(&self) -> u64 {
        self.0.ticket
    }
    #[getter]
    fn leg(&self) -> u64 {
        self.0.leg
    }
    #[getter]
    fn symbol(&self) -> &str {
        &self.0.symbol
    }
    #[getter]
    fn kind(&self) -> &'static str {
        match &self.0.action {
            Action::Plan(_) => "plan",
            Action::QueryOrders => "query_orders",
            Action::CheckOrders => "check_orders",
            Action::Cancel(..) => "cancel",
            Action::SaveTerminal(..) => "save_terminal",
            Action::SaveReview(..) => "save_review",
            Action::Reconcile(_) => "reconcile",
            Action::Trades(_) => "trades",
            Action::Subscribe(_) => "subscribe",
            Action::Launch => "launch",
            Action::Submit(_) => "submit",
            Action::SaveOrders(..) => "save_orders",
            Action::RefreshCash => "refresh_cash",
            Action::Exercise(..) => "exercise",
            Action::QueryExercise(_) => "query_exercise",
            Action::Cleanup(Cleanup::Query(_), _) => "cleanup_query",
            Action::Cleanup(Cleanup::Cancel(_), _) => "cleanup_cancel",
            Action::Cleanup(Cleanup::Reconcile(_), _) => "cleanup_reconcile",
            Action::Stop(..) => "stop",
        }
    }
    #[getter]
    fn symbols(&self) -> Vec<String> {
        match &self.0.action {
            Action::Subscribe(v) => v.clone(),
            _ => Vec::new(),
        }
    }
    fn planning_inputs(&self, quantity_offset: bool) -> Vec<(&str, f64, bool)> {
        self.0.planning_inputs(quantity_offset)
    }
    fn quote_requests(
        &self,
        book: &super::ledger::PyLedger,
        facts: HashMap<String, engine::QuoteFacts>,
    ) -> PyResult<engine::QuoteRequests> {
        self.0
            .quote_requests(&book.0, facts)
            .map_err(super::ledger::error)
    }
    #[getter]
    fn key(&self) -> Option<Key> {
        match &self.0.action {
            Action::Cleanup(Cleanup::Query(s), _) => Some((s.clone(), String::new())),
            Action::Cleanup(Cleanup::Cancel(k) | Cleanup::Reconcile(k), _)
            | Action::Cancel(k, _)
            | Action::Reconcile(k)
            | Action::Trades(k) => Some(k.clone()),
            _ => None,
        }
    }
    #[getter]
    fn submission(&self) -> Option<BrokerSubmission> {
        if let Action::Submit(s) = &self.0.action {
            Some((
                s.buy,
                s.market,
                s.quantity,
                s.price,
                s.offset,
                s.side,
                s.reduce_only,
                s.parent.clone(),
                if s.market && s.parent.is_none() {
                    "sizing"
                } else {
                    "order"
                },
            ))
        } else {
            None
        }
    }
    #[getter]
    fn intent(&self) -> Option<u64> {
        if let Action::Submit(s) = &self.0.action {
            Some(s.intent)
        } else {
            None
        }
    }
    #[getter]
    fn review_origin(&self) -> Option<axile_accounting::recovery::Origin> {
        match &self.0.action {
            Action::SaveTerminal(origin, _) | Action::SaveReview(origin, ..) => {
                Some(origin.clone())
            }
            _ => None,
        }
    }
    #[getter]
    fn review_order(&self) -> Option<super::facts::PyOrder> {
        match &self.0.action {
            Action::SaveTerminal(_, order) => Some((**order).clone().into()),
            _ => None,
        }
    }
    #[getter]
    fn reviewed_fills(&self) -> Option<(Option<f64>, &HashMap<String, f64>)> {
        match &self.0.action {
            Action::SaveReview(_, expected, fills) => Some((*expected, fills)),
            _ => None,
        }
    }
    #[getter]
    fn changes(&self) -> Option<(Option<f64>, Option<f64>, Vec<engine::EvidenceView>)> {
        if let Action::SaveOrders(start, expected, rows) = &self.0.action {
            Some((
                *start,
                *expected,
                rows.iter().map(|(_, r)| r.clone()).collect(),
            ))
        } else {
            None
        }
    }
    #[getter]
    fn exercise(&self) -> Option<(&str, u64, bool)> {
        match &self.0.action {
            Action::Exercise(a, q, _) => Some((a, *q, self.0.requires_valuation())),
            Action::QueryExercise(id) => Some((id, 0, false)),
            _ => None,
        }
    }
    #[getter]
    fn cleanup_deadline(&self) -> Option<f64> {
        if let Action::Cleanup(_, deadline) = &self.0.action {
            Some(*deadline)
        } else {
            None
        }
    }
    #[getter]
    fn cancellations(&self) -> Option<(bool, Vec<engine::Cancellation>)> {
        if let Action::Stop(pending, rows) = &self.0.action {
            Some((*pending, rows.clone()))
        } else {
            None
        }
    }
}

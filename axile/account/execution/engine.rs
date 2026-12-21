//! 执行命令在同一进程内传递。只有实际需要该命令的 I/O 适配器才提取载荷。
use axile_accounting::engine::{
    self, Action, Cleanup, Command, Condition, Intent,
};
use axile_accounting::resident::Key;
use axile_accounting::sizing::Sizing;
use super::facts::PyQuantities;
use super::codec::{member, TargetSizingDecision};
use pyo3::{exceptions::PyValueError, prelude::*};
use std::collections::HashMap;

#[pyclass(frozen, name = "OrderState", module = "axile.shared._native._trading")]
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

#[pyclass(frozen, name = "Progress", module = "axile.shared._native._trading")]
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

pub(super) fn sizing_model<'py>(
    py: Python<'py>,
    symbol: &str,
    sizing: &Sizing,
) -> PyResult<Bound<'py, TargetSizingDecision>> {
    let row = super::output::sizing_row(symbol, sizing, serde_json::Value::Null);
    let fields = axile_storage::python::json_to_py(py, &row)?;
    let status = row["status"].as_str().unwrap();
    fields
        .bind(py)
        .set_item("status", member(py, "TargetSizingStatus", status)?)?;
    let model = Bound::new(py, TargetSizingDecision)?;
    model
        .getattr("__dict__")?
        .call_method1("update", (fields,))?;
    Ok(model)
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
use super::planning::{Bounds,ErrorRow};
pub(super) type Notification = (
    u64,
    &'static str,
    u64,
    Option<ErrorRow>,
    Option<super::facts::PyTrade>,
);

#[pyfunction]
pub(super) fn volume_bounds(bounds: Bounds, cap: Option<u64>) -> PyResult<Bounds> {
    crate::runtime::execution::planning::volume_bounds(bounds,cap).map_err(PyValueError::new_err)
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
        "prepare_replace" => Intent::PrepareReplace(handle),
        _ => return Err(PyValueError::new_err("未知委托操作")),
    })
}

#[pyclass(
    frozen,
    name = "ExecutionCommand",
    module = "axile.shared._native._trading"
)]
pub(super) struct PyCommand(pub(super) std::sync::Arc<Command>);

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
    pub(super) fn kind(&self) -> &'static str {
        match &self.0.action {
            Action::Plan(_) => "plan",
            Action::QueryOrders => "query_orders",
            Action::CheckOrders => "check_orders",
            Action::Cancel(..) => "cancel",
            Action::Reconcile(_) => "reconcile",
            Action::Trades(_) => "trades",
            Action::Subscribe(_) => "subscribe",
            Action::Launch => "launch",
            Action::Submit(_) => "submit",
            Action::RefreshCash => "refresh_cash",
            Action::Exercise(..) => "exercise",
            Action::QueryExercise(_) => "query_exercise",
            Action::Cleanup(Cleanup::Query(_)) => "cleanup_query",
            Action::Cleanup(Cleanup::Cancel(_)) => "cleanup_cancel",
            Action::Cleanup(Cleanup::Reconcile(_)) => "cleanup_reconcile",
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
        book: &super::Ledger,
        facts: HashMap<String, engine::QuoteFacts>,
    ) -> PyResult<engine::QuoteRequests> {
        self.0
            .quote_requests(&book.lock(), facts)
            .map_err(super::ledger::error)
    }
    #[getter]
    fn key(&self) -> Option<Key> {
        match &self.0.action {
            Action::Cleanup(Cleanup::Query(s)) => Some((s.clone(), String::new())),
            Action::Cleanup(Cleanup::Cancel(k) | Cleanup::Reconcile(k))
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
    fn exercise(&self) -> Option<(&str, u64, bool)> {
        match &self.0.action {
            Action::Exercise(a, q, _) => Some((a, *q, self.0.requires_valuation())),
            Action::QueryExercise(id) => Some((id, 0, false)),
            _ => None,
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

//! 执行命令在同一进程内传递。只有实际需要该命令的 I/O 适配器才提取载荷。
use axile_accounting::engine::{
    self, Action, Cleanup, Command, Condition, Intent, Plan, Reply, Rules,
};
use axile_accounting::resident::Key;
use pyo3::{exceptions::PyValueError, prelude::*};
use std::collections::HashMap;

type BrokerSubmission = (
        bool,
        bool,
        f64,
        f64,
        &'static str,
        Option<&'static str>,
        bool,
        Option<(String, f64)>,
    );
pub(super) type ErrorRow = (String, String, bool);
pub(super) type Bounds = (Option<u64>, Option<u64>);
type PolicyRow = (String, HashMap<String, String>, String);
pub(super) type PlanRow = (
    String,
    f64,
    (bool, bool, bool, bool, bool, bool),
    (Option<f64>, f64, Option<f64>, Option<f64>),
    Bounds,
    Bounds,
    Option<PolicyRow>,
);
pub(super) type Answer = (
    Option<ErrorRow>,
    Option<String>,
    Option<Vec<PlanRow>>,
    Vec<engine::Rejection>,
    Option<String>,
);
pub(super) type Notification = (
    u64,
    &'static str,
    u64,
    Option<ErrorRow>,
    Option<axile_accounting::activity::TradeRow>,
);

fn plan(
    (
        symbol,
        target,
        (offset, dual, protect, clear, reduce_only, option),
        (step, min_notional, min_quantity, tick),
        limit,
        market,
        policy,
    ): PlanRow,
) -> Plan {
    let close = policy.map(|(exchange, overrides, fallback)| {
        crate::futures_close::policy(&symbol, &exchange, &overrides, fallback)
    });
    Plan {
        symbol,
        target,
        option,
        rules: Rules {
            offset,
            dual,
            protect,
            clear,
            reduce_only,
            step,
            min_notional,
            min_quantity,
            tick,
            limit,
            market,
            close,
        },
    }
}

pub(super) fn failure((code, message, blocked): ErrorRow) -> engine::Failure {
    engine::Failure {
        code,
        message,
        blocked,
    }
}
pub(super) fn answer((issue, id, plans, rejections, exercise_status): Answer) -> Reply {
    Reply {
        failure: issue.map(failure),
        id,
        plans: plans.map(|p| p.into_iter().map(plan).collect()),
        rejections,
        exercise_status,
    }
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
    module = "axile.server._native._simulation"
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
            Action::Cancel(_) => "cancel",
            Action::Review => "review",
            Action::Reconcile(_) => "reconcile",
            Action::Trades(_) => "trades",
            Action::Subscribe(_) => "subscribe",
            Action::Launch => "launch",
            Action::Submit(_) => "submit",
            Action::SaveOrders(..) => "save_orders",
            Action::Checkpoint(_) => "checkpoint",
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
    #[getter]
    fn candidates(&self) -> Vec<engine::Candidate> {
        if let Action::Plan(v) = &self.0.action {
            v.clone()
        } else {
            Vec::new()
        }
    }
    #[getter]
    fn key(&self) -> Option<Key> {
        match &self.0.action {
            Action::Cleanup(Cleanup::Query(s), _) => Some((s.clone(), String::new())),
            Action::Cleanup(Cleanup::Cancel(k) | Cleanup::Reconcile(k), _)
            | Action::Cancel(k)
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
    fn close_decision(&self) -> Option<axile_accounting::futures::CloseDecision> {
        if let Action::Submit(s) = &self.0.action {
            s.decision.clone()
        } else {
            None
        }
    }
    #[getter]
    fn changes(&self) -> Option<(Option<f64>, Vec<engine::EvidenceView>)> {
        if let Action::SaveOrders(start, rows) = &self.0.action {
            Some((*start, rows.iter().map(|(_, r)| r.clone()).collect()))
        } else {
            None
        }
    }
    #[getter]
    fn positions(&self) -> Option<HashMap<String, f64>> {
        if let Action::Checkpoint(p) = &self.0.action {
            Some(p.clone())
        } else {
            None
        }
    }
    #[getter]
    fn exercise(&self) -> Option<(&str, u64, bool)> {
        match &self.0.action {
            Action::Exercise(a, q, c) => Some((a, *q, *c)),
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

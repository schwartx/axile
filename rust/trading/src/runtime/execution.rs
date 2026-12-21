//! 同一受理入口处理定时、补发和手动请求。已有执行时只查原凭据，绝不排队。
use super::{
    pb::{execute_request::Kind, ExecuteRequest, ExecutionStatus},
    Busy,
};
use axile_storage::{error::AnalysisError, python::raise};
use std::sync::Arc;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tonic::Status;

pub(super) type Gate = Arc<Mutex<()>>;
use pyo3::{exceptions::PyValueError, prelude::*};
use serde_json::{json, Value};

pub(super) struct Execution {
    pub _permit: OwnedMutexGuard<()>,
    pub task: Py<PyAny>,
    pub executor: Option<Py<PyAny>>,
}

pub(super) fn lookup(
    path: &str,
    account: i64,
    key: &str,
) -> Result<Option<ExecutionStatus>, AnalysisError> {
    let row =
        axile_storage::execution_receipt(path, &json!({"account_id":account,"execution_id":key}))?;
    if row.is_null() {
        return Ok(None);
    }
    if row["account_id"] != account {
        return Err(AnalysisError::new("ACCOUNT_CONFLICT", "执行身份冲突"));
    }
    Ok(Some(ExecutionStatus {
        execution_id: row["execution_id"].as_str().unwrap().to_owned(),
        kind: row["kind"].as_str().unwrap().to_owned(),
        status: row["status"].as_str().unwrap().to_owned(),
    }))
}

#[pyclass]
pub(super) struct Command {
    request: ExecuteRequest,
    account: i64,
    instance: String,
    pub permit: Option<OwnedMutexGuard<()>>,
    #[pyo3(get)]
    kind: &'static str,
}

impl Command {
    pub(super) fn new(
        request: ExecuteRequest,
        web: bool,
        account: i64,
        instance: &str,
        gate: &Gate,
    ) -> Result<Self, &'static str> {
        let manual = request.trigger_source == "manual";
        let id = &request.command_id;
        if web
            && (!manual
                || request.supplement_step_id.is_some()
                || !request.session_json.is_empty()
                || id.len() != 32
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        {
            return Err("浏览器仅允许手动执行");
        }
        let kind = match request.kind() {
            Kind::Rebalance if !id.is_empty() => "rebalance",
            Kind::ClearPositions if !id.is_empty() => {
                if !manual || request.supplement_step_id.is_some() {
                    return Err("清仓只允许手动发起");
                }
                "clear_positions"
            }
            _ => return Err("缺少执行类型或请求标识"),
        };
        Ok(Self {
            request,
            account,
            instance: instance.to_owned(),
            // 在传输线程收到请求的当下占位。只有执行结束或受理失败才释放。
            permit: gate.clone().try_lock_owned().ok(),
            kind,
        })
    }
    fn find(&self, path: &str) -> Result<Option<String>, AnalysisError> {
        match lookup(path, self.account, &self.request.command_id)? {
            Some(row) if row.kind == self.kind => Ok(Some(row.execution_id)),
            Some(_) => Err(AnalysisError::new("ACCOUNT_CONFLICT", "执行身份冲突")),
            None => Ok(None),
        }
    }

    pub(super) fn retry(&self, path: &str) -> Result<super::pb::ExecutionAccepted, Status> {
        match self.find(path) {
            Ok(Some(execution_id)) => Ok(super::pb::ExecutionAccepted { execution_id }),
            Ok(None) => Err(Status::aborted("账户已有执行")),
            Err(e) if e.code == "ACCOUNT_CONFLICT" => Err(Status::invalid_argument("执行身份冲突")),
            Err(_) => Err(Status::internal("读取执行失败")),
        }
    }
}

#[pymethods]
impl Command {
    #[getter]
    fn supplement(&self) -> bool {
        self.request.supplement_step_id.is_some()
    }

    fn previous(&self, py: Python<'_>, path: &str, reserved: bool) -> PyResult<Option<String>> {
        match py.detach(|| self.find(path)) {
            Ok(None) if !reserved => Err(Busy::new_err("账户已有执行")),
            Err(e) if e.code == "ACCOUNT_CONFLICT" => Err(PyValueError::new_err(e.error)),
            result => result.map_err(raise),
        }
    }

    fn save(
        &self,
        py: Python<'_>,
        path: &str,
        key: &str,
        broker: &str,
        now: &str,
        algorithm: Option<&str>,
        calendar: Option<std::collections::HashMap<String, String>>,
    ) -> PyResult<()> {
        let source = if self.kind == "clear_positions" {
            "empty_positions"
        } else {
            &self.request.trigger_source
        };
        let mut data = json!({
            "account_id":self.account, "instance_id":self.instance, "execution_id":key,
            "command_id":self.request.command_id, "kind":self.kind, "created_at":now, "broker_type":broker,
            "trigger_source":source, "supplement_step_id":self.request.supplement_step_id, "algorithm":algorithm,
        });
        if let Some(calendar) = calendar {
            data["now"] = json!(now);
            data["calendar_status_by_broker"] = json!(calendar);
        }
        if py
            .detach(|| axile_storage::execution_accepted(path, &data))
            .map_err(raise)?
            != Value::Bool(true)
        {
            return Err(Busy::new_err("账户已有未收尾执行"));
        }
        Ok(())
    }
}

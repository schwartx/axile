//! Python 绑定:每业务函数一个 typed 入口,进程内直调;纯透传查询返回 JSON 字节。

use pyo3::create_exception;
use pyo3::exceptions::{PyException, PyOSError, PyTypeError};
use pyo3::prelude::*;
use pyo3::types::{PyAny, PyBytes, PyDict, PyFloat, PyInt, PyTuple};
use pyo3::Py;
use rusqlite::Connection;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::error::AnalysisError;
use crate::performance::{self, PerformanceRequest, SourceVersionCheck};

create_exception!(_core, NativeError, PyException, "原生数据库操作错误");

const EVIDENCE_INPUT_STAGES: [&str; 6] = [
    "persist_execution_state",
    "freeze_execution_input",
    "freeze_execution_after_assets",
    "asset_snapshot_write",
    "target_operation",
    "portfolio_operation",
];

pub(crate) fn raise(error: AnalysisError) -> PyErr {
    use std::error::Error;
    Python::attach(|py| {
        let exception = NativeError::new_err((error.code.clone(), error.error.clone()));
        if let Some(config) = error
            .source()
            .and_then(|source| source.downcast_ref::<crate::control_policy::ConfigError>())
        {
            let details = json_to_py(py, &serde_json::to_value(config).unwrap())?;
            exception.value(py).setattr("details", details)?;
        }
        Ok::<_, PyErr>(exception)
    })
    .unwrap_or_else(|error| error)
}

/// 只读 SQLite 访问点;每次查询一个 DEFERRED 快照,结束即释放。
#[pyclass]
struct Store {
    path: PathBuf,
}

#[pyclass]
struct EvidenceCancellation {
    cancelled: Arc<AtomicBool>,
}

#[pymethods]
impl EvidenceCancellation {
    #[new]
    fn new() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

#[pymethods]
impl Store {
    #[new]
    fn new(py: Python<'_>, path: String) -> PyResult<Self> {
        let path = py
            .detach(|| {
                if path.is_empty() || path == ":memory:" {
                    return Err(AnalysisError::new(
                        "DATABASE_OPEN",
                        "A file-backed SQLite database is required",
                    ));
                }
                let path = Path::new(&path)
                    .canonicalize()
                    .map_err(|error| AnalysisError::new("DATABASE_OPEN", error.to_string()))?;
                if !path.is_file() {
                    return Err(AnalysisError::new(
                        "DATABASE_OPEN",
                        "database must be a file",
                    ));
                }
                Ok(path)
            })
            .map_err(raise)?;
        Ok(Self { path })
    }
}

impl Store {
    fn json_bytes(
        &self,
        py: Python<'_>,
        task: impl FnOnce(&Connection) -> Result<Value, String> + Send,
    ) -> PyResult<Py<PyBytes>> {
        let result = py
            .detach(|| self.with_snapshot(task).and_then(encode_json))
            .map_err(raise)?;
        Ok(PyBytes::new(py, &result).unbind())
    }

    fn with_snapshot<T>(
        &self,
        task: impl FnOnce(&Connection) -> Result<T, String>,
    ) -> Result<T, AnalysisError> {
        crate::with_read_snapshot_errors(
            &self.path,
            |connection| task(connection).map_err(AnalysisError::from),
            ("DATABASE_BEGIN", "DATABASE_CLOSE"),
        )
    }
}

fn encode_json(value: Value) -> Result<Vec<u8>, AnalysisError> {
    serde_json::to_vec(&value)
        .map_err(|error| AnalysisError::new("ANALYSIS_ERROR", error.to_string()))
}

pub(crate) fn json_to_py(py: Python<'_>, value: &Value) -> PyResult<Py<PyAny>> {
    Ok(match value {
        Value::Null => py.None().into_any(),
        Value::Bool(inner) => inner
            .into_pyobject(py)
            .unwrap()
            .to_owned()
            .into_any()
            .unbind(),
        Value::Number(number) => {
            if let Some(inner) = number.as_i64() {
                inner.into_pyobject(py).unwrap().into_any().unbind()
            } else if let Some(inner) = number.as_u64() {
                inner.into_pyobject(py).unwrap().into_any().unbind()
            } else {
                let literal = number.to_string();
                let number_type = if literal
                    .trim_start_matches('-')
                    .bytes()
                    .all(|byte| byte.is_ascii_digit())
                {
                    py.get_type::<PyInt>()
                } else {
                    py.get_type::<PyFloat>()
                };
                number_type.call1((literal,))?.unbind()
            }
        }
        Value::String(inner) => inner.into_pyobject(py).unwrap().into_any().unbind(),
        Value::Array(items) => items
            .iter()
            .map(|item| json_to_py(py, item))
            .collect::<PyResult<Vec<Py<PyAny>>>>()?
            .into_pyobject(py)?
            .into_any()
            .unbind(),
        Value::Object(map) => {
            let result = PyDict::new(py);
            for (key, item) in map {
                result.set_item(key, json_to_py(py, item)?)?;
            }
            result.into_any().unbind()
        }
    })
}

fn business_request(stage: &str, request_json: &str) -> Result<Value, AnalysisError> {
    match serde_json::from_str(request_json) {
        Ok(value) => Ok(value),
        Err(_) if EVIDENCE_INPUT_STAGES.contains(&stage) => crate::json_codec::parse(request_json)
            .map_err(|error| AnalysisError::new("INVALID_REQUEST", error)),
        Err(error) => Err(AnalysisError::new("INVALID_REQUEST", error.to_string())),
    }
}

#[pyfunction]
fn execution_result_view(py: Python<'_>, request_json: &str) -> PyResult<Py<PyAny>> {
    let result = py
        .detach(|| {
            let request = crate::json_codec::parse(request_json)
                .map_err(|error| AnalysisError::new("INVALID_REQUEST", error))?;
            Ok(crate::execution_view::build(
                &request["result"],
                &request["before_account_assets"],
                crate::execution_view::OrderPrices::Confirmed,
            ))
        })
        .map_err(raise)?;
    json_to_py(py, &result)
}

#[pyfunction]
fn stage_execution(py: Python<'_>, path: &str, request_json: &str) -> PyResult<Py<PyAny>> {
    let result = py
        .detach(|| {
            let request = business_request("persist_execution_state", request_json)?;
            crate::execution_ops::stage_execution(path, request)
        })
        .map_err(raise)?;
    json_to_py(py, &result)
}

#[pyfunction]
fn execution_notification_context(py: Python<'_>, request_json: &str) -> PyResult<Py<PyAny>> {
    let result = py
        .detach(|| {
            let request = crate::json_codec::parse(request_json)
                .map_err(|error| AnalysisError::new("INVALID_REQUEST", error))?;
            crate::notification_context::build(&request)
        })
        .map_err(raise)?;
    json_to_py(py, &result)
}

#[pyfunction]
fn instrument_specs_load(
    py: Python<'_>,
    path: &str,
    today: &str,
) -> PyResult<crate::instrument_catalog::StoredSpecs> {
    py.detach(|| {
        crate::logging::operation("instrument_catalog_load", &Value::Null, || {
            crate::instrument_catalog::load(path, today)
        })
    })
    .map_err(raise)
}

#[pyfunction]
fn instrument_specs_save(
    py: Python<'_>,
    path: &str,
    rows: &Bound<'_, PyAny>,
    source: &str,
    updated_at_us: i64,
) -> PyResult<Py<PyAny>> {
    let rows = rows
        .extract::<Vec<crate::instrument_catalog::Specs>>()
        .map_err(|err| {
            raise(AnalysisError::new(
                "INSTRUMENT_CATALOG_VALUE",
                err.to_string(),
            ))
        })?;
    if rows
        .iter()
        .any(|row| !row.multiplier.is_finite() || !row.tick.is_finite())
    {
        return Err(pyo3::exceptions::PyValueError::new_err(
            "合约规格须为有限数",
        ));
    }
    let result = py
        .detach(|| {
            crate::logging::operation("instrument_catalog_save", &Value::Null, || {
                crate::instrument_catalog::save(path, rows, source, updated_at_us)
            })
        })
        .map_err(raise)?;
    json_to_py(py, &result)
}

#[pyfunction]
fn control_open(
    py: Python<'_>,
    path: &str,
    io: &Bound<'_, PyAny>,
    now: i64,
    ledger: &Bound<'_, PyAny>,
    active: Option<String>,
) -> PyResult<()> {
    let zone = io
        .getattr("policy")?
        .getattr("timezone")?
        .extract::<String>()?;
    let (day, start, end) =
        crate::submissions::effective_window(now, &zone).map_err(PyTypeError::new_err)?;
    let request = serde_json::json!({
        "account_id": crate::control_policy_python::input(&io.getattr("account_id")?)?,
        "control_date": day, "start_ms": start, "end_ms": end, "active_instance_id": active
    });
    let cached = ledger
        .call_method1("control_baseline", (&day, &zone))?
        .extract::<Option<bool>>()?;
    let baseline = py
        .detach(|| {
            let baseline = if cached.is_none() {
                Some(crate::control_store::load_baseline(path, &request)?)
            } else {
                None
            };
            Ok::<_, AnalysisError>(baseline)
        })
        .map_err(raise)?;
    io.setattr("started_at_ms", now)?;
    io.setattr(
        "monitor_incomplete",
        baseline.as_ref().map(|b| b.incomplete).or(cached),
    )?;
    io.setattr("baseline", baseline)
}

#[pyfunction]
fn control_flush(
    py: Python<'_>,
    path: &str,
    io: &Bound<'_, PyAny>,
    now: i64,
    created: &str,
    close: bool,
) -> PyResult<(Vec<(String, i64)>, Option<String>)> {
    let records = io.call_method0("flush_records")?;
    let events = crate::control_policy_python::input(&records.get_item(1)?)?;
    if !close && events.as_array().is_some_and(Vec::is_empty) {
        return Ok((vec![], None));
    }
    let mut request =
        serde_json::json!({"counter_deltas":[],"events":events,"warning_created_at":created});
    let mut committed = Vec::new();
    if close {
        let deltas = records.get_item(0)?;
        for row in deltas.try_iter()? {
            let row = row?;
            committed.push((
                row.get_item("delta_uid")?.extract()?,
                row.get_item("delta_count")?.extract()?,
            ));
        }
        request["counter_deltas"] = crate::control_policy_python::input(&deltas)?;
        let mut session = serde_json::json!({"finished_at_ms":now});
        for key in [
            "instance_id",
            "account_id",
            "execution_id",
            "context_kind",
            "source",
            "started_at_ms",
        ] {
            session[key] = crate::control_policy_python::input(&io.getattr(key)?)?;
        }
        session["timezone"] =
            crate::control_policy_python::input(&io.getattr("policy")?.getattr("timezone")?)?;
        request["close_session"] = session;
    }
    let receipt = py
        .detach(|| crate::control_store::flush_records(path, &request))
        .map_err(raise)?;
    Ok((
        committed,
        receipt["warning_error"].as_str().map(str::to_owned),
    ))
}

#[pyfunction]
fn control_recover(
    py: Python<'_>,
    path: &str,
    deltas: &Bound<'_, PyAny>,
    events: &Bound<'_, PyAny>,
    created: &str,
    sessions: &Bound<'_, PyAny>,
) -> PyResult<()> {
    let request = serde_json::json!({
        "recover_sessions":crate::control_policy_python::input(sessions)?,
        "counter_deltas":crate::control_policy_python::input(deltas)?,
        "events":crate::control_policy_python::input(events)?,
        "warning_created_at":created,
    });
    let receipt = py
        .detach(|| crate::control_store::flush_records(path, &request))
        .map_err(raise)?;
    if let Some(error) = receipt["warning_error"].as_str() {
        return Err(pyo3::exceptions::PyRuntimeError::new_err(error.to_owned()));
    }
    Ok(())
}

#[pyfunction]
fn control_update_event_outcomes(
    py: Python<'_>,
    path: &str,
    events: &Bound<'_, PyAny>,
) -> PyResult<()> {
    let request = serde_json::json!({"events":crate::control_policy_python::input(events)?});
    py.detach(|| crate::control_store::update_event_outcomes(path, &request))
        .map_err(raise)?;
    Ok(())
}

fn business_operation(
    py: Python<'_>,
    path: &str,
    stage: &str,
    request_json: &str,
    operation: fn(&str, &Value) -> Result<Value, AnalysisError>,
) -> PyResult<Py<PyAny>> {
    let result = business_result(py, path, stage, request_json, operation)?;
    json_to_py(py, &result)
}

fn business_result<T: Send>(
    py: Python<'_>,
    path: &str,
    stage: &str,
    request_json: &str,
    operation: fn(&str, &Value) -> Result<T, AnalysisError>,
) -> PyResult<T> {
    py.detach(|| {
        let request = business_request(stage, request_json)?;
        crate::logging::operation(stage, &request, || operation(path, &request))
    })
    .map_err(raise)
}

fn with_target_canonicalizer<T>(
    callback: Option<&Py<PyAny>>,
    task: impl FnOnce(Option<&crate::target_view::Canonicalize<'_>>) -> Result<T, AnalysisError>,
) -> Result<T, AnalysisError> {
    let Some(callback) = callback else {
        return task(None);
    };
    task(Some(&|channel, symbols| {
        Python::attach(|py| {
            callback
                .call1(py, (channel, symbols))?
                .extract::<HashMap<String, String>>(py)
        })
        .map_err(|err| AnalysisError::new("ACCOUNT_TARGET_SYMBOL", err.to_string()))
    }))
}

#[pyfunction]
#[pyo3(signature = (path, request_json, canonicalize=None))]
fn account_dashboard_context(
    py: Python<'_>,
    path: &str,
    request_json: &str,
    canonicalize: Option<Py<PyAny>>,
) -> PyResult<Py<PyAny>> {
    let stage = "account_dashboard_context";
    let result = py
        .detach(|| {
            let request = business_request(stage, request_json)?;
            crate::logging::operation(stage, &request, || {
                with_target_canonicalizer(canonicalize.as_ref(), |aliases| {
                    crate::accounts::account_dashboard_context(path, &request, aliases)
                })
            })
        })
        .map_err(raise)?;
    json_to_py(py, &result)
}

#[pyfunction]
fn account_target_view(
    py: Python<'_>,
    path: &str,
    request_json: &str,
    canonicalize: Py<PyAny>,
) -> PyResult<Py<PyAny>> {
    let result = py
        .detach(|| {
            let request = business_request("account_target_view", request_json)?;
            let channel = request["channel"].as_str().ok_or_else(|| {
                AnalysisError::new("INVALID_REQUEST", "target channel must be a string")
            })?;
            let account_id = request["pairs"][0]["account_id"].as_i64().ok_or_else(|| {
                AnalysisError::new("INVALID_REQUEST", "target account id must be an integer")
            })?;
            with_target_canonicalizer(Some(&canonicalize), |aliases| {
                crate::with_read_snapshot(Path::new(path), |connection| {
                    let mut targets = crate::target_ops::account_targets_on(
                        connection,
                        &request["pairs"],
                        aliases,
                        |_| channel,
                    )?;
                    Ok(targets
                        .remove(&account_id.to_string())
                        .expect("requested account target"))
                })
            })
        })
        .map_err(raise)?;
    json_to_py(py, &result)
}

#[pyfunction]
#[pyo3(signature = (bundle_json, channel, canonicalize=None))]
fn project_target_view(
    py: Python<'_>,
    bundle_json: &str,
    channel: &str,
    canonicalize: Option<Py<PyAny>>,
) -> PyResult<Py<PyAny>> {
    let result = py
        .detach(|| {
            let bundle = business_request("target_operation", bundle_json)?;
            with_target_canonicalizer(canonicalize.as_ref(), |aliases| {
                crate::target_view::account(&bundle, channel, aliases)
            })
        })
        .map_err(raise)?;
    json_to_py(py, &result)
}

fn business_json_operation(
    py: Python<'_>,
    path: &str,
    stage: &str,
    request_json: &str,
    operation: fn(&str, &Value) -> Result<Value, AnalysisError>,
) -> PyResult<Py<PyBytes>> {
    business_bytes_operation(py, path, stage, request_json, |path, request| {
        operation(path, request).and_then(encode_json)
    })
}

fn business_bytes_operation(
    py: Python<'_>,
    path: &str,
    stage: &str,
    request_json: &str,
    operation: impl FnOnce(&str, &Value) -> Result<Vec<u8>, AnalysisError> + Send,
) -> PyResult<Py<PyBytes>> {
    let result = py
        .detach(|| {
            let request = business_request(stage, request_json)?;
            crate::logging::operation(stage, &request, || operation(path, &request))
        })
        .map_err(raise)?;
    Ok(PyBytes::new(py, &result).unbind())
}

macro_rules! business_operations {
    ($register:ident, $execute:ident, $output:ty; $($name:ident => $operation:path),* $(,)?) => {
        $(
            #[pyfunction]
            fn $name(py: Python<'_>, path: String, request_json: &str) -> PyResult<Py<$output>> {
                $execute(py, &path, stringify!($name), request_json, $operation)
            }
        )*

        fn $register(module: &Bound<'_, PyModule>) -> PyResult<()> {
            $(module.add_function(wrap_pyfunction!($name, module)?)?;)*
            Ok(())
        }
    };
}

business_operations! { register_business_operations, business_operation, PyAny;
    freeze_execution_input => crate::business_facts_ops::freeze_execution_input,
    freeze_execution_after_assets => crate::business_facts_ops::freeze_execution_after_assets,
    migration_current => crate::migrations::migration_current,
    migration_check => crate::migrations::migration_check,
    migration_upgrade => crate::migrations::migration_upgrade,
    migration_downgrade => crate::migrations::migration_downgrade,
    instrument_catalog_list => crate::instrument_catalog::list,
    instrument_catalog_delete => crate::instrument_catalog::delete,
    database_probe => crate::database_probe::probe,
    account_get => crate::accounts::account_get,
    account_public => crate::accounts::account_public,
    cash_flow_operation => crate::cash_flows::operation,
    account_create => crate::accounts::account_create,
    account_create_replay => crate::accounts::account_create_replay,
    account_copy => crate::accounts::account_copy,
    account_update => crate::accounts::account_update,
    account_archive => crate::accounts::account_archive,
    account_delete => crate::accounts::account_delete,
    account_next_run_context => crate::accounts::account_next_run_context,
    account_latest_portfolio => crate::accounts::account_latest_portfolio,
    account_stop_for_clear => crate::accounts::account_stop_for_clear,
    time_check_start => crate::time_check::start,
    time_check_persist => crate::time_check::persist,
    time_check_save => crate::time_check::save,
    time_check_claim => crate::time_check::claim,
    connection_begin => crate::connection_state::connection_begin,
    connection_observe => crate::connection_state::connection_observe,
    connection_end => crate::connection_state::connection_end,
    connection_recover => crate::connection_state::connection_recover,
    connection_accounts => crate::connection_state::connection_accounts,
    browser_notification_batch => crate::browser_feed::batch,
    notifications_pending => crate::notifications::pending,
    notifications_claim => crate::notifications::claim,
    notifications_finish => crate::notifications::finish,
    notifications_recover => crate::notifications::recover,
    notifications_record_system => crate::notifications::record_system,
    notifications_context_data => crate::notifications::context_data,
    notifications_preview => crate::notifications::preview,
    signal_records => crate::notifications::signal_records,
    execution_receipts => crate::receipts::open,
    execution_receipt => crate::receipts::lookup,
    execution_accepted => crate::receipts::accept,
    execution_started => crate::receipts::start,
    execution_cancel_requested => crate::receipts::cancel,
    supplement_create_group => crate::supplements::create_group,
    supplement_step => crate::supplements::step,
    supplement_signal_step => crate::supplements::signal_step,
    supplement_has_execution_steps => crate::supplements::has_execution_steps,
    supplement_cancel_groups => crate::supplements::cancel_groups,
    supplement_expire_group => crate::supplements::expire_group,
    supplement_recover => crate::supplements::recover_supplements,
    runtime_sync_begin_attempt => crate::runtime_sync::begin_attempt,
    runtime_sync_finish_attempt => crate::runtime_sync::finish_attempt,
    runtime_sync_scan => crate::runtime_sync::scan,
    runtime_sync_scheduler_account => crate::runtime_sync::scheduler_account,
    runtime_sync_record_schedule_skip => crate::runtime_sync::record_schedule_skip,
    portfolio_operation => crate::portfolio_ops::portfolio_operation,
    target_operation => crate::target_ops::target_operation,
    persist_execution_state => crate::execution_ops::persist_execution_state,
    asset_snapshot_write => crate::asset_ops::asset_snapshot_write,
    asset_snapshot_latest => crate::asset_ops::asset_snapshot_latest,
    save_order_recovery => crate::execution_ops::save_order_recovery,
    analysis_context => crate::analysis_ops::context,
    analysis_calendar_save => crate::analysis_ops::save_calendar,
    analysis_commit_confirmed => crate::analysis_ops::commit_confirmed,
    settlement_fees => crate::analysis::settlement::save,
    income_statement => crate::analysis::income::operation,
    ctp_statements => crate::ctp_statements::operation,
    analysis_save_quotes => crate::analysis::manual_quotes::save,
    analysis_query => crate::analysis::query,
    analysis_update => crate::analysis::update,
    execution_read => crate::execution_reads::execution_read,
    control_monitor_recover => crate::control_monitor::control_monitor_recover,
    save_order_submission => crate::submissions::save_order_submission,
    save_submission_monitor => crate::submissions::save_submission_monitor,
    order_execution_links => crate::submissions::order_execution_links,
    transfer_data => crate::transfer_ops::transfer,
    maintenance_replay_report => crate::maintenance_ops::replay_report,
    maintenance_replay_observe => crate::maintenance_ops::replay_observe,
}

business_operations! { register_bytes_operations, business_bytes_operation, PyBytes;
    account_list_json => crate::accounts::account_list_json,
    account_info_json => crate::accounts::account_info_json,
    account_connection_json => crate::accounts::account_connection_json,
    account_portfolio_records_json => crate::accounts::account_portfolio_records_json,
}

#[pyfunction]
#[pyo3(signature = (path, request_json, control=None))]
fn collect_evidence(
    py: Python<'_>,
    path: String,
    request_json: &str,
    control: Option<&EvidenceCancellation>,
) -> PyResult<Py<PyAny>> {
    let cancelled = control
        .map(|control| Arc::clone(&control.cancelled))
        .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    let result = py
        .detach(|| {
            let request = business_request("collect_evidence", request_json)?;
            crate::evidence_ops::collect_evidence_with_control(&path, &request, &cancelled)
        })
        .map_err(raise)?;
    json_to_py(py, &result)
}

business_operations! { register_json_operations, business_json_operation, PyBytes;
    list_execution_events_json => crate::audit_ops::list_execution_events_json,
    list_execution_artifacts_json => crate::audit_ops::list_execution_artifacts_json,
    account_runtime_sync_json => crate::runtime_sync::public_state,
    notifications_get_system_json => crate::notifications::get_system,
    portfolio_query_json => crate::portfolio_ops::portfolio_query,
    portfolio_operation_json => crate::portfolio_ops::portfolio_operation,
    account_update_backtest => crate::accounts::account_update_backtest,
    control_audit_summary_json => crate::control_audit::control_audit_summary,
    control_audit_executions_json => crate::control_audit::control_audit_executions,
    control_audit_events_json => crate::control_audit::control_audit_events,
}

macro_rules! store_operations {
    ($register:ident, $execute:ident, $output:ty; $(
        $(#[$metadata:meta])*
        $name:ident($($argument:ident: $kind:ty),* $(,)?) => |$connection:ident| $task:expr;
    )*) => {
        $(
            #[pyfunction]
            $(#[$metadata])*
            fn $name(py: Python<'_>, store: &Store, $($argument: $kind),*) -> PyResult<Py<$output>> {
                store.$execute(py, |$connection| $task)
            }
        )*
        fn $register(module: &Bound<'_, PyModule>) -> PyResult<()> {
            $(module.add_function(wrap_pyfunction!($name, module)?)?;)*
            Ok(())
        }
    };
}

macro_rules! detached_operations {
    ($register:ident; $(
        $name:ident($($argument:ident: $kind:ty),* $(,)?) -> $output:ty => $operation:path;
    )*) => {
        $(
            #[pyfunction]
            fn $name(py: Python<'_>, $($argument: $kind),*) -> PyResult<$output> {
                py.detach(|| $operation($($argument),*)).map_err(raise)
            }
        )*
        fn $register(module: &Bound<'_, PyModule>) -> PyResult<()> {
            $(module.add_function(wrap_pyfunction!($name, module)?)?;)*
            Ok(())
        }
    };
}

store_operations! { register_store_bytes, json_bytes, PyBytes;
    /// 同步计算账户绩效;费率从账户行读取，资金权重使用固定的 cs 口径。
    #[pyo3(signature = (store, account_id, range=None, include_backtest=true, verify_source=false, expected_source_version=None))]
    account_performance(
        account_id: i64,
        range: Option<&str>,
        include_backtest: bool,
        verify_source: bool,
        expected_source_version: Option<i64>,
    ) => |connection| {
        // 回测口径存于 account_settings.backtest JSON 列;无行/缺省回退 0.0,
        // 账户资金权重固定使用 cs 口径。
        let fee: f64 = connection
            .query_row(
                "SELECT COALESCE(json_extract(backtest,'$.backtest_fee_rate'),0.0) \
             FROM account_settings WHERE account_id=?1",
                [account_id],
                |row| row.get(0),
            )
            .unwrap_or(0.0);
        let range: Option<&'static str> = match range {
            None => Ok(None),
            Some("30") => Ok(Some("30")),
            Some("90") => Ok(Some("90")),
            Some("all") => Ok(Some("all")),
            Some(_) => Err("INVALID_REQUEST: range must be 30, 90 or all".to_owned()),
        }?;
        performance::performance(
            connection,
            &PerformanceRequest {
                account_id,
                range,
                include_backtest,
                // 响应契约包含 bindings 与 calendar,同步计算按带元数据口径返回。
                include_metadata: true,
                require_observation_facts: false,
                expected_source_version: if verify_source {
                    SourceVersionCheck::Version(expected_source_version)
                } else {
                    SourceVersionCheck::Skip
                },
                backtest_fee_rate: fee,
            },
        )
    };

    #[allow(clippy::too_many_arguments)]
    order_submissions(
        account_id: i64,
        day: &str,
        timezone: &str,
        start_ms: i64,
        end_ms: i64,
        limit: i64,
    ) => |connection| crate::submissions::page(
        connection, account_id, day, timezone, start_ms, end_ms, limit,
    );

    #[allow(clippy::too_many_arguments)]
    submission_monitor_json(
        account_id: i64,
        day: &str,
        timezone: &str,
        start_ms: i64,
        end_ms: i64,
        now_ms: i64,
    ) => |connection| crate::submissions::monitor(
        connection, account_id, day, timezone, start_ms, end_ms, now_ms,
    );

    asset_snapshots(
        account_id: i64,
        skip: i64,
        limit: i64,
    ) => |connection| crate::assets::page(connection, account_id, skip, limit);

    #[pyo3(signature = (store, account_id, skip, limit, execution_id=None, record_id=None))]
    execution_records(
        account_id: i64,
        skip: i64,
        limit: i64,
        execution_id: Option<&str>,
        record_id: Option<i64>,
    ) => |connection| crate::executions::page(connection, account_id, skip, limit, execution_id, record_id);

    execution_record_detail(
        account_id: i64,
        record_id: i64,
    ) => |connection| crate::executions::detail(connection, account_id, record_id);

    #[pyo3(signature = (store, account_id, skip, limit, since=None, until=None))]
    journal(
        account_id: i64,
        skip: i64,
        limit: i64,
        since: Option<&str>,
        until: Option<&str>,
    ) => |connection| crate::journal::page(connection, account_id, skip, limit, since, until);

    #[pyo3(signature = (store, account_id, since, until, symbol=None))]
    activity_symbols(
        account_id: i64,
        since: &str,
        until: &str,
        symbol: Option<&str>,
    ) => |connection| crate::symbols::query(connection, account_id, since, until, symbol);


}

detached_operations! { register_queue_operations;
    queue_enqueue(
        path: &str,
        account_id: i64,
        force: bool,
    ) -> () => crate::analysis_queue::enqueue;

    queue_recover(
        path: &str,
        logic: &str,
        engine: &str,
    ) -> () => crate::analysis_queue::recover;

    queue_release(
        path: &str,
        account_id: i64,
        version: i64,
        token: &str,
    ) -> () => crate::analysis_queue::release;

    queue_fail(
        path: &str,
        account_id: i64,
        version: i64,
        token: &str,
        now: f64,
    ) -> () => crate::analysis_queue::fail;
}

#[pyfunction]
fn close_database(py: Python<'_>, path: String) -> PyResult<()> {
    py.detach(|| crate::storage_connection::migration_guard(Path::new(&path)).map(drop))
        .map_err(raise)
}

#[pyfunction]
fn queue_claim(py: Python<'_>, path: &str, now: f64, token: &str) -> PyResult<Py<PyAny>> {
    let result = py
        .detach(|| crate::analysis_queue::claim(path, now, token))
        .map_err(raise)?;
    json_to_py(py, &result.unwrap_or(Value::Null))
}

#[pyfunction]
fn scan_algorithm_directory(py: Python<'_>, path: String) -> PyResult<Py<PyAny>> {
    let preview = py
        .detach(|| crate::algorithm_discovery::scan_directory(Path::new(&path)))
        .map_err(|error| PyOSError::new_err(error.to_string()))?;
    let value =
        serde_json::to_value(preview).map_err(|error| PyTypeError::new_err(error.to_string()))?;
    json_to_py(py, &value)
}

#[pyfunction]
fn settlement_trading_day(content: &str, day: &str) -> PyResult<String> {
    crate::ctp_settlement::trading_day(content, day)
        .map(str::to_owned)
        .map_err(pyo3::exceptions::PyValueError::new_err)
}

#[pymodule]
fn _core(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(control_open, m)?)?;
    m.add_function(wrap_pyfunction!(control_flush, m)?)?;
    m.add_function(wrap_pyfunction!(control_recover, m)?)?;
    m.add_function(wrap_pyfunction!(control_update_event_outcomes, m)?)?;
    m.add_function(wrap_pyfunction!(instrument_specs_load, m)?)?;
    m.add_function(wrap_pyfunction!(instrument_specs_save, m)?)?;
    m.add_function(wrap_pyfunction!(settlement_trading_day, m)?)?;
    m.add("ANALYSIS_FACT_SCHEMA", 42)?;
    m.add("PUBLIC_HEAD", crate::migrations::PUBLIC_HEAD)?;
    m.add(
        "ALGORITHM_DISCOVERY_BACKEND",
        crate::algorithm_discovery::block_backend(),
    )?;
    m.add_function(wrap_pyfunction!(scan_algorithm_directory, m)?)?;
    m.add(
        "EVIDENCE_INPUT_STAGES",
        PyTuple::new(m.py(), EVIDENCE_INPUT_STAGES)?,
    )?;
    m.add_class::<Store>()?;
    m.add_class::<crate::control_monitor::QuotaMonitor>()?;
    m.add("TRANSFER_PACKAGE_VERSION", 1)?;
    m.add_class::<EvidenceCancellation>()?;
    crate::control_policy_python::register(m)?;
    crate::logging_python::register(m)?;
    crate::execution_replay_python::register(m)?;
    m.add_function(wrap_pyfunction!(close_database, m)?)?;
    m.add_function(wrap_pyfunction!(queue_claim, m)?)?;
    register_queue_operations(m)?;
    register_store_bytes(m)?;
    register_business_operations(m)?;
    register_json_operations(m)?;
    register_bytes_operations(m)?;
    m.add_function(wrap_pyfunction!(collect_evidence, m)?)?;
    m.add_class::<crate::evidence_zip::EvidenceZip>()?;
    m.add_function(wrap_pyfunction!(account_dashboard_context, m)?)?;
    m.add_function(wrap_pyfunction!(account_target_view, m)?)?;
    m.add_function(wrap_pyfunction!(project_target_view, m)?)?;
    m.add_function(wrap_pyfunction!(execution_notification_context, m)?)?;
    m.add_function(wrap_pyfunction!(stage_execution, m)?)?;
    m.add_function(wrap_pyfunction!(execution_result_view, m)?)?;
    m.add("NativeError", m.py().get_type::<NativeError>())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonfinite_input_keeps_number_object_and_string_identity_only_for_fact_stages() {
        let input = r#"{"values":[NaN,Infinity,-Infinity,{"invalid_number":"nan"},"NaN"]}"#;
        for stage in EVIDENCE_INPUT_STAGES {
            let request = business_request(stage, input).unwrap();
            assert_eq!(request["values"][0].to_string(), "NaN");
            assert_eq!(request["values"][1].to_string(), "Infinity");
            assert_eq!(request["values"][2].to_string(), "-Infinity");
            assert_eq!(request["values"][3]["invalid_number"], "nan");
            assert_eq!(request["values"][4], "NaN");
        }
        let error = business_request("account_create", input).unwrap_err();
        assert_eq!(error.code, "INVALID_REQUEST");
    }
}

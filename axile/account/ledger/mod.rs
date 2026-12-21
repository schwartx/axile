//! Python 只持有账户级账本。各交易接口独立提供账户观测和行情。
mod assets;
mod codec;
mod engine;
mod driver;
mod context;
mod planning;
mod commands;
mod orders;
pub(crate) use orders::manual_cancel;
mod dispatch;
pub(crate) use dispatch::request as dispatch_request;
pub(crate) use driver::drive;
pub(crate) use request::{deadlines,prepare_plan};
mod executor;
mod facts;
mod gm;
mod ledger;
mod output;
mod price;
mod replay;
pub(crate) use replay::Replay;
mod request;
mod risk;
pub(crate) use ledger::PyLedger;
pub(crate) use output::{payload,closed_result};
pub(crate) use risk::PyRisk;
pub(crate) use facts::{PyOrder,PyTrade};
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;

type TradeFeed = std::sync::Arc<axile_storage::TradeSender>;

pub(crate) struct TradeWriter(std::thread::JoinHandle<Result<(), axile_storage::error::AnalysisError>>);

impl TradeWriter {
    pub fn start(py: Python<'_>, ledger: &Py<PyLedger>, path: &str, id: i64) -> PyResult<Self> {
        let (send, worker) = axile_storage::start_trade_writer(path.into(), id)?;
        ledger.try_borrow_mut(py)?.2 = Some(send);
        Ok(Self(worker))
    }

    pub fn close(self, ledger: &Py<PyLedger>) -> PyResult<()> {
        let result = Python::attach(|py| {
            let mut book = ledger.try_borrow_mut(py)?;
            let result = book.publish_trades();
            book.2 = None;
            result
        });
        self.0.join()
            .map_err(|_| PyRuntimeError::new_err("账户成交写入线程异常退出"))?
            .map_err(axile_storage::python::raise)?;
        result
    }
}

#[pyfunction]
fn start_account_storage(
    py: Python<'_>,
    ledger: Py<PyLedger>,
    path: std::path::PathBuf,
    account_id: i64,
) -> PyResult<Bound<'_, pyo3::types::PyCFunction>> {
    let writer = TradeWriter::start(py, &ledger, &path.to_string_lossy(), account_id)?;
    let worker = std::sync::Mutex::new(Some(writer));
    pyo3::types::PyCFunction::new_closure(py, None, None, move |args, _| -> PyResult<()> {
        let Some(writer) = worker.lock().unwrap().take() else { return Ok(()) };
        args.py().detach(|| writer.close(&ledger))
    })
}

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add(
        "COMMON_SESSION_CLOSED",
        axile_accounting::conclusion::CLOSED,
    )?;
    m.add(
        "SESSION_CLOSED_MESSAGE",
        axile_accounting::conclusion::CLOSED_MESSAGE,
    )?;
    m.add_class::<codec::PriceValueConversion>()?;
    m.add_class::<codec::TargetSizingDecision>()?;
    m.add_class::<codec::AlgorithmResult>()?;
    m.add_function(wrap_pyfunction!(codec::_bind, m)?)?;
    m.add_function(wrap_pyfunction!(output::session_closed_scope, m)?)?;
    m.add_function(wrap_pyfunction!(output::normal_session_skip, m)?)?;
    m.add_function(wrap_pyfunction!(output::execution_outcome, m)?)?;
    m.add_function(wrap_pyfunction!(output::record_conclusion, m)?)?;
    m.add_function(wrap_pyfunction!(output::is_success_status, m)?)?;
    m.add_class::<replay::Capture>()?;
    m.add_class::<price::PyPrice>()?;
    m.add_class::<price::PyFeed>()?;
    m.add_class::<dispatch::Quota>()?;
    m.add("AccountControlBlockedError",m.py().get_type::<dispatch::AccountControlBlockedError>())?;
    m.add_function(wrap_pyfunction!(dispatch::dispatch,m)?)?;
    m.add_function(wrap_pyfunction!(dispatch::get_control_session,m)?)?;
    m.add_function(wrap_pyfunction!(request::position_targets, m)?)?;
    m.add_function(wrap_pyfunction!(request::prepare_execution, m)?)?;
    m.add_function(wrap_pyfunction!(request::product_deadlines, m)?)?;
    m.add_function(wrap_pyfunction!(engine::volume_bounds, m)?)?;
    m.add_class::<gm::GMSymbolResolver>()?;
    m.add_function(wrap_pyfunction!(codec::index_row, m)?)?;
    m.add_function(wrap_pyfunction!(codec::decode_index, m)?)?;
    m.add_function(wrap_pyfunction!(codec::conversion, m)?)?;
    m.add_function(wrap_pyfunction!(codec::decode_conversion, m)?)?;
    m.add_class::<facts::PyOrder>()?;
    m.add_class::<facts::PyTrade>()?;
    m.add_class::<assets::PyFee>()?;
    m.add_class::<assets::PyPosition>()?;
    m.add_class::<assets::PyAssets>()?;
    m.add_class::<facts::PyOrderStatus>()?;
    m.add(
        "DEGRADED_SOURCES",
        pyo3::types::PyTuple::new(
            m.py(),
            axile_accounting::assets::DEGRADED_SOURCES.iter().copied(),
        )?,
    )?;
    m.add("CommandError", m.py().get_type::<ledger::CommandError>())?;
    m.add_class::<ledger::PyTurnover>()?;
    m.add_class::<engine::PyCommand>()?;
    m.add_class::<engine::PyOrderState>()?;
    m.add_class::<engine::PyQuantities>()?;
    m.add_class::<engine::PyProgress>()?;
    m.add_class::<risk::PublicRequests>()?;
    m.add_class::<risk::PyRisk>()?;
    m.add_function(wrap_pyfunction!(executor::preview_weights, m)?)?;
    m.add_function(wrap_pyfunction!(executor::closed_result, m)?)?;
    m.add_function(wrap_pyfunction!(output::stage_execution, m)?)?;
    m.add_function(wrap_pyfunction!(executor::clear_targets, m)?)?;
    m.add_function(wrap_pyfunction!(executor::futures_scope, m)?)?;
    m.add_class::<executor::PyExecutor>()?;
    m.add_class::<context::Leg>()?;
    m.add_function(wrap_pyfunction!(commands::cancel_all_orders,m)?)?;
    m.add_class::<executor::PySweep>()?;
    m.add_function(wrap_pyfunction!(start_account_storage, m)?)?;
    m.add_class::<ledger::PyLedger>()
}

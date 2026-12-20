//! Python 只持有账户级账本。各渠道独立提供账户观测和行情。
mod assets;
mod codec;
mod engine;
mod executor;
mod facts;
mod gm;
mod ledger;
mod output;
mod price;
mod replay;
mod request;
mod risk;
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;

type TradeFeed = std::sync::Arc<axile_storage::TradeSender>;

/// 进程持有关闭函数；账本只交付成交变化，不管理写入线程。
#[pyfunction]
fn start_account_storage(
    py: Python<'_>,
    ledger: Py<ledger::PyLedger>,
    path: std::path::PathBuf,
    account_id: i64,
) -> PyResult<Bound<'_, pyo3::types::PyCFunction>> {
    let (send, worker) = axile_storage::start_trade_writer(path, account_id)?;
    ledger.try_borrow_mut(py)?.2 = Some(send);
    let worker = std::sync::Mutex::new(Some(worker));
    pyo3::types::PyCFunction::new_closure(py, None, None, move |args, _| -> PyResult<()> {
        let py = args.py();
        {
            let mut book = ledger.try_borrow_mut(py)?;
            book.publish_trades()?;
            book.2 = None;
        }
        let Some(worker) = worker.lock().unwrap().take() else {
            return Ok(());
        };
        // 提交通知可能正等 Python 锁。
        py.detach(move || worker.join())
            .map_err(|_| PyRuntimeError::new_err("账户成交写入线程异常退出"))?
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))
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
    m.add_function(wrap_pyfunction!(request::position_targets, m)?)?;
    m.add_function(wrap_pyfunction!(request::prepare_execution, m)?)?;
    m.add_function(wrap_pyfunction!(request::product_deadlines, m)?)?;
    m.add_function(wrap_pyfunction!(engine::volume_bounds, m)?)?;
    m.add_function(wrap_pyfunction!(request::matches_symbol_control, m)?)?;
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
    m.add_class::<executor::PySweep>()?;
    m.add_function(wrap_pyfunction!(start_account_storage, m)?)?;
    m.add_class::<ledger::PyLedger>()
}

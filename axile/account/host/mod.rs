//! 账户进程的插件边界。SDK 和算法共享原生账本、额度和时钟，回调只持有账户弱引用。
mod algorithm;
mod broker;
mod catalog;
mod clock;
mod errors;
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

use crate::runtime::{Account, Result, Startup};

pub(crate) use broker::Broker;
use clock::AccountClock;
use crate::runtime::ledger::{Risk,Ledger};
use pyo3::{
    create_exception,
    exceptions::{PyConnectionError, PyRuntimeError},
    prelude::*,
};

use std::{
    io::Read,
    sync::{mpsc, Arc, Mutex, Weak},
    time::Duration,
};
use tokio::task::JoinHandle;

create_exception!(_core, Busy, PyRuntimeError);

#[pyclass(frozen, module = "axile.shared._native._core")]
struct AccountRuntime {
    account: Arc<Account>,
    #[pyo3(get)]
    port: u16,
    worker: Mutex<Option<JoinHandle<Result<()>>>>,
    done: Mutex<Option<mpsc::Sender<()>>>,
}

fn monitor_parent(account: Weak<Account>) -> mpsc::Sender<()> {
    let (done, stopped) = mpsc::channel();
    std::thread::spawn(move || {
        if std::io::stdin().read(&mut [0u8; 1]).ok() != Some(0) {
            return;
        }
        if let Some(account) = account.upgrade() {
            account.stop(true);
        } else {
            return;
        }
        if matches!(
            stopped.recv_timeout(Duration::from_secs(15)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ) {
            std::process::exit(125);
        }
    });
    done
}

#[pymethods]
impl AccountRuntime {
    #[staticmethod]
    #[pyo3(signature=(database,account_id,token,sdk,settings,clock,*,socket=None,diagnostic=false,parent=false))]
    #[allow(clippy::too_many_arguments)]
    fn start(
        py: Python<'_>,
        database: String,
        account_id: i64,
        token: String,
        sdk: Py<PyAny>,
        settings: &[u8],
        clock: &AccountClock,
        socket: Option<String>,
        diagnostic: bool,
        parent: bool,
    ) -> PyResult<Option<Self>> {
        let settings =
            serde_json::from_slice(settings).map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        let broker = Broker::new(py, sdk)?;
        let startup = Startup {
            database,
            account_id,
            token,
            socket,
            diagnostic,
            settings,
            clock: clock.0.clone(),
        };
        let running = py.detach(move || {
            let _entered = pyo3_async_runtimes::tokio::get_runtime().enter();
            Account::start(startup, Box::new(broker))
        })?;
        Ok(running.map(|run| Self {
            done: Mutex::new(parent.then(|| monitor_parent(Arc::downgrade(&run.account)))),
            account: run.account,
            port: run.port,
            worker: Mutex::new(Some(run.worker)),
        }))
    }

    #[getter]
    fn instance_id(&self) -> &str {
        &self.account.instance
    }
    #[getter]
    fn config_key(&self) -> &str {
        &self.account.key
    }

    fn wait(&self, py: Python<'_>) -> PyResult<()> {
        let worker = self
            .worker
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("账户等待已结束"))?;
        let result = py.detach(|| pyo3_async_runtimes::tokio::get_runtime().block_on(worker));
        if let Some(sender) = self.done.lock().unwrap().take() {
            let _ = sender.send(());
        }
        result.map_err(|e| PyRuntimeError::new_err(e.to_string()))??;
        Ok(())
    }
}

#[pyclass(frozen)]
struct Services(Weak<Account>,Arc<Replay>);

impl Services {
    fn account(&self) -> PyResult<Arc<Account>> {
        self.0
            .upgrade()
            .ok_or_else(|| PyConnectionError::new_err("账户已关闭"))
    }
}

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder
        .worker_threads(2)
        .enable_all()
        .thread_name("axile-account");
    pyo3_async_runtimes::tokio::init(builder);
    m.add_class::<AccountRuntime>()?;
    m.add_class::<AccountClock>()?;
    m.add("Busy", m.py().get_type::<Busy>())
}

#[pyfunction]
fn start_account_storage(
    py:Python<'_>,
    ledger: Py<PyLedger>,
    path: std::path::PathBuf,
    account_id: i64,
) -> PyResult<Bound<'_, pyo3::types::PyCFunction>> {
    let book=ledger.try_borrow(py)?.0.clone();
    let writer=book.start_writer(&path.to_string_lossy(),account_id)?;
    let worker = std::sync::Mutex::new(Some(writer));
    pyo3::types::PyCFunction::new_closure(py, None, None, move |args, _| -> PyResult<()> {
        let Some(writer) = worker.lock().unwrap().take() else { return Ok(()) };
        Ok(args.py().detach(|| book.close_writer(writer))?)
    })
}

pub fn register_trading(m: &Bound<'_, PyModule>) -> PyResult<()> {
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

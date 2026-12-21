//! Python 账户进程入口。回调只持有账户弱引用。
use super::{
    broker::Broker,
    catalog::Instruments,
    clock::AccountClock,
    codec,
    error::Busy,
    execution,
    ledger::{self, assets, facts, Ledger},
    pb,
    quota::{
        dispatch,
        risk::{self, AccountRisk},
    },
    replay::{self, Replay},
    Account, Result, Startup,
};
use axile_storage::python::json_to_py;
use pyo3::types::PyBytes;
use pyo3::{
    exceptions::{PyConnectionError, PyRuntimeError},
    prelude::*,
};

use std::{
    io::Read,
    sync::{mpsc, Arc, Mutex, Weak},
    time::Duration,
};
use tokio::task::JoinHandle;

impl Broker {
    pub(super) fn bind(&self, account: &Arc<Account>) -> Result<()> {
        Python::attach(|py| {
            let runtime = Bound::new(
                py,
                AccountRuntime {
                    owner: Arc::downgrade(account),
                    config: Default::default(),
                    recording: account.replay.clone(),
                    clock: Py::new(py, AccountClock(account.clock.clone()))?,
                    port: Default::default(),
                    worker: Default::default(),
                    done: Default::default(),
                },
            )?;
            let catalog = self.catalog.get_or_init(|| Instruments { owner: Arc::downgrade(account) });
            runtime.setattr("ledger", self.ledger.bind(py))?;
            runtime.setattr("risk", AccountRisk(Arc::downgrade(account)))?;
            runtime.setattr("catalog", catalog.clone())?;
            let plugin = py
                .import("axile.brokers")?
                .call_method1("get_broker_plugin", (&account.broker_type,))?;
            runtime.setattr("plugin", &plugin)?;
            runtime.setattr(
                "session_kind",
                plugin
                    .getattr("descriptor")?
                    .getattr("schedule")?
                    .getattr("kind")?,
            )?;
            runtime.setattr("logger", py.import("loguru")?.getattr("logger")?)?;
            let _ = self.runtime.set(runtime.into_any().unbind());
            Ok(())
        })
    }
}

#[pyclass(frozen, dict, module = "axile.shared._native._core")]
struct AccountRuntime {
    owner: Weak<Account>,
    config: Mutex<Option<(String, Py<PyAny>)>>,
    recording: Arc<Replay>,
    #[pyo3(get)]
    clock: Py<AccountClock>,
    port: std::sync::OnceLock<u16>,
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
    #[pyo3(signature=(account_id,symbols))]
    fn contract_parameters(&self, py: Python<'_>, account_id: Option<i64>, symbols: Vec<String>) -> PyResult<Py<PyAny>> {
        self.owner()?.contract_parameters(py, account_id, symbols)
    }

    #[staticmethod]
    #[pyo3(signature=(database,account_id,token,settings,clock,*,socket=None,diagnostic=false,parent=false))]
    #[allow(clippy::too_many_arguments)]
    fn start(
        py: Python<'_>,
        database: String,
        account_id: i64,
        token: String,
        settings: &[u8],
        clock: &AccountClock,
        socket: Option<String>,
        diagnostic: bool,
        parent: bool,
    ) -> PyResult<Option<Py<Self>>> {
        let settings =
            serde_json::from_slice(settings).map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        let book = py.import("axile.shared.ledger")?.call_method0("Ledger")?;
        let ledger = book.cast::<Ledger>()?.try_borrow()?.clone();
        let broker = Broker::new(book.unbind());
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
            Account::start(startup, ledger, broker)
        })?;
        let Some(run) = running else { return Ok(None) };
        let runtime: Py<Self> = run.account.broker.runtime.get().unwrap().extract(py)?;
        let state = runtime.get();
        let _ = state.port.set(run.port);
        *state.worker.lock().unwrap() = Some(run.worker);
        if parent {
            *state.done.lock().unwrap() = Some(monitor_parent(Arc::downgrade(&run.account)));
        }
        Ok(Some(runtime))
    }

    #[getter]
    fn port(&self) -> Option<u16> {
        self.port.get().copied()
    }
    #[getter]
    fn instance_id(&self) -> PyResult<String> {
        Ok(self.owner()?.instance.clone())
    }
    #[getter]
    fn config_key(&self) -> PyResult<String> {
        Ok(self.owner()?.key.clone())
    }
    #[getter]
    fn account_id(&self) -> PyResult<i64> {
        Ok(self.owner()?.account_id)
    }
    #[getter]
    fn quotes(&self) -> PyResult<super::quotes::Quotes> {
        Ok(self.owner()?.quotes.lock().unwrap().clone())
    }
    fn _reset_quotes(&self) -> PyResult<()> {
        *self.owner()?.quotes.lock().unwrap() = Default::default();
        Ok(())
    }
    #[getter]
    fn broker_type(&self) -> PyResult<String> {
        Ok(self.owner()?.broker_type.clone())
    }
    #[getter]
    fn broker(&self, py: Python<'_>) -> Option<Py<PyAny>> {
        self.owner.upgrade()?.broker.current(py)
    }
    #[getter]
    fn config(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let version = self.config_time()?;
        if let Some((_, value)) = self
            .config
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(v, _)| *v == version)
        {
            return Ok(value.clone_ref(py));
        }
        let model = py.import("axile.shared.db.models")?.getattr("Account")?;
        let value = py
            .import("axile.shared.serialization")?
            .call_method1("from_payload", (model, self.config_data(py)?))?
            .unbind();
        *self.config.lock().unwrap() = Some((version, value.clone_ref(py)));
        Ok(value)
    }
    #[getter]
    fn quota(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        let account = self.owner()?;
        account
            .risk
            .snapshot(true)?
            .map(|bytes| {
                Ok(py
                    .import("json")?
                    .call_method1("loads", (PyBytes::new(py, &bytes),))?
                    .unbind())
            })
            .transpose()
    }
    #[getter]
    fn execution(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        message(py, "Progress", self.owner()?.execution_frame())
    }
    #[getter]
    fn schedule(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        message(py, "AccountSchedule", self.owner()?.schedule_frame())
    }
    #[getter]
    fn connection(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        message(py, "Connection", self.owner()?.connection_frame()?)
    }
    #[getter]
    fn replay(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        message(py, "ReplayStatus", self.owner()?.replay.status())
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
    fn stock_auction(&self) -> PyResult<bool> {
        Ok(self.owner()?.stock_auction())
    }
    fn stock_cancel_allowed(&self) -> PyResult<bool> {
        Ok(self.owner()?.stock_cancel_allowed())
    }
    #[getter]
    fn config_time(&self) -> PyResult<String> {
        Ok(self.owner()?.config.lock().unwrap()["updated_at"]
            .as_str()
            .unwrap_or_default()
            .into())
    }
    #[getter]
    fn config_data(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let config = self.owner()?.config.lock().unwrap().clone();
        json_to_py(py, &config)
    }
    fn size_weights<'py>(
        &self,
        py: Python<'py>,
        weights: &Bound<'py, pyo3::types::PyDict>,
        assets: &Bound<'py, PyAny>,
        quotes: &Bound<'py, pyo3::types::PyDict>,
        reference: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, pyo3::types::PyDict>> {
        let account = self.owner()?;
        execution::pricing::size_weights(py, &account, weights, assets, quotes, reference)
    }
    #[getter]
    fn ready(&self) -> PyResult<bool> {
        Ok(self.owner()?.ready()?)
    }
    fn progress(&self, key: &str, phase: &str) -> PyResult<()> {
        self.owner()?.progress(key, phase);
        Ok(())
    }
    fn advance(&self, count: u32) -> PyResult<()> {
        self.owner()?.advance_repair(count);
        Ok(())
    }
    fn observe(&self, observation: &Bound<'_, PyAny>) -> PyResult<()> {
        let account = self.owner()?;
        let value = codec::payload(observation)?;
        observation.py().detach(|| account.observe(value));
        Ok(())
    }
    fn changed(&self, source: &str) -> PyResult<()> {
        use pb::watch_request::Topic::*;
        let account = self.owner()?;
        let topics: &[_] = match source {
            "QUOTE" => &[Estimate],
            "BALANCE" => &[Assets, Estimate],
            "ORDER" => &[Orders, Activity, Assets, Estimate],
            "FAILURE" => &[Activity, Orders],
            "SESSION" => {
                account.session_changed();
                return Ok(());
            }
            "MARKET" => &[Connection, Estimate],
            _ => return Ok(()),
        };
        for topic in topics {
            account.notify(*topic);
        }
        Ok(())
    }
    fn interrupt(&self, reason: String) -> PyResult<()> {
        let account = self.owner()?;
        account.disconnect_execution(reason);
        Ok(account.risk.interrupt()?)
    }
    #[getter]
    fn observer(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        self.recording.observer(py)
    }
}

fn message(py: Python<'_>, name: &str, data: impl prost::Message) -> PyResult<Py<PyAny>> {
    Ok(py
        .import("axile.shared.protocol.account_pb2")?
        .getattr(name)?
        .call_method1("FromString", (PyBytes::new(py, &data.encode_to_vec()),))?
        .unbind())
}

fn closed() -> PyErr {
    PyConnectionError::new_err("账户已关闭")
}
impl AccountRuntime {
    fn owner(&self) -> PyResult<Arc<Account>> {
        self.owner.upgrade().ok_or_else(closed)
    }
}

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(pyo3::wrap_pyfunction!(super::symbols::account_target_view, m)?)?;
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
    py: Python<'_>,
    ledger: Py<Ledger>,
    path: std::path::PathBuf,
    account_id: i64,
) -> PyResult<Bound<'_, pyo3::types::PyCFunction>> {
    let book = ledger.try_borrow(py)?.clone();
    let writer = book.start_writer(&path.to_string_lossy(), account_id)?;
    let worker = std::sync::Mutex::new(Some(writer));
    pyo3::types::PyCFunction::new_closure(py, None, None, move |args, _| -> PyResult<()> {
        let Some(writer) = worker.lock().unwrap().take() else {
            return Ok(());
        };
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
    m.add_class::<execution::output::TargetSizingDecision>()?;
    m.add_class::<codec::AlgorithmResult>()?;
    m.add_function(wrap_pyfunction!(codec::_bind, m)?)?;
    m.add_class::<replay::Capture>()?;
    m.add_class::<risk::Quota>()?;
    m.add(
        "AccountControlBlockedError",
        m.py().get_type::<dispatch::AccountControlBlockedError>(),
    )?;
    m.add_function(wrap_pyfunction!(dispatch::dispatch, m)?)?;
    m.add_function(wrap_pyfunction!(dispatch::get_control_session, m)?)?;
    m.add_function(wrap_pyfunction!(codec::index_row, m)?)?;
    m.add_function(wrap_pyfunction!(codec::decode_index, m)?)?;
    m.add_function(wrap_pyfunction!(codec::conversion, m)?)?;
    m.add_function(wrap_pyfunction!(codec::decode_conversion, m)?)?;
    m.add_class::<super::price::PyPrice>()?;
    m.add_class::<facts::PyOrder>()?;
    m.add_class::<facts::PyTrade>()?;
    m.add_class::<facts::PyQuantities>()?;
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
    m.add_class::<risk::PublicRequests>()?;
    m.add_function(wrap_pyfunction!(start_account_storage, m)?)?;
    m.add_class::<Ledger>()?;
    m.add_class::<super::quotes::Quotes>()?;
    use super::watch::estimate;
    m.add_function(wrap_pyfunction!(estimate::estimate_last, m)?)?;
    m.add_function(wrap_pyfunction!(estimate::estimate_futures, m)?)?;
    m.add_function(wrap_pyfunction!(estimate::estimate_wallet, m)?)?;
    execution::register(m)
}

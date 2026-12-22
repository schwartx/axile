//! Python 账户进程入口。回调只持有账户弱引用。
use super::{
    clock::AccountClock,
    codec,
    error::Busy,
    execution,
    ledger::{self, assets, facts, Ledger},
    quota::{
        dispatch,
        risk::{self, AccountRisk},
    },
    replay, Account, Result, Startup,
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

impl Account {
    pub(super) fn strategy_view(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let view = Bound::new(
            py,
            StrategyAccount {
                owner: self.owner.clone(),
                config: Default::default(),
                clock: Py::new(py, AccountClock(self.clock.clone()))?,
            },
        )?;
        view.setattr("risk", AccountRisk(self.owner.clone()))?;
        Ok(view.into_any().unbind())
    }

    pub(super) fn portfolio(
        &self,
        code: &str,
        key: Option<&str>,
        settings: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        Ok(Python::attach(|py| {
            let view = self.strategy_view(py)?;
            codec::payload(&py.import("axile.shared.portfolio_runner")?.call_method1(
                "run_account_portfolio",
                (view, code, key, json_to_py(py, settings)?),
            )?)
        })?)
    }
}

#[pyclass(frozen, dict, module = "axile.shared._native._core")]
struct StrategyAccount {
    owner: Weak<Account>,
    config: Mutex<Option<(String, Py<PyAny>)>>,
    #[pyo3(get)]
    clock: Py<AccountClock>,
}

// The launcher can wait for shutdown but holds no Broker or strategy state.
#[pyclass(frozen, module = "axile.shared._native._core")]
struct AccountWorker {
    #[pyo3(get)]
    port: u16,
    #[pyo3(get)]
    instance_id: String,
    #[pyo3(get)]
    config_key: String,
    worker: Mutex<Option<JoinHandle<Result<()>>>>,
    done: Option<mpsc::Sender<()>>,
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
impl AccountWorker {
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
        let ledger = Ledger::new(Some(clock.0.now()));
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
            Account::start(startup, ledger)
        })?;
        let Some(run) = running else { return Ok(None) };
        let done = parent.then(|| monitor_parent(Arc::downgrade(&run.account)));
        Ok(Some(Py::new(
            py,
            Self {
                port: run.port,
                instance_id: run.account.instance.clone(),
                config_key: run.account.key.clone(),
                worker: Mutex::new(Some(run.worker)),
                done,
            },
        )?))
    }

    fn wait(&self, py: Python<'_>) -> PyResult<()> {
        let worker = self
            .worker
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("账户等待已结束"))?;
        let result = py.detach(|| pyo3_async_runtimes::tokio::get_runtime().block_on(worker));
        if let Some(sender) = &self.done {
            let _ = sender.send(());
        }
        result.map_err(|e| PyRuntimeError::new_err(e.to_string()))??;
        Ok(())
    }
}

#[pymethods]
impl StrategyAccount {
    #[getter]
    fn account_id(&self) -> PyResult<i64> {
        Ok(self.owner()?.account_id)
    }
    #[getter]
    fn quotes(&self) -> PyResult<super::quotes::Quotes> {
        Ok(self.owner()?.quotes.lock().unwrap().clone())
    }
    #[getter]
    fn broker_type(&self) -> PyResult<String> {
        Ok(self.owner()?.broker_type.clone())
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
            .map(|frame| json_to_py(py, &serde_json::json!(frame)))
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
        assets: &assets::PyAssets,
        quotes: &Bound<'py, pyo3::types::PyDict>,
        reference: bool,
    ) -> PyResult<Bound<'py, pyo3::types::PyDict>> {
        let account = self.owner()?;
        execution::pricing::size_weights(py, &account, weights, assets, quotes, reference)
    }
    #[getter]
    fn ready(&self) -> PyResult<bool> {
        Ok(self.owner()?.ready()?)
    }
    // Portfolio functions consume copies of account facts. A native handle is
    // never exposed to the strategy, including during preview and trial runs.
    #[pyo3(signature=(key=None))]
    fn portfolio_assets(
        &self,
        py: Python<'_>,
        key: Option<&str>,
    ) -> PyResult<Py<assets::PyAssets>> {
        let a = self.owner()?;
        let b = a.broker()?;
        let basis = py.detach(|| -> Result<_> {
            if let Some(key) = key {
                b.initial_assets(key, false, false)?;
            } else {
                b.assets(None, false)?;
            }
            Ok(a.ledger.assets(None, key)?)
        })?;
        Py::new(py, assets::PyAssets::view(py, basis)?)
    }
    fn portfolio_quotes(
        &self,
        py: Python<'_>,
        symbols: Vec<String>,
    ) -> PyResult<std::collections::HashMap<String, super::price::PriceData>> {
        let a = self.owner()?;
        let b = a.broker()?;
        Ok(py.detach(|| {
            b.quotes(
                &symbols.iter().map(String::as_str).collect::<Vec<_>>(),
                false,
            )
        })?)
    }
    fn reference_quote(&self, py: Python<'_>, symbol: &str) -> PyResult<super::price::PriceData> {
        let a = self.owner()?;
        let b = a.broker()?;
        Ok(py.detach(|| b.reference_quote(symbol))?)
    }
    fn portfolio_orders(
        &self,
        py: Python<'_>,
        symbol: Option<&str>,
    ) -> PyResult<Vec<Py<facts::PyOrder>>> {
        let a = self.owner()?;
        let b = a.broker()?;
        py.detach(|| b.refresh_orders(symbol, None))?;
        let rows = a.ledger.lock().pending(symbol);
        rows.into_iter()
            .map(|o| Py::new(py, facts::PyOrder::from(o)))
            .collect()
    }
    fn portfolio_trades(
        &self,
        py: Python<'_>,
        symbol: String,
        order_id: String,
    ) -> PyResult<Vec<Py<facts::PyTrade>>> {
        let a = self.owner()?;
        let b = a.broker()?;
        let rows = py.detach(|| b.order_trades(&(symbol, order_id)))?;
        rows.into_iter()
            .map(|t| Py::new(py, facts::PyTrade::from(t)))
            .collect()
    }
    fn preview_assets(&self, py: Python<'_>) -> PyResult<assets::PyAssets> {
        assets::PyAssets::view(
            py,
            self.owner()?
                .ledger
                .assets(None, None)
                .map_err(ledger::error)?,
        )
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
impl StrategyAccount {
    fn owner(&self) -> PyResult<Arc<Account>> {
        self.owner.upgrade().ok_or_else(closed)
    }
}

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder
        .worker_threads(2)
        .enable_all()
        .thread_name("axile-account");
    pyo3_async_runtimes::tokio::init(builder);
    m.add_function(wrap_pyfunction!(broker_manifests, m)?)?;
    m.add_function(wrap_pyfunction!(validate_connection, m)?)?;
    m.add_function(wrap_pyfunction!(public_quotes, m)?)?;
    m.add_function(wrap_pyfunction!(market_request, m)?)?;
    m.add_function(wrap_pyfunction!(public_query, m)?)?;
    m.add_function(wrap_pyfunction!(close_markets, m)?)?;
    m.add_class::<AccountWorker>()?;
    m.add_class::<StrategyAccount>()?;
    m.add_class::<AccountClock>()?;
    m.add("Busy", m.py().get_type::<Busy>())
}

#[pyfunction]
fn start_account_storage(
    py: Python<'_>,
    reports: Py<ledger::StandaloneReports>,
    path: std::path::PathBuf,
    account_id: i64,
) -> PyResult<Bound<'_, pyo3::types::PyCFunction>> {
    let book = reports.get().ledger.clone();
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
    super::schedule::preview::register(m)?;
    super::schedule::templates::register(m)?;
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
    super::price::validation::register(m)?;
    m.add_class::<super::catalog::InstrumentRules>()?;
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
    m.add_class::<ledger::StandaloneReports>()?;
    m.add(
        "AccountRevisionChanged",
        m.py().get_type::<ledger::AccountRevisionChanged>(),
    )?;
    m.add_class::<super::quotes::Quotes>()?;
    use super::watch::estimate;
    m.add(
        "DEFAULT_QUOTE_MAX_AGE_SECONDS",
        estimate::DEFAULT_QUOTE_MAX_AGE_SECONDS,
    )?;
    m.add(
        "QUOTE_FUTURE_TOLERANCE_SECONDS",
        estimate::QUOTE_FUTURE_TOLERANCE_SECONDS,
    )?;
    execution::register(m)
}

#[pyfunction]
fn broker_manifests() -> PyResult<String> {
    Ok(crate::broker_registry::manifests()?)
}

#[pyfunction]
fn validate_connection(
    py: Python<'_>,
    broker_type: String,
    config: &Bound<'_, PyAny>,
    report: Py<PyAny>,
) -> PyResult<Py<PyAny>> {
    let config = codec::payload(config)?;
    let (tx, rx) = mpsc::channel();
    let state = py.detach(|| {
        std::thread::scope(|scope| {
            let worker = scope.spawn(move || {
                let _entered = pyo3_async_runtimes::tokio::get_runtime().enter();
                super::Broker::validate(&broker_type, config, tx)
            });
            for update in rx {
                Python::attach(|py| -> PyResult<()> {
                    report.call1(
                        py,
                        (
                            update["id"].as_str(),
                            update["status"].as_str(),
                            json_to_py(py, &update["details"])?,
                        ),
                    )?;
                    Ok(())
                })?;
            }
            let state = worker
                .join()
                .map_err(|_| PyRuntimeError::new_err("连接验证线程意外终止"))??;
            Ok::<_, PyErr>(state)
        })
    })?;
    json_to_py(py, &state)
}

fn public_data(
    py: Python<'_>,
    id: &str,
    config: &Bound<'_, PyAny>,
    op: &str,
    args: &Bound<'_, PyAny>,
) -> PyResult<super::broker::Response> {
    let config = codec::payload(config)?;
    let args = codec::payload(args)?;
    Ok(py.detach(|| {
        let _entered = pyo3_async_runtimes::tokio::get_runtime().enter();
        let (entry, info) = crate::broker_registry::resolve(id)?;
        super::broker::public::read(&entry, &info, id, config, op, &args)
    })?)
}
#[pyfunction]
fn public_quotes(
    py: Python<'_>,
    id: &str,
    config: &Bound<'_, PyAny>,
    op: &str,
    args: &Bound<'_, PyAny>,
) -> PyResult<std::collections::HashMap<String, super::price::PriceData>> {
    Ok(public_data(py, id, config, op, args)?
        .quotes
        .into_iter()
        .map(|q| (q.row.0.clone(), q))
        .collect())
}
#[pyfunction]
fn public_query(
    py: Python<'_>,
    id: &str,
    config: &Bound<'_, PyAny>,
    op: &str,
    args: &Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    json_to_py(py, &public_data(py, id, config, op, args)?.value)
}
#[pyfunction]
fn close_markets(py: Python<'_>) {
    py.detach(super::broker::public::close)
}

#[pyfunction]
fn market_request(py: Python<'_>, data: &[u8]) -> PyResult<Vec<u8>> {
    py.detach(|| -> Result<_> {
        let _entered = pyo3_async_runtimes::tokio::get_runtime().enter();
        let query: serde_json::Value = serde_json::from_slice(data)?;
        let id = query["broker_type"].as_str().unwrap_or_default();
        let (entry, info) = crate::broker_registry::resolve(id)?;
        Ok(super::encode(&super::broker::public::query(
            &entry, &info, &query,
        )))
    })
    .map_err(Into::into)
}

pub(super) fn draft(data: &[u8]) -> Result<Vec<u8>> {
    Ok(Python::attach(|py| -> PyResult<Vec<u8>> {
        py.import("axile.account.queries")?
            .call_method1("query", (PyBytes::new(py, data),))?
            .extract()
    })?)
}

//! Python 账户进程入口。回调只持有账户弱引用。
use super::{
    broker::QuoteUse,
    clock::AccountClock,
    codec,
    error::Busy,
    execution,
    ledger::{self, assets, facts},
    price::PriceData,
    quota::risk,
    replay, Account, Result, Startup,
};
use axile_storage::python::json_to_py;
use pyo3::{
    exceptions::{PyConnectionError, PyRuntimeError},
    prelude::*,
};

use std::{
    collections::HashMap,
    io::Read,
    sync::{mpsc, Arc, Mutex, Weak},
    time::Duration,
};
use tokio::task::JoinHandle;

use super::error::{from_py, to_py};
use axile_core::runtime::execution::driver::{Forms, Strategy};

#[derive(FromPyObject)]
#[pyo3(from_item_all)]
struct Callbacks {
    default_notification: String,
    notify_timeout: bool,
    portfolio: Py<PyAny>,
    custom_quotes: Py<PyAny>,
    subscribe_quotes: Py<PyAny>,
    validate_algorithms: Py<PyAny>,
    validate_notification: Py<PyAny>,
}

#[pyclass]
struct QuoteSink(axile_core::runtime::execution::driver::QuoteCallback);

#[pymethods]
impl QuoteSink {
    fn __call__(&self, py: Python<'_>, quote: Option<&PriceData>) {
        let row = quote.map(|q| q.0.clone());
        py.detach(|| (self.0)(row));
    }
}

pub(crate) fn strategy_view(account: &Account, py: Python<'_>) -> PyResult<Py<PyAny>> {
    Ok(Py::new(
        py,
        StrategyAccount {
            owner: account.owner.clone(),
        },
    )?
    .into_any())
}

#[pyclass(frozen, module = "axile.shared._native._core")]
struct StrategyAccount {
    owner: Weak<Account>,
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
    /// 宿主只提供回调和时钟，启动参数及握手响应与主管共用协议。
    #[staticmethod]
    fn handshake(
        py: Python<'_>,
        line: &[u8],
        database: &str,
        initialize: &Bound<'_, PyAny>,
        output: &Bound<'_, PyAny>,
    ) -> PyResult<Option<Py<Self>>> {
        let hello: crate::supervisor::Hello = serde_json::from_slice(line)
            .map_err(|err| PyRuntimeError::new_err(format!("账户启动消息无效: {err}")))?;
        if hello.database != database {
            return Err(PyRuntimeError::new_err("主进程和账户数据库不一致"));
        }
        let init = initialize.call1((hello.account_id,))?;
        let (settings, clock): (Callbacks, PyRef<'_, AccountClock>) = init.extract()?;
        let worker = Self::start(
            py,
            hello.database,
            hello.account_id,
            hello.token,
            settings,
            &clock,
            hello.socket,
            hello.diagnostic,
            true,
        )?;
        let reply = match &worker {
            Some(worker) => {
                let run = worker.get();
                format!("{} {} {}\n", run.port, run.instance_id, run.config_key)
            }
            None => "missing\n".to_owned(),
        };
        output.call_method1("write", (pyo3::types::PyBytes::new(py, reply.as_bytes()),))?;
        Ok(worker)
    }

    #[staticmethod]
    #[pyo3(signature=(database,account_id,token,settings,clock,*,socket=None,diagnostic=false,parent=false))]
    #[allow(clippy::too_many_arguments)]
    fn start(
        py: Python<'_>,
        database: String,
        account_id: i64,
        token: String,
        settings: Callbacks,
        clock: &AccountClock,
        socket: Option<String>,
        diagnostic: bool,
        parent: bool,
    ) -> PyResult<Option<Py<Self>>> {
        let portfolio = settings.portfolio;
        let startup = Startup {
            database,
            account_id,
            token,
            socket,
            diagnostic,
            notification_hash: crate::notification_hash(&settings.default_notification),
            notify_timeout: settings.notify_timeout,
            clock: clock.0.clone(),
            strategy: Strategy {
                portfolio: Box::new(move |account, code, key, settings| {
                    Python::attach(|py| {
                        let view = strategy_view(account, py)?;
                        let result =
                            portfolio.call1(py, (view, code, key, json_to_py(py, settings)?))?;
                        codec::payload(result.bind(py))
                    })
                    .map_err(from_py)
                }),
                forms: Some(Forms {
                    default_notification: settings.default_notification,
                    subscribe_quotes: Box::new(move |source, symbols, callback| {
                        let close = Python::attach(|py| {
                            settings.subscribe_quotes.call1(
                                py,
                                (
                                    json_to_py(py, source)?,
                                    symbols.to_vec(),
                                    QuoteSink(callback),
                                ),
                            )
                        })
                        .map_err(from_py)?;
                        Ok(Box::new(move || {
                            Python::attach(|py| {
                                if let Err(e) = close.call0(py) {
                                    e.write_unraisable(py, None);
                                }
                            })
                        }))
                    }),
                    custom_quotes: Box::new(move |code, symbols, starts| {
                        Python::attach(|py| {
                            let rows = settings
                                .custom_quotes
                                .call1(py, (code, symbols, json_to_py(py, starts)?))?;
                            codec::payload(rows.bind(py))
                        })
                        .map_err(from_py)
                    }),
                    algorithms: Box::new(move |fields| {
                        Python::attach(|py| {
                            settings
                                .validate_algorithms
                                .call1(py, (json_to_py(py, fields)?,))
                        })
                        .map(|_| ())
                        .map_err(from_py)
                    }),
                    notification: Box::new(move |code| {
                        Python::attach(|py| settings.validate_notification.call1(py, (code,)))
                            .map(|_| ())
                            .map_err(from_py)
                    }),
                }),
            },
        };
        let running = py
            .detach(move || {
                let _entered = pyo3_async_runtimes::tokio::get_runtime().enter();
                Account::start(startup)
            })
            .map_err(to_py)?;
        let Some(run) = running else { return Ok(None) };
        {
            let mut views = VIEWS.lock().unwrap();
            views.retain(|_, a| a.strong_count() != 0);
            views.insert(run.account.instance.clone(), Arc::downgrade(&run.account));
        }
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
        result
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?
            .map_err(to_py)?;
        Ok(())
    }
}

#[pymethods]
impl StrategyAccount {
    fn _resident_closed<'py>(
        &self,
        py: Python<'py>,
        symbol: String,
        generation: u64,
    ) -> PyResult<Bound<'py, PyAny>> {
        let account = self.owner()?;
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            account.resident_closed(&symbol, generation).await;
            Ok(())
        })
    }

    fn conditional_detail(&self, py: Python<'_>, id: &str) -> PyResult<Option<String>> {
        let account = self.owner()?;
        py.detach(|| account.conditional_detail(id))
            .map(|v| v.map(|doc| doc.to_string()))
            .map_err(to_py)
    }
    fn checkpoint(&self) -> PyResult<()> {
        let session = self
            .owner()?
            .risk
            .primary()
            .ok_or_else(|| PyRuntimeError::new_err("执行额度会话已结束"))?;
        session.checkpoint().map_err(to_py)
    }
    #[getter]
    fn account_id(&self) -> PyResult<i64> {
        Ok(self.owner()?.account_id)
    }
    #[getter]
    fn clock(&self) -> PyResult<AccountClock> {
        Ok(AccountClock(self.owner()?.clock.clone()))
    }
    fn trial_quotes(
        &self,
        py: Python<'_>,
        symbols: Vec<String>,
        timeout: f64,
    ) -> PyResult<HashMap<String, PriceData>> {
        let account = self.owner()?;
        let response = py
            .detach(|| {
                let _entered = account.runtime.enter();
                let config = account.config.lock().unwrap()["account_config"].clone();
                super::broker::public::read(
                    &account.plugin,
                    &config,
                    "subscribe",
                    &serde_json::json!({"symbols":symbols,"contracts":{},"timeout":timeout}),
                )
            })
            .map_err(to_py)?;
        Ok(quote_map(response))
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
        execution::python::sizing::size_weights(py, &account, weights, assets, quotes, reference)
    }
    #[getter]
    fn ready(&self) -> PyResult<bool> {
        self.owner()?.ready().map_err(to_py)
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
        let b = a.broker().map_err(to_py)?;
        let basis = py
            .detach(|| match key {
                Some(key) => a.ledger.assets(None, Some(key)).map_err(Into::into),
                None => b.assets(None, false),
            })
            .map_err(to_py)?;
        Py::new(py, assets::PyAssets::view(py, basis)?)
    }
    fn portfolio_quotes(
        &self,
        py: Python<'_>,
        symbols: Vec<String>,
    ) -> PyResult<HashMap<String, PriceData>> {
        let a = self.owner()?;
        let b = a.broker().map_err(to_py)?;
        Ok(py
            .detach(|| {
                b.quotes(
                    &symbols.iter().map(String::as_str).collect::<Vec<_>>(),
                    QuoteUse::Snapshot,
                )
            })
            .map_err(to_py)?
            .into_iter()
            .map(|(key, q)| (key, PriceData::from(q)))
            .collect())
    }
    fn reference_quote(&self, py: Python<'_>, symbol: &str) -> PyResult<PriceData> {
        let a = self.owner()?;
        let b = a.broker().map_err(to_py)?;
        py.detach(|| b.reference_quote(symbol))
            .map(PriceData::from)
            .map_err(to_py)
    }
    fn portfolio_orders(
        &self,
        py: Python<'_>,
        symbol: Option<&str>,
    ) -> PyResult<Vec<Py<facts::PyOrder>>> {
        let a = self.owner()?;
        let b = a.broker().map_err(to_py)?;
        py.detach(|| b.refresh_orders(symbol, None))
            .map_err(to_py)?;
        b.check_portfolio_orders(symbol).map_err(to_py)?;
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
        let b = a.broker().map_err(to_py)?;
        let rows = py
            .detach(|| b.order_trades(&(symbol, order_id)))
            .map_err(to_py)?;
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

fn closed() -> PyErr {
    PyConnectionError::new_err("账户已关闭")
}
impl StrategyAccount {
    fn owner(&self) -> PyResult<Arc<Account>> {
        self.owner.upgrade().ok_or_else(closed)
    }
}

// Existing read-only portfolio facade. Never expose a Driver, ledger or broker
// pointer to the language plugin.
static VIEWS: std::sync::LazyLock<Mutex<HashMap<String, Weak<Account>>>> =
    std::sync::LazyLock::new(Default::default);
#[pyfunction]
fn _strategy_view(instance: &str, py: Python<'_>) -> PyResult<Py<PyAny>> {
    let a = VIEWS
        .lock()
        .unwrap()
        .get(instance)
        .and_then(Weak::upgrade)
        .ok_or_else(closed)?;
    strategy_view(&a, py)
}

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder
        .worker_threads(2)
        .enable_all()
        .thread_name("axile-account");
    pyo3_async_runtimes::tokio::init(builder);
    m.add_function(wrap_pyfunction!(broker_manifests, m)?)?;
    m.add_function(wrap_pyfunction!(algorithm_context, m)?)?;
    m.add_function(wrap_pyfunction!(validate_connection, m)?)?;
    m.add_function(wrap_pyfunction!(run_validation_worker, m)?)?;
    m.add_class::<AccountWorker>()?;
    m.add_class::<StrategyAccount>()?;
    m.add_function(wrap_pyfunction!(_strategy_view, m)?)?;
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
    let writer = book
        .start_writer(&path.to_string_lossy(), account_id)
        .map_err(to_py)?;
    let worker = std::sync::Mutex::new(Some(writer));
    pyo3::types::PyCFunction::new_closure(py, None, None, move |args, _| -> PyResult<()> {
        let Some(writer) = worker.lock().unwrap().take() else {
            return Ok(());
        };
        args.py()
            .detach(|| book.close_writer(writer))
            .map_err(to_py)
    })
}

pub fn register_trading(m: &Bound<'_, PyModule>) -> PyResult<()> {
    super::schedule::preview::register(m)?;
    m.add(
        "COMMON_SESSION_CLOSED",
        axile_accounting::conclusion::CLOSED,
    )?;
    m.add(
        "SESSION_CLOSED_MESSAGE",
        axile_accounting::conclusion::CLOSED_MESSAGE,
    )?;
    m.add_class::<codec::PriceValueConversion>()?;
    m.add_function(wrap_pyfunction!(codec::_bind, m)?)?;
    m.add_class::<replay::Capture>()?;
    m.add_class::<risk::Quota>()?;
    m.add("dispatch", m.getattr("Quota")?.getattr("dispatch")?)?;
    m.add(
        "AccountControlBlockedError",
        m.py().get_type::<risk::AccountControlBlockedError>(),
    )?;
    m.add_function(wrap_pyfunction!(codec::index_row, m)?)?;
    m.add_function(wrap_pyfunction!(codec::decode_index, m)?)?;
    m.add_function(wrap_pyfunction!(codec::conversion, m)?)?;
    m.add_function(wrap_pyfunction!(codec::decode_conversion, m)?)?;
    m.add_class::<super::price::PriceData>()?;
    super::price::validation::register(m)?;
    m.add_class::<super::catalog::InstrumentRules>()?;
    m.add_class::<facts::PyOrder>()?;
    m.add_class::<facts::PyTrade>()?;
    m.add_class::<facts::PyQuantities>()?;
    m.add_class::<assets::PyFee>()?;
    m.add_class::<assets::PyPosition>()?;
    m.add_class::<assets::PyAssets>()?;
    m.add_class::<facts::PyOrderStatus>()?;
    m.add_class::<ledger::PyTurnover>()?;
    m.add_function(wrap_pyfunction!(start_account_storage, m)?)?;
    m.add_class::<ledger::StandaloneReports>()?;
    m.add(
        "AccountRevisionChanged",
        m.py().get_type::<ledger::AccountRevisionChanged>(),
    )?;
    m.add_class::<super::quotes::Quotes>()?;
    execution::python::register(m)
}

#[pyfunction]
#[pyo3(signature = (include_adapters=false))]
fn broker_manifests(py: Python<'_>, include_adapters: bool) -> PyResult<String> {
    let items = py
        .detach(|| crate::broker_registry::manifests(include_adapters))
        .map_err(to_py)?;
    Ok(serde_json::Value::Array(items).to_string())
}

#[pyfunction]
fn algorithm_context(
    py: Python<'_>,
    broker: &str,
    market: &str,
    codes: Vec<String>,
) -> PyResult<(Option<String>, Vec<String>)> {
    py.detach(|| crate::broker_registry::algorithm_context(broker, market, codes))
        .map_err(to_py)
}

// Python SDK 需要由解释器启动。两种宿主执行相同的 Rust 验证入口。
#[pyfunction]
fn run_validation_worker(py: Python<'_>) -> PyResult<()> {
    Ok(py.detach(axile_core::runtime::broker::run_validation_worker)?)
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
                axile_core::runtime::validate_connection(&broker_type, config, tx)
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
                .map_err(|_| PyRuntimeError::new_err("连接验证线程意外终止"))?
                .map_err(to_py)?;
            Ok::<_, PyErr>(state)
        })
    })?;
    json_to_py(py, &state)
}

fn quote_map(response: super::broker::Response) -> HashMap<String, PriceData> {
    response
        .quotes
        .into_iter()
        .map(|q| (q.row.0.clone(), PriceData::from(q)))
        .collect()
}

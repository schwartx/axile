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
    notification_hash: String,
    default_notification: String,
    notify_timeout: bool,
    algorithm: Py<PyAny>,
    portfolio: Py<PyAny>,
    custom_quotes: Py<PyAny>,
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

fn forms(default_notification: String, custom_quotes: Py<PyAny>) -> Forms {
    Forms {
        custom_quotes: Box::new(move |code, symbols| {
            Python::attach(|py| {
                let rows = custom_quotes.call1(py, (code, symbols))?;
                codec::payload(rows.bind(py))
            })
            .map_err(from_py)
        }),
        draft,
        validate: validate_trading_plugins,
        notification: validate_notification,
        default_notification,
    }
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
        let algorithm = Arc::new(settings.algorithm);
        let portfolio = settings.portfolio;
        let startup = Startup {
            database,
            account_id,
            token,
            socket,
            diagnostic,
            notification_hash: settings.notification_hash,
            notify_timeout: settings.notify_timeout,
            clock: clock.0.clone(),
            strategy: Strategy {
                algorithms: Box::new(move || execution::python::session(algorithm.clone())),
                portfolio: Box::new(move |account, code, key, settings| {
                    Python::attach(|py| {
                        let view = strategy_view(account, py)?;
                        let result =
                            portfolio.call1(py, (view, code, key, json_to_py(py, settings)?))?;
                        codec::payload(result.bind(py))
                    })
                    .map_err(from_py)
                }),
                forms: Some(forms(settings.default_notification, settings.custom_quotes)),
            },
        };
        let running = py
            .detach(move || {
                let _entered = pyo3_async_runtimes::tokio::get_runtime().enter();
                Account::start(startup)
            })
            .map_err(to_py)?;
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
        result
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?
            .map_err(to_py)?;
        Ok(())
    }
}

#[pymethods]
impl StrategyAccount {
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
    #[getter]
    fn broker_type(&self) -> PyResult<String> {
        Ok(self.owner()?.plugin.id().to_owned())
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
            .map(|(key, q)| (key, PriceData(q)))
            .collect())
    }
    fn reference_quote(&self, py: Python<'_>, symbol: &str) -> PyResult<PriceData> {
        let a = self.owner()?;
        let b = a.broker().map_err(to_py)?;
        py.detach(|| b.reference_quote(symbol))
            .map(PriceData)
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

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder
        .worker_threads(2)
        .enable_all()
        .thread_name("axile-account");
    pyo3_async_runtimes::tokio::init(builder);
    m.add_function(wrap_pyfunction!(broker_manifests, m)?)?;
    m.add_function(wrap_pyfunction!(native_account_config, m)?)?;
    m.add_function(wrap_pyfunction!(ctp_market_config, m)?)?;
    m.add_function(wrap_pyfunction!(validate_connection, m)?)?;
    m.add_function(wrap_pyfunction!(run_validation_worker, m)?)?;
    m.add_function(wrap_pyfunction!(connection_checks, m)?)?;
    m.add_function(wrap_pyfunction!(public_quotes, m)?)?;
    m.add_function(wrap_pyfunction!(prepare_account, m)?)?;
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
    m.add_class::<codec::AlgorithmResult>()?;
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
    m.add(
        "DEGRADED_SOURCES",
        pyo3::types::PyTuple::new(
            m.py(),
            axile_accounting::assets::DEGRADED_SOURCES.iter().copied(),
        )?,
    )?;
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
fn ctp_market_config(py: Python<'_>, config: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    let value =
        crate::broker_registry::ctp_market_config(&codec::payload(config)?).map_err(to_py)?;
    json_to_py(py, &value)
}

#[pyfunction]
fn native_account_config(
    py: Python<'_>,
    id: &str,
    config: &Bound<'_, PyAny>,
    market: Option<&str>,
) -> PyResult<Py<PyAny>> {
    let config = codec::payload(config)?;
    let value = crate::broker_registry::validate_config(id, market, &config).map_err(to_py)?;
    json_to_py(py, &value.unwrap_or_default())
}

#[pyfunction]
fn broker_manifests() -> PyResult<String> {
    crate::broker_registry::manifests().map_err(to_py)
}

#[pyfunction]
fn connection_checks(settlement_queries: bool) -> Vec<(&'static str, &'static str)> {
    axile_core::runtime::connection_checks(settlement_queries).to_vec()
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

fn public_data(
    py: Python<'_>,
    id: &str,
    config: &Bound<'_, PyAny>,
    op: &str,
    args: &Bound<'_, PyAny>,
) -> PyResult<super::broker::Response> {
    let config = codec::payload(config)?;
    let args = codec::payload(args)?;
    Ok(py
        .detach(|| {
            let _entered = pyo3_async_runtimes::tokio::get_runtime().enter();
            let plugin = crate::broker_registry::resolve(id)?;
            super::broker::public::read(&plugin, &config, op, &args)
        })
        .map_err(to_py)?)
}
#[pyfunction]
fn public_quotes(
    py: Python<'_>,
    id: &str,
    config: &Bound<'_, PyAny>,
    op: &str,
    args: &Bound<'_, PyAny>,
) -> PyResult<HashMap<String, PriceData>> {
    Ok(quote_map(public_data(py, id, config, op, args)?))
}

fn quote_map(response: super::broker::Response) -> HashMap<String, PriceData> {
    response
        .quotes
        .into_iter()
        .map(|q| (q.row.0.clone(), PriceData(q)))
        .collect()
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
fn prepare_account(py: Python<'_>) -> PyResult<Vec<u8>> {
    Ok(py
        .detach(|| -> Result<_> {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            let _entered = pyo3_async_runtimes::tokio::get_runtime().enter();
            let reply = super::service::query_plugin(Some(draft), None, line.as_bytes());
            super::broker::public::close();
            reply
        })
        .map_err(to_py)?)
}

pub(super) fn validate_trading_plugins(
    current: &serde_json::Value,
    fields: &serde_json::Value,
) -> Result<serde_json::Value> {
    Ok(Python::attach(|py| {
        codec::payload(&py.import("axile.shared.account_config")?.call_method1(
            "validate_trading_plugins",
            (json_to_py(py, current)?, json_to_py(py, fields)?),
        )?)
    })
    .map_err(from_py)?)
}

pub(super) fn validate_notification(text: &str) -> Result<()> {
    Python::attach(|py| -> PyResult<()> {
        py.import("axile.shared.notification_function")?
            .call_method1("validate_notification_function", (text,))?;
        Ok(())
    })
    .map_err(from_py)?;
    Ok(())
}

pub(super) fn draft(request: &serde_json::Value, standalone: bool) -> Result<Vec<u8>> {
    Ok(Python::attach(|py| -> PyResult<Vec<u8>> {
        py.import("axile.account.queries")?
            .call_method1("query", (json_to_py(py, request)?, standalone))?
            .extract()
    })
    .map_err(from_py)?)
}

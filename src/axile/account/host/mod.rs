//! 账户进程的插件边界。SDK 和算法共享原生账本、额度和时钟，回调只持有账户弱引用。
mod algorithm;
mod broker;
mod catalog;
mod clock;
mod errors;
mod ledger;
mod risk;

pub(crate) use crate::accounting::Replay;
use crate::runtime::{Account, Result, Startup};
pub(crate) use algorithm::Algorithm;
pub(crate) use broker::Broker;
use clock::AccountClock;
pub(crate) use ledger::Ledger;
use pyo3::{
    create_exception,
    exceptions::{PyConnectionError, PyRuntimeError},
    prelude::*,
};
pub(crate) use risk::Risk;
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
            Account::start(startup, broker)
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
struct Services(Weak<Account>);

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

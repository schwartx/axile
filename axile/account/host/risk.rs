//! 账户独占额度状态。交易、柜台核对、人工操作和后台批次共享累计桶，各自确认审计水位。
use super::{Account, AccountClock, Ledger};
use crate::{
    accounting::PyRisk,
    runtime::{id, quota::QuotaStream, Control, Error, Result},
};
use axile_storage::account::{parse_override, resolve, EffectiveAccountControlPolicy};
use pyo3::{exceptions::PyConnectionError, prelude::*};
use std::{
    cell::RefCell,
    sync::{Arc, Mutex, Weak},
};

type Session = Arc<Py<Guard>>;
thread_local! {
    static SCOPED:RefCell<Option<(Session,String)>>=const{RefCell::new(None)};
}

#[pyclass(frozen)]
struct Guard {
    #[pyo3(get)]
    account_id: i64,
    #[pyo3(get)]
    execution_id: String,
    #[pyo3(get)]
    instance_id: String,
    #[pyo3(get)]
    context_kind: &'static str,
    #[pyo3(get)]
    source: String,
    #[pyo3(get)]
    broker_type: String,
    #[pyo3(get)]
    started_at_ms: i64,
    #[pyo3(get)]
    storage_path: String,
    #[pyo3(get)]
    wait_clock: Py<AccountClock>,
    #[pyo3(get)]
    policy: Py<EffectiveAccountControlPolicy>,
    #[pyo3(get)]
    risk: Py<PyRisk>,
    stream: QuotaStream,
    book: Ledger,
    control: Option<Arc<Control>>,
    catalog_check: Option<Py<PyAny>>,
}

#[pymethods]
impl Guard {
    #[pyo3(signature=(operation,call,*,symbol=None,metadata=None))]
    fn dispatch<'py>(
        slf: &Bound<'py, Self>,
        operation: &str,
        call: &Bound<'py, PyAny>,
        symbol: Option<&str>,
        metadata: Option<&Bound<'py, pyo3::types::PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        crate::accounting::dispatch_request(slf.as_any(), operation, call, symbol, None, metadata)
    }
    #[getter]
    fn operation_source(&self) -> String {
        SCOPED.with_borrow(|scope| {
            scope
                .as_ref()
                .filter(|(g, _)| g.get().instance_id == self.instance_id)
                .map_or_else(|| self.source.clone(), |(_, source)| source.clone())
        })
    }
    fn _now_ms(&self) -> i64 {
        self.wait_clock.get().0.ms()
    }
    fn counter_mirror(&self, py: Python<'_>, payload: Vec<u8>) -> PyResult<()> {
        Ok(py.detach(|| self.stream.confirm(payload))?)
    }
    #[getter]
    fn termination_checkpoint(slf: &Bound<'_, Self>) -> PyResult<Option<Py<PyAny>>> {
        if slf.get().control.is_some() || slf.get().catalog_check.is_some() {
            Ok(Some(slf.getattr("checkpoint")?.unbind()))
        } else {
            Ok(None)
        }
    }
    #[pyo3(signature=(_symbol=None))]
    fn checkpoint(&self, py: Python<'_>, _symbol: Option<&str>) -> PyResult<()> {
        if let Some(check) = &self.catalog_check {
            check.call0(py)?;
        }
        if let Some(control) = &self.control {
            self.book
                .read(|book| control.checkpoint(book.interruption()))?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct State {
    primary: Option<Session>,
    last: Option<Vec<u8>>,
    background: Option<Session>,
    due: f64,
    users: usize,
}

pub(crate) struct Risk {
    pub native: Py<PyRisk>,
    state: Mutex<State>,
    opening: Mutex<()>,
}

impl Risk {
    pub fn new() -> Result<Self> {
        Ok(Self {
            native: Python::attach(|py| Py::new(py, PyRisk::default()))?,
            state: Mutex::default(),
            opening: Mutex::default(),
        })
    }

    pub fn interrupt(&self) -> Result<()> {
        Python::attach(|py| {
            let mut native = self.native.borrow_mut(py);
            native.interrupt();
            native.wake(py)
        })?;
        Ok(())
    }

    fn create(
        &self,
        account: &Account,
        run: &str,
        operation: Option<&str>,
        control: Option<&Arc<Control>>,
        catalog_check: Option<Py<PyAny>>,
    ) -> Result<Session> {
        let config = account.config.lock().unwrap();
        let overrides = parse_override(config["account_control_override"].clone())
            .map_err(|e| Error::invalid(e.to_string()))?;
        let policy = resolve(
            config["account_control_preset"]
                .as_str()
                .unwrap_or_default()
                .into(),
            overrides.as_ref(),
        )
        .map_err(|e| Error::invalid(e.to_string()))?;
        drop(config);
        let active = self
            .state
            .lock()
            .unwrap()
            .primary
            .as_ref()
            .map(|g| g.get().instance_id.clone());
        let ms = account.clock.ms();
        let source = operation.unwrap_or("algorithm");
        let key = id();
        let (guard, message) = Python::attach(|py| -> PyResult<_> {
            let native = self.native.bind(py);
            PyRisk::open_control(
                native,
                key.clone(),
                (
                    Some(account.account_id as u128),
                    account.broker_type.clone(),
                ),
                source.into(),
                policy.flow_input(),
                ms,
                Some(account.path.clone()),
                active,
            )?;
            let session = Bound::new(
                py,
                Guard {
                    account_id: account.account_id,
                    execution_id: run.to_owned(),
                    instance_id: key.clone(),
                    source: source.into(),
                    broker_type: account.broker_type.clone(),
                    context_kind: if operation.is_some() {
                        "account_operation"
                    } else {
                        "execution"
                    },
                    started_at_ms: ms,
                    storage_path: account.path.clone(),
                    wait_clock: Py::new(py, AccountClock(account.clock.clone()))?,
                    policy: Py::new(py, policy)?,
                    risk: self.native.clone_ref(py),
                    stream: account.quota.clone(),
                    book: account.ledger.clone(),
                    control: control.cloned(),
                    catalog_check,
                },
            )?;
            let message = native.borrow().open_message(session.as_any())?;
            Ok((Arc::new(session.unbind()), message))
        })?;
        if let Err(e) = account.quota.confirm(message) {
            Python::attach(|py| self.native.borrow_mut(py).close_control(&key));
            account.stop(false);
            return Err(e);
        }
        Ok(guard)
    }

    pub fn open(
        &self,
        account: &Account,
        run: &str,
        operation: Option<&str>,
        control: Option<&Arc<Control>>,
    ) -> Result<()> {
        let _init = self.opening.lock().unwrap();
        if self.state.lock().unwrap().primary.is_some() {
            return Err(Error::busy("上一额度会话尚未提交"));
        }
        let guard = self.create(account, run, operation, control, None)?;
        let mut state = self.state.lock().unwrap();
        state.primary = Some(guard);
        state.last = None;
        Ok(())
    }

    pub fn executing(&self, key: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .primary
            .as_ref()
            .is_some_and(|g| g.get().execution_id == key)
    }

    pub fn primary(&self, py: Python<'_>) -> Option<Py<PyAny>> {
        let guard = SCOPED
            .with_borrow(|scope| scope.as_ref().map(|(guard, _)| guard.clone()))
            .or_else(|| self.state.lock().unwrap().primary.clone());
        guard.map(|g| g.clone_ref(py).into_any())
    }

    fn flush(&self, account: &Account, guard: &Session, close: bool) -> Result<()> {
        let (commit, warning) = Python::attach(|py| {
            PyRisk::flush_control(
                self.native.try_borrow(py)?,
                guard.bind(py).as_any(),
                account.clock.ms(),
                &account.clock.now(),
                close,
            )
        })?;
        if let Some(warning) = warning {
            eprintln!("额度已保存，预警等待重试 {warning}");
        }
        if let Some(commit) = commit {
            if let Err(e) = account.quota.confirm(commit) {
                eprintln!("额度提交回执未确认 {e}");
            }
        }
        Ok(())
    }

    fn frame(&self, guard: &Session, display: bool, committed: Option<bool>) -> Result<Vec<u8>> {
        Python::attach(|py| {
            Ok(self
                .native
                .borrow_mut(py)
                .control_snapshot(
                    guard.bind(py).as_any(),
                    guard.get()._now_ms(),
                    display,
                    committed,
                )?
                .as_bytes()
                .to_vec())
        })
    }

    pub fn snapshot(&self, _account: &Account, display: bool) -> Result<Option<Vec<u8>>> {
        let guard = {
            let state = self.state.lock().unwrap();
            let Some(guard) = &state.primary else {
                return Ok(state.last.clone());
            };
            guard.clone()
        };
        Ok(Some(self.frame(&guard, display, None)?))
    }

    fn release(&self, account: &Account, guard: Session, primary: bool) -> Result<()> {
        let result = self.flush(account, &guard, true);
        if primary {
            let final_frame = self.frame(&guard, true, Some(result.is_ok())).ok();
            let mut state = self.state.lock().unwrap();
            state.primary = None;
            state.last = final_frame;
        }
        Python::attach(|py| {
            self.native
                .borrow_mut(py)
                .close_control(&guard.get().instance_id)
        });
        result
    }

    pub fn finish(&self, account: &Account) -> Result<()> {
        let guard = self.state.lock().unwrap().primary.clone();
        if let Some(guard) = guard {
            self.release(account, guard, true)?;
        }
        Ok(())
    }

    pub fn scoped<T>(
        &self,
        account: &Account,
        source: &str,
        call: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let existing = self.state.lock().unwrap().primary.clone();
        let borrowed = existing.is_some();
        let guard = match existing {
            Some(guard) => guard,
            None => {
                let _init = self.opening.lock().unwrap();
                self.create(
                    account,
                    &format!("orders-{}", id()),
                    Some(source),
                    None,
                    None,
                )?
            }
        };
        let previous = SCOPED.replace(Some((guard.clone(), source.into())));
        let result = call();
        SCOPED.set(previous);
        if borrowed {
            self.flush(account, &guard, false)?;
        } else {
            self.release(account, guard, false)?;
        }
        result
    }

    pub(super) fn lease(&self, account: &Arc<Account>, check: Option<Py<PyAny>>) -> Result<Lease> {
        let _init = self.opening.lock().unwrap();
        let catalog = check.is_some();
        let guard = if catalog {
            self.create(
                account,
                &format!("catalog-{}", id()),
                Some("instrument_catalog"),
                None,
                check,
            )?
        } else {
            let current = self.state.lock().unwrap().background.clone();
            let guard = match current {
                Some(g) => g,
                None => self.create(account, &id(), Some("resident"), None, None)?,
            };
            let mut state = self.state.lock().unwrap();
            if state.background.is_none() {
                state.background = Some(guard.clone());
                state.due = account.clock.monotonic() + 30.;
            }
            state.users += 1;
            guard
        };
        Ok(Lease {
            account: Arc::downgrade(account),
            guard,
            catalog,
        })
    }

    pub fn maintain(&self, account: &Account) -> Result<Option<f64>> {
        let _init = self.opening.lock().unwrap();
        let guard = {
            let mut state = self.state.lock().unwrap();
            if state.background.is_none() || state.users != 0 {
                return Ok(None);
            }
            if state.due > account.clock.monotonic() {
                return Ok(Some(state.due));
            }
            state.background.take().unwrap()
        };
        self.release(account, guard, false)?;
        Ok(None)
    }

    pub fn close(&self, account: &Account) -> Result<()> {
        self.interrupt()?;
        let result = self.finish(account);
        let guard = self.state.lock().unwrap().background.take();
        if let Some(guard) = guard {
            self.release(account, guard, false)?;
        }
        result
    }
}

#[pyclass(frozen)]
pub(super) struct Lease {
    account: Weak<Account>,
    guard: Session,
    catalog: bool,
}

#[pymethods]
impl Lease {
    fn __enter__(&self, py: Python<'_>) -> Py<PyAny> {
        if self.catalog {
            SCOPED.set(Some((self.guard.clone(), "instrument_catalog".into())));
        }
        self.guard.clone_ref(py).into_any()
    }

    fn __exit__(
        &self,
        py: Python<'_>,
        _kind: &Bound<'_, PyAny>,
        _error: &Bound<'_, PyAny>,
        _tb: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let account = self
            .account
            .upgrade()
            .ok_or_else(|| PyConnectionError::new_err("账户已关闭"))?;
        if self.catalog {
            SCOPED.set(None);
            py.detach(|| account.risk.release(&account, self.guard.clone(), false))?;
        } else {
            let mut state = account.risk.state.lock().unwrap();
            state.users -= 1;
            if state.users == 0 {
                account.wake();
            }
        }
        Ok(())
    }
}

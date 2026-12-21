//! 主会话、人工操作与后台查询共用账户计数器。
use super::counters::{Counters,Identity,Shared};
use crate::runtime::ledger::Ledger;
use crate::runtime::{Account,clock::Clock,id, quota::QuotaStream, Control, Error, Result};
use axile_storage::account::{parse_override, resolve, EffectiveAccountControlPolicy};
use std::{cell::RefCell,sync::{Arc,Mutex}};
pub(crate) type Session = Arc<Guard>;
thread_local! {
    static SCOPED:RefCell<Option<(Session,String)>>=const{RefCell::new(None)};
}
pub(crate) struct Guard {
    pub identity:Arc<Identity>,
    pub storage_path:String,
    pub clock:Arc<Clock>,
    pub policy:EffectiveAccountControlPolicy,
    pub risk:Shared,
    pub stream:QuotaStream,
    pub book:Ledger,
    pub control:Option<Arc<Control>>,
}
impl Guard {
    pub fn operation_source(&self)->String{
        SCOPED.with_borrow(|scope| scope.as_ref()
            .filter(|(g,_)|g.identity.instance_id==self.identity.instance_id)
            .map_or_else(||self.identity.source.clone(),|(_,source)|source.clone()))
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

#[derive(Default)]
pub(crate) struct Risk {
    pub native: Shared,
    state: Mutex<State>,
    opening: Mutex<()>,
}

impl Risk {
    pub fn interrupt(&self)->Result<()>{
        let mut native=self.native.lock().unwrap();
        native.0.interrupt();
        native.wake();
        Ok(())
    }
    fn create(
        &self,
        account: &Account,
        run: &str,
        operation: Option<&str>,
        control: Option<&Arc<Control>>,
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
            .map(|g| g.identity.instance_id.clone());
        let ms = account.clock.ms();
        let source = operation.unwrap_or("algorithm");
        let key = id();
        let identity=Identity{account_id:Some(account.account_id as u128),execution_id:Some(run.into()),instance_id:key.clone(),source:source.into(),broker_type:account.broker_type.clone(),context_kind:if operation.is_some(){"account_operation"}else{"execution"}.into(),started_at_ms:ms};
        Counters::open_control(&self.native,key.clone(),(identity.account_id,identity.broker_type.clone()),source.into(),policy.engine_policy(),ms,Some(account.path.clone()),active)?;
        let message=self.native.lock().unwrap().open_message(&identity)?;
        let guard=Arc::new(Guard{identity:Arc::new(identity),storage_path:account.path.clone(),clock:account.clock.clone(),policy,risk:self.native.clone(),stream:account.quota.clone(),book:account.ledger.clone(),control:control.cloned()});
        if let Err(e) = account.quota.confirm(message) {
            self.native.lock().unwrap().close_control(&key);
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
        let guard = self.create(account, run, operation, control)?;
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
            .is_some_and(|g| g.identity.execution_id.as_deref() == Some(key))
    }

    pub fn primary(&self)->Option<Session>{
        SCOPED.with_borrow(|scope|scope.as_ref().map(|(guard,_)|guard.clone())).or_else(||self.state.lock().unwrap().primary.clone())
    }
    fn flush(&self, account:&Account,guard:&Session,close:bool)->Result<()>{
        let (commit,warning)=Counters::flush_control(&self.native,&guard.storage_path,&guard.identity,account.clock.ms(),&account.clock.now(),close)?;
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

    fn frame(&self,guard:&Session,display:bool,committed:Option<bool>)->Result<Vec<u8>>{
        self.native.lock().unwrap().control_snapshot(&guard.policy,&guard.identity,guard.clock.ms(),display,committed)
    }
    pub fn snapshot(&self, display: bool) -> Result<Option<Vec<u8>>> {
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
        self.native.lock().unwrap().close_control(&guard.identity.instance_id);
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

    pub fn lease(&self,account:&Account,catalog:bool)->Result<Session> {
        let _init = self.opening.lock().unwrap();
        let guard = if catalog {
            self.create(
                account,
                &format!("catalog-{}", id()),
                Some("instrument_catalog"),
                None,
            )?
        } else {
            let current = self.state.lock().unwrap().background.clone();
            let guard = match current {
                Some(g) => g,
                None => self.create(account, &id(), Some("resident"), None)?,
            };
            let mut state = self.state.lock().unwrap();
            if state.background.is_none() {
                state.background = Some(guard.clone());
                state.due = account.clock.monotonic() + 30.;
            }
            state.users += 1;
            guard
        };
        Ok(guard)
    }
    pub fn release_lease(&self,account:&Account,guard:Session,catalog:bool)->Result<()>{
        if catalog{return self.release(account,guard,false);}
        let mut state=self.state.lock().unwrap();
        state.users-=1;
        if state.users==0{account.wake();}
        Ok(())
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


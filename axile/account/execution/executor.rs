//! 单轮执行只借用常驻账本与风控，交易接口调用期间不占用它们。
use super::Ledger;
use crate::runtime::quota::{
    counters::{Permit, Shared},
    session::Session,
};
use axile_accounting::engine::{self, Driver};
use axile_accounting::resident::LedgerResult;
use std::sync::Mutex;

pub struct Executor {
    driver: Mutex<Driver>,
    pub(in crate::runtime) owner: u64,
    pub ledger: Ledger,
    pub(in crate::runtime) quotes: crate::runtime::quotes::Quotes,
    pub(crate) risk: Shared,
}

impl Executor {
    pub(in crate::runtime) fn trace_leg(&self, leg: u64) -> u64 {
        if leg == 0 {
            self.owner
        } else {
            leg
        }
    }

    pub fn driver(&self) -> std::sync::MutexGuard<'_, Driver> {
        self.driver.lock().unwrap()
    }

    pub(in crate::runtime) fn authorize_request(
        &self,
        cmd: &engine::Command,
        id: &str,
        op: &str,
        symbol: Option<&str>,
        ticket: Option<u64>,
        order: Option<&str>,
    ) -> LedgerResult<Permit> {
        self.driver().authorize_request(
            cmd,
            id,
            axile_storage::is_cleanup_operation(op),
            symbol,
            ticket,
            order,
        )
    }

    pub(super) fn authorize(
        &self,
        run: &str,
        cmd: &engine::Command,
        now: f64,
        wall: i64,
        valuable: Option<bool>,
    ) -> Result<bool, engine::Failure> {
        self.driver().authorize_command(
            &self.ledger.lock(),
            &self.risk.lock().unwrap().flow,
            run,
            cmd,
            now,
            wall,
            valuable,
        )
    }

    pub(super) fn start(
        account: &crate::runtime::Account,
        quotes: crate::runtime::quotes::Quotes,
        session: &Session,
        run: &str,
        deadline: Option<f64>,
        input: impl Into<engine::ExecutionMode>,
    ) -> LedgerResult<Self> {
        let limit = account.plugin.manifest["max_parallel_symbols"]
            .as_u64()
            .map(|n| n as usize);
        let n = (std::thread::available_parallelism().map_or(1, usize::from) * 4).clamp(8, 32);
        let ledger = account.ledger.clone();
        let risk = session.risk.clone();
        let driver = Driver::start_engine(
            &mut ledger.lock(),
            &risk.lock().unwrap().flow,
            run,
            deadline,
            account.plugin.manifest["check_orders"] == true,
            limit.map_or(n, |v| v.min(n)),
            input,
            session.identity.instance_id.clone(),
        )?;
        Ok(Self {
            owner: driver.owner(),
            driver: Mutex::new(driver),
            quotes,
            ledger,
            risk,
        })
    }
}

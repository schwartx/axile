//! 引擎按额度安排渠道调用。移交命令不扣额，原请求在渠道领取时再次评估。
use super::*;
use crate::control::{Admission, ControlSession};

#[axile_trace::trace_impl(MAP_5)]
impl Driver {
    pub fn operation_key(
        &self,
        id: &str,
        ticket: u64,
        order: Option<&str>,
    ) -> LedgerResult<crate::control::Ticket> {
        let (key, expected, _) = self
            .dispatching
            .get(&ticket)
            .ok_or_else(|| invalid("命令已失效"))?;
        if self.control != id || expected.as_deref() != order || self.stop.is_some() {
            return Err(invalid("执行已中断或流控身份不匹配"));
        }
        Ok(*key)
    }
    pub fn discard_operation(&mut self, risk: &mut Risk, ticket: u64, wall: i64) -> Option<u64> {
        let (key, _, _) = self.dispatching.remove(&ticket)?;
        risk.quota.release(key, wall)
    }
    pub fn release_queued(&mut self, risk: &mut Risk) {
        for (key, _) in std::mem::take(&mut self.quota_waits) {
            risk.quota.release(key, 0);
        }
        for (_, (key, _, _)) in self.dispatching.drain() {
            risk.quota.release(key, 0);
        }
    }
    #[record(crate::engine::trace)]
    pub fn authorize_command(
        &self,
        book: &Resident,
        risk: &Risk,
        run: &str,
        cmd: &Command,
        now: f64,
        wall: i64,
        valuable: Option<bool>,
    ) -> Result<bool, Failure> {
        if cmd.requires_valuation() && valuable != Some(true) {
            return Err(Failure::blocked(
                "COMMON.OPTION.NO_VALUE",
                "期权无内在价值，已跳过行权",
            ));
        }
        let cancel = if let Action::Cancel(key, _) = &cmd.action {
            Some(key)
        } else {
            None
        };
        self.final_check(book, risk, run, cmd.leg, cmd.ticket, now, wall, cancel)
    }

    pub fn final_check(
        &self,
        book: &Resident,
        risk: &Risk,
        run: &str,
        leg: u64,
        ticket: u64,
        now: f64,
        wall: i64,
        cancel: Option<&Key>,
    ) -> Result<bool, Failure> {
        self.require_owner(book, run)?;
        let mut wait = None;
        if cancel.is_some() {
            let id = &self.control;
            let (_, _, replace) = self
                .dispatching
                .get(&ticket)
                .ok_or_else(|| invalid("发送请求已失效"))?;
            let session = risk
                .controls
                .get(id)
                .ok_or_else(|| invalid("流控会话已结束"))?;
            if let Some(k) = cancel.filter(|_| *replace) {
                wait = Self::place_wait(risk, session, &k.0, &session.window(wall)?);
            }
        }
        self.check_command(book, run, leg, ticket, now, cancel, wait)
    }
    fn place_wait(
        risk: &Risk,
        session: &ControlSession,
        symbol: &str,
        w: &crate::control::Window,
    ) -> Option<f64> {
        risk.quota
            .evaluate(session, "place_order", Some(symbol), w)
            .map(|h| {
                if h.2 .3 {
                    f64::INFINITY
                } else {
                    h.2 .4 as f64 / 1000.
                }
            })
    }
    pub fn request_budget(
        &self,
        cmd: &Command,
        id: &str,
        op: &str,
        symbol: Option<&str>,
        deadlines: Vec<f64>,
    ) -> LedgerResult<(Option<f64>, bool)> {
        let mut limit = deadlines.into_iter().reduce(f64::min);
        let run = &self.run;
        let driver = self;
        if driver.control != id {
            return Err(invalid("流控请求不属于当前执行"));
        }
        let cleanup = if let Action::Cleanup(action, _) = &cmd.action {
            let expected = match action {
                Cleanup::Query(s) => s,
                Cleanup::Cancel(k) | Cleanup::Reconcile(k) => &k.0,
            };
            if !(op.starts_with("query_") || matches!(op, "cancel_order" | "cancel_order_ctp"))
                || symbol.is_some_and(|s| s.rsplit('.').next() != expected.rsplit('.').next())
            {
                return Err(invalid("清理只允许本品种撤单和查询"));
            }
            true
        } else {
            false
        };
        if driver.stop.is_some() && !cleanup {
            return Err(invalid("执行已中断"));
        }
        if let Some(until) = self.command_deadline(run, cmd)? {
            limit = Some(limit.map_or(until, |t| t.min(until)));
        }
        Ok((limit, cleanup))
    }
    fn command_deadline(&self, run: &str, cmd: &Command) -> LedgerResult<Option<f64>> {
        if let Action::Cleanup(_, until) = &cmd.action {
            return Ok(Some(*until));
        }
        if matches!(&cmd.action, Action::Stop(..)) {
            return Ok(None);
        }
        self.require(run)?;
        let driver = self;
        let mut until = driver.deadline.unwrap_or(f64::INFINITY);
        if cmd.leg != 0 {
            if let Some(op) = driver.job(cmd.leg)?.leg.operations.front() {
                until = until.min(op.deadline);
            }
        }
        Ok(until.is_finite().then_some(until))
    }
    fn eligible(
        &self,
        book: &Resident,
        risk: &Risk,
        run: &str,
        cmd: &Command,
        now: f64,
        usage: &ControlSession,
        window: &crate::control::Window,
    ) -> Result<bool, Failure> {
        match &cmd.action {
            Action::QueryOrders | Action::Trades(_) | Action::Reconcile(_) => {
                if self.stop.is_some() {
                    return Ok(false);
                }
                if let Some(deadline) = self.command_deadline(run, cmd)? {
                    Self::budget(deadline, now)?;
                }
                Ok(match &cmd.action {
                    Action::Trades(key) => book
                        .session
                        .get(key)
                        .is_some_and(|o| o.gap() == Some(Gap::Trades)),
                    Action::Reconcile(key) => book
                        .session
                        .get(key)
                        .is_none_or(|o| !o.terminal() || o.gap() == Some(Gap::Report)),
                    _ => true,
                })
            }
            Action::Cancel(key, replace) => {
                let wait = if *replace {
                    Self::place_wait(risk, usage, &key.0, window)
                } else {
                    None
                };
                self.check_command(book, run, cmd.leg, cmd.ticket, now, Some(key), wait)
            }
            Action::Submit(_) => {
                self.check_command(book, run, cmd.leg, cmd.ticket, now, None, None)?;
                book.check_reservation(&cmd.symbol, cmd.ticket)?;
                Ok(true)
            }
            _ => unreachable!(),
        }
    }
    #[record(crate::engine::trace)]
    pub fn advance(
        &mut self,
        book: &mut Resident,
        risk: &mut Risk,
        run: &str,
        now: f64,
        wall: i64,
    ) -> LedgerResult<Batch> {
        self.require_owner(book, run)?;
        let mut batch = self.step(book, now)?;
        let id = self.control.clone();
        let usage = risk
            .controls
            .get(&id)
            .ok_or_else(|| invalid("流控会话已结束"))?;
        for cmd in std::mem::take(&mut batch.commands) {
            let (op, symbol) = match &cmd.action {
                Action::Submit(_) => ("place_order", Some(cmd.symbol.clone())),
                Action::Cancel(key, _) => ("cancel_order", Some(key.0.clone())),
                Action::QueryOrders => ("query_order", None),
                Action::Reconcile(key) => ("query_order", Some(key.0.clone())),
                Action::Trades(key) => ("query_trades", Some(key.0.clone())),
                _ => {
                    batch.commands.push(cmd);
                    continue;
                }
            };
            let key = risk.quota.request(usage, op.into(), symbol, wall);
            self.quota_waits.insert(key, cmd);
        }
        if self.quota_waits.is_empty() {
            return Ok(batch);
        }
        let keys: Vec<_> = self.quota_waits.keys().copied().collect();
        let window = usage.window(wall)?;
        // 优先级相同则按入队序号。只有可以立即执行的操作才分配渠道线程。
        for key in keys {
            let cmd = self.quota_waits.remove(&key).unwrap();
            let check = self.eligible(book, risk, run, &cmd, now, &risk.controls[&id], &window);
            let failure = if matches!(&check, Ok(true)) {
                let usage = risk.controls.get_mut(&id).unwrap();
                let source = usage.source.clone();
                match risk.quota.poll(usage, key, &window, &source, true)? {
                    Admission::Wait(wait) => {
                        if let Some(ms) = wait {
                            batch.by(now + ms as f64 / 1000.)
                        }
                        if let Some(until) = self.command_deadline(run, &cmd)? {
                            batch.by(until)
                        }
                        self.quota_waits.insert(key, cmd);
                        continue;
                    }
                    Admission::Ready => {
                        let (order, replace) = match &cmd.action {
                            Action::Cancel(k, replace) => (Some(k.1.clone()), *replace),
                            Action::Trades(k) | Action::Reconcile(k) => (Some(k.1.clone()), false),
                            _ => (None, false),
                        };
                        self.dispatching.insert(cmd.ticket, (key, order, replace));
                        batch.commands.push(cmd);
                        continue;
                    }
                    Admission::Done(receipt) => {
                        let order = match &cmd.action {
                            Action::Cancel(k, _) | Action::Trades(k) | Action::Reconcile(k) => {
                                Some(k.1.clone())
                            }
                            _ => None,
                        };
                        let hit = receipt.3.as_ref().unwrap();
                        let message = format!("账户流控阻断 {}.{}", hit.1, hit.2 .0);
                        usage.record(receipt, &source, order, None);
                        Some(Failure::blocked("COMMON.ACCOUNT_CONTROL.BLOCKED", message))
                    }
                }
            } else {
                risk.quota.release(key, wall);
                check.err()
            };
            self.respond(
                book,
                risk,
                run,
                &cmd,
                Reply {
                    failure,
                    ..Default::default()
                },
                now,
            )?;
            batch.by(now);
        }
        Ok(batch)
    }
}

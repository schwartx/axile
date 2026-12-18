//! 引擎按额度安排渠道调用。移交命令不扣额，原请求在渠道领取时再次评估。
use super::*;
use crate::control::{Admission, ControlSession};

impl Driver {
    fn command_deadline(&self, cmd: &Command) -> LedgerResult<Option<f64>> {
        if let Action::Cleanup(_, until) = &cmd.action {
            return Ok(Some(*until));
        }
        if matches!(&cmd.action, Action::Stop(..)) {
            return Ok(None);
        }
        let mut until = self.deadline.unwrap_or(f64::INFINITY);
        if cmd.leg != 0 {
            if let Some(op) = self.job(cmd.leg)?.leg.operations.front() {
                until = until.min(op.deadline);
            }
        }
        Ok(until.is_finite().then_some(until))
    }
}

impl Command {
    fn dispatch_order(&self) -> (Option<&String>, bool) {
        match &self.action {
            Action::Cancel(k, replace) => (Some(&k.1), *replace),
            Action::Trades(k) | Action::Reconcile(k) => (Some(&k.1), false),
            _ => (None, false),
        }
    }
}

#[axile_trace::trace_impl(MAP_5)]
impl Resident {
    pub fn operation_key(
        &self,
        id: &str,
        ticket: u64,
        order: Option<&str>,
    ) -> LedgerResult<crate::control::Ticket> {
        let d = self
            .session
            .execution
            .driver
            .as_ref()
            .ok_or_else(|| invalid("执行已结束"))?;
        let (key, expected, _) = d
            .dispatching
            .get(&ticket)
            .ok_or_else(|| invalid("命令已失效"))?;
        if d.control != id || expected.as_deref() != order || d.stop.is_some() {
            return Err(invalid("执行已中断或流控身份不匹配"));
        }
        Ok(*key)
    }
    pub fn discard_operation(&mut self, ticket: u64, wall: i64) -> Option<u64> {
        let d = self.session.execution.driver.as_mut()?;
        let (key, _, _) = d.dispatching.remove(&ticket)?;
        self.quota.release(key, wall)
    }
    pub(crate) fn release_queued(&mut self) {
        if let Some(d) = &mut self.session.execution.driver {
            for (key, _) in std::mem::take(&mut d.quota_waits) {
                self.quota.release(key, 0);
            }
            for (_, (key, _, _)) in d.dispatching.drain() {
                self.quota.release(key, 0);
            }
        }
    }
    #[record(crate::engine::trace)]
    pub fn authorize_command(
        &self,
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
        self.final_check(run, cmd.leg, cmd.ticket, now, wall, cancel)
    }

    pub fn final_check(
        &self,
        run: &str,
        leg: u64,
        ticket: u64,
        now: f64,
        wall: i64,
        cancel: Option<&Key>,
    ) -> Result<bool, Failure> {
        let d = self.driver(run)?;
        let mut wait = None;
        if cancel.is_some() {
            let id = &d.control;
            let (_, _, replace) = d
                .dispatching
                .get(&ticket)
                .ok_or_else(|| invalid("发送请求已失效"))?;
            let session = self
                .controls
                .get(id)
                .ok_or_else(|| invalid("流控会话已结束"))?;
            if let Some(k) = cancel.filter(|_| *replace) {
                wait = self.place_wait(session, &k.0, &session.window(wall)?);
            }
        }
        self.check_intent(d, leg, ticket, now, cancel, wait)
            .map(|(allowed, _)| allowed)
    }
    fn place_wait(
        &self,
        session: &ControlSession,
        symbol: &str,
        w: &crate::control::Window,
    ) -> Option<f64> {
        self.quota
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
        cmd: Option<&Command>,
        id: &str,
        op: &str,
        symbol: Option<&str>,
        deadlines: Vec<f64>,
    ) -> LedgerResult<(Option<f64>, bool)> {
        let mut limit = deadlines.into_iter().reduce(f64::min);
        let Some(cmd) = cmd else {
            return Ok((limit, false));
        };
        let run = self.execution().ok_or_else(|| invalid("执行已结束"))?;
        let driver = self.driver(run)?;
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
        if let Some(until) = driver.command_deadline(cmd)? {
            limit = Some(limit.map_or(until, |t| t.min(until)));
        }
        Ok((limit, cleanup))
    }
    fn eligible(
        &self,
        run: &str,
        cmd: &Command,
        now: f64,
        usage: &ControlSession,
        window: &crate::control::Window,
    ) -> Result<bool, Failure> {
        match &cmd.action {
            Action::QueryOrders | Action::Trades(_) | Action::Reconcile(_) => {
                let driver = self.driver(run)?;
                if driver.stop.is_some() {
                    return Ok(false);
                }
                if let Some(deadline) = driver.command_deadline(cmd)? {
                    Self::budget(deadline, now)?;
                }
                Ok(match &cmd.action {
                    Action::Trades(key) => self
                        .session
                        .get(key)
                        .is_some_and(|o| o.gap() == Some(Gap::Trades)),
                    Action::Reconcile(key) => self
                        .session
                        .get(key)
                        .is_none_or(|o| !o.terminal() || o.gap() == Some(Gap::Report)),
                    _ => true,
                })
            }
            Action::Cancel(key, replace) => {
                let wait = if *replace {
                    self.place_wait(usage, &key.0, window)
                } else {
                    None
                };
                self.check_command(run, cmd.leg, cmd.ticket, now, Some(key), wait)
            }
            Action::Submit(_) => {
                let d = self.driver(run)?;
                let (_, checked) = self.check_intent(d, cmd.leg, cmd.ticket, now, None, None)?;
                if checked != Some(cmd.symbol.as_str()) {
                    self.check_submission(&cmd.symbol)?;
                }
                self.reserved_order(&cmd.symbol, cmd.ticket)?;
                Ok(true)
            }
            _ => unreachable!(),
        }
    }
    #[record(crate::engine::trace)]
    pub fn advance(&mut self, run: &str, now: f64, wall: i64) -> LedgerResult<Batch> {
        let mut batch = self.with_driver(run, |driver, book| driver.advance(book, now))?;
        let id = self.driver(run)?.control.clone();
        let usage = self
            .controls
            .get(&id)
            .ok_or_else(|| invalid("流控会话已结束"))?;
        let d = self.session.execution.driver.as_mut().unwrap();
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
            let key = self.quota.request(usage, op.into(), symbol, wall);
            d.quota_waits.insert(key, cmd);
        }
        if d.quota_waits.is_empty() {
            return Ok(batch);
        }
        let keys: Vec<_> = d.quota_waits.keys().copied().collect();
        let window = usage.window(wall)?;
        // 优先级相同则按入队序号。只有可以立即执行的操作才分配渠道线程。
        for key in keys {
            let cmd = self
                .session
                .execution
                .driver
                .as_mut()
                .unwrap()
                .quota_waits
                .remove(&key)
                .unwrap();
            let check = self.eligible(run, &cmd, now, &self.controls[&id], &window);
            let failure = if matches!(&check, Ok(true)) {
                let usage = self.controls.get_mut(&id).unwrap();
                let source = usage.source.clone();
                match self.quota.poll(usage, key, &window, &source, true)? {
                    Admission::Wait(wait) => {
                        if let Some(ms) = wait {
                            batch.by(now + ms as f64 / 1000.)
                        }
                        if let Some(until) = self.driver(run)?.command_deadline(&cmd)? {
                            batch.by(until)
                        }
                        let d = self.session.execution.driver.as_mut().unwrap();
                        d.quota_waits.insert(key, cmd);
                        continue;
                    }
                    Admission::Ready => {
                        let (order, replace) = cmd.dispatch_order();
                        self.session
                            .execution
                            .driver
                            .as_mut()
                            .unwrap()
                            .dispatching
                            .insert(cmd.ticket, (key, order.cloned(), replace));
                        batch.commands.push(cmd);
                        continue;
                    }
                    Admission::Done(receipt) => {
                        let (order, _) = cmd.dispatch_order();
                        let hit = receipt.3.as_ref().unwrap();
                        let message = format!("账户流控阻断 {}.{}", hit.1, hit.2 .0);
                        usage.record(receipt, &source, order.cloned(), None);
                        Some(Failure::blocked("COMMON.ACCOUNT_CONTROL.BLOCKED", message))
                    }
                }
            } else {
                self.quota.release(key, wall);
                check.err()
            };
            self.respond(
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

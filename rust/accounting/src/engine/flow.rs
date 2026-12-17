//! 只有账户已批准的报撤操作才离开引擎。排队期间仍接受撤回、终态和超时。
use super::*;
use crate::control::{Admission, Usage};

impl Resident {
    pub fn consume_operation(
        &mut self,
        ticket: u64,
        op: &str,
        symbol: Option<&str>,
        order: Option<&str>,
    ) -> LedgerResult<crate::control::Receipt> {
        let driver = self
            .session
            .execution
            .driver
            .as_mut()
            .ok_or_else(|| invalid("执行已结束"))?;
        let valid = driver.approved.get(&ticket).is_some_and(|(id, r)| {
            id.as_deref() == order && r.0 .2 == op && r.0 .3.as_deref() == symbol
        });
        if !valid {
            return Err(invalid("发送授权已失效或与命令不匹配"));
        }
        Ok(driver.approved.remove(&ticket).unwrap().1)
    }
    pub fn discard_operation(
        &mut self,
        ticket: u64,
    ) -> Option<(Option<String>, crate::control::Receipt)> {
        self.session
            .execution
            .driver
            .as_mut()?
            .approved
            .remove(&ticket)
    }
    pub(crate) fn release_queued(&mut self) {
        if let Some(d) = &mut self.session.execution.driver {
            for (key, _) in std::mem::take(&mut d.quota_waits) {
                self.quota.release(key, 0);
            }
        }
    }
    pub fn command_deadline(&self, run: &str, cmd: &Command) -> LedgerResult<Option<f64>> {
        if let Action::Cleanup(_, until) = &cmd.action {
            return Ok(Some(*until));
        }
        if matches!(&cmd.action, Action::Stop(..)) {
            return Ok(None);
        }
        let driver = self.driver(run)?;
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
        run: &str,
        cmd: &Command,
        now: f64,
        usage: &Usage,
        window: &crate::control::Window,
    ) -> Result<bool, Failure> {
        match &cmd.action {
            Action::QueryOrders | Action::Trades(_) => {
                if self.driver(run)?.stop.is_some() {
                    return Ok(false);
                }
                if let Some(deadline) = self.command_deadline(run, cmd)? {
                    Self::budget(deadline, now)?;
                }
                Ok(!matches!(&cmd.action,Action::Trades(key) if self.account.order_ready(key)))
            }
            Action::Cancel(key, replace) => {
                let wait = if *replace {
                    self.quota
                        .evaluate(usage, "place_order", Some(&key.0), window)
                        .map(|h| {
                            if h.2 .3 {
                                f64::INFINITY
                            } else {
                                h.2 .4 as f64 / 1000.
                            }
                        })
                } else {
                    None
                };
                self.check_command(run, cmd.leg, cmd.ticket, now, Some(key), wait)
            }
            Action::Submit(_) => {
                self.check_command(run, cmd.leg, cmd.ticket, now, None, None)?;
                self.check_reservation(&cmd.symbol, cmd.ticket)?;
                Ok(true)
            }
            _ => unreachable!(),
        }
    }
    pub fn advance(
        &mut self,
        run: &str,
        now: f64,
        control: Option<(&mut Usage, i64, &str)>,
    ) -> LedgerResult<Batch> {
        let mut batch = self.with_driver(run, |driver, book| driver.advance(book, now))?;
        let Some((usage, wall, source)) = control else {
            return Ok(batch);
        };
        let d = self.session.execution.driver.as_mut().unwrap();
        for cmd in std::mem::take(&mut batch.commands) {
            let (op, symbol) = match &cmd.action {
                Action::Submit(_) => ("place_order", Some(cmd.symbol.clone())),
                Action::Cancel(key, _) => ("cancel_order", Some(key.0.clone())),
                Action::QueryOrders => ("query_order", None),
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
        // 优先级相同则按入队序号。先检查操作有效性，再在同一账本借用内扣额。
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
            let check = self.eligible(run, &cmd, now, usage, &window);
            let failure = if matches!(&check, Ok(true)) {
                match self.quota.poll(usage, key, &window, source)? {
                    Admission::Wait(wait) => {
                        if let Some(ms) = wait {
                            batch.by(now + ms as f64 / 1000.)
                        }
                        if let Some(until) = self.command_deadline(run, &cmd)? {
                            batch.by(until)
                        }
                        let d = self.session.execution.driver.as_mut().unwrap();
                        d.quota_waits.insert(key, cmd);
                        continue;
                    }
                    Admission::Done(receipt) => {
                        let id = match &cmd.action {
                            Action::Cancel(k, _) | Action::Trades(k) => Some(k.1.clone()),
                            _ => None,
                        };
                        if let Some(hit) = &receipt.3 {
                            let message = format!("账户流控阻断 {}.{}", hit.1, hit.2 .0);
                            usage.denied.push((id, receipt));
                            Some(Failure::blocked("COMMON.ACCOUNT_CONTROL.BLOCKED", message))
                        } else {
                            self.session
                                .execution
                                .driver
                                .as_mut()
                                .unwrap()
                                .approved
                                .insert(cmd.ticket, (id, receipt));
                            batch.commands.push(cmd);
                            continue;
                        }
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

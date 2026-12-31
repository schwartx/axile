//! 引擎按额度安排交易接口调用。调度时预留，交易接口领取时扣额，发送前确认。
use super::*;
use crate::control::{Admission, ControlSession, Hit, Request};

// 从本次命中的规则取值。之后保存的策略和其他请求的计数都不能说明此次阻断。
fn blocked_message(request: &Request, hit: &Hit) -> String {
    let (_, _, operation, symbol, _) = request;
    let (scope, key, (rule, limit, value, _, _)) = hit;
    let action = match operation.as_str() {
        "place_order" => "下单",
        "cancel_order" => "撤单",
        "query_order" => "查询订单",
        "query_trades" => "查询成交",
        other => other,
    };
    let scope = match *scope {
        "symbol" => format!("合约 {} ", symbol.as_deref().unwrap_or("未知")),
        "group" => format!("共享操作组 {key} "),
        _ => "账户".to_owned(),
    };
    let reason = match *rule {
        "min_interval_ms" => format!("距上次操作 {value} 毫秒，至少需要 {limit} 毫秒"),
        "per_day" => format!("当日已用 {value} 次，上限 {limit} 次"),
        "per_minute" => format!("本分钟已用 {value} 次，上限 {limit} 次"),
        other => other.to_owned(),
    };
    format!("{action}被流控阻断，{scope}{reason}（{key}.{rule}）")
}

impl Driver {
    fn operation_key(
        &self,
        ticket: u64,
        order: Option<&str>,
    ) -> LedgerResult<crate::control::Ticket> {
        let (key, expected, _) = self
            .dispatching
            .get(&ticket)
            .ok_or_else(|| invalid("命令已失效"))?;
        if expected.as_deref() != order || self.stop.is_some() {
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
        self.require_owner(book, run)?;
        let mut wait = None;
        let cancel = if let Action::Cancel(key, _) = &cmd.action {
            let (_, _, replace) = self
                .dispatching
                .get(&cmd.ticket)
                .ok_or_else(|| invalid("发送请求已失效"))?;
            let session = risk.control(&self.control)?;
            if *replace {
                wait = Self::place_wait(risk, session, &key.0, &session.window(wall)?);
            }
            Some(key)
        } else {
            None
        };
        self.check_command(book, cmd.leg, cmd.ticket, now, cancel, wait)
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
    pub fn authorize_request(
        &self,
        cmd: &Command,
        id: &str,
        cleanup_allowed: bool,
        symbol: Option<&str>,
        ticket: Option<u64>,
        order: Option<&str>,
    ) -> LedgerResult<(Option<f64>, bool, Option<crate::control::Ticket>)> {
        if self.control != id || ticket.is_some_and(|n| n != cmd.ticket) {
            return Err(invalid("流控请求不属于当前执行"));
        }
        let (deadline, cleanup) = if let Action::Cleanup(action) = &cmd.action {
            let expected = match action {
                Cleanup::Query(s) => s,
                Cleanup::Cancel(k) | Cleanup::Reconcile(k) => &k.0,
            };
            if !cleanup_allowed || symbol.is_some_and(|s| s != expected) {
                return Err(invalid("清理只允许本品种撤单和查询"));
            }
            (None, true)
        } else if self.stop.is_some() {
            return Err(invalid("执行已中断"));
        } else {
            (self.command_deadline(cmd)?, false)
        };
        let reserved = ticket.map(|n| self.operation_key(n, order)).transpose()?;
        Ok((deadline, cleanup, reserved))
    }
    fn command_deadline(&self, cmd: &Command) -> LedgerResult<Option<f64>> {
        if matches!(&cmd.action, Action::Stop(..) | Action::Cleanup(_)) {
            return Ok(None);
        }
        let mut until = self.deadline.unwrap_or(f64::INFINITY);
        if cmd.leg != 0 {
            if let Some(op) = self.instance(cmd.leg)?.orders.operations.front() {
                until = until.min(op.deadline);
            }
        }
        Ok(until.is_finite().then_some(until))
    }
    fn eligible(
        &self,
        book: &Resident,
        risk: &Risk,
        cmd: &Command,
        now: f64,
        usage: &ControlSession,
        window: &crate::control::Window,
    ) -> Result<bool, Failure> {
        if cmd.leg != 0 && self.instance(cmd.leg)?.orders.preempted() {
            return Err(Failure::blocked(
                "COMMON.EXECUTION.CANCELLED",
                "本合约已交给条件单",
            ));
        }
        match &cmd.action {
            Action::QueryOrders | Action::Trades(_) | Action::Reconcile(_) => {
                if self.stop.is_some() {
                    return Ok(false);
                }
                if let Some(deadline) = self.command_deadline(cmd)? {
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
                self.check_command(book, cmd.leg, cmd.ticket, now, Some(key), wait)
            }
            Action::Submit(_) => {
                self.check_command(book, cmd.leg, cmd.ticket, now, None, None)?;
                book.check_reservation(&cmd.symbol, cmd.ticket)?;
                Ok(true)
            }
            _ => unreachable!(),
        }
    }
    fn needs_reports(cmd: &Command) -> bool {
        matches!(
            cmd.action,
            Action::Cancel(..) | Action::Reconcile(_) | Action::Trades(_)
        )
    }

    fn invalidated(
        &mut self,
        book: &Resident,
        now: f64,
    ) -> LedgerResult<Vec<crate::control::Ticket>> {
        // 截止、停机和账本变化可以使等待中的命令失效，不需要重新评估额度。
        let mut stale = Vec::new();
        if !self.quota_watch && self.stop.is_none() && self.quota_deadline.is_none_or(|t| t > now) {
            return Ok(stale);
        }
        self.quota_watch = false;
        self.quota_deadline = None;
        for (&key, cmd) in &self.quota_waits {
            let deadline = self.command_deadline(cmd)?;
            let obsolete = cmd.leg != 0 && self.instance(cmd.leg)?.orders.preempted()
                || match &cmd.action {
                    Action::Submit(_) => {
                        let leg = &self.instance(cmd.leg)?.orders;
                        leg.returned || leg.retiring()
                    }
                    Action::Cancel(k, _) => book.session.is_terminal(k),
                    Action::Trades(k) => book
                        .session
                        .get(k)
                        .is_none_or(|o| o.gap() != Some(Gap::Trades)),
                    Action::Reconcile(k) => book
                        .session
                        .get(k)
                        .is_some_and(|o| o.terminal() && o.gap() != Some(Gap::Report)),
                    _ => false,
                };
            if self.stop.is_some() || obsolete || deadline.is_some_and(|t| now >= t) {
                stale.push(key);
            } else {
                self.quota_watch |= Self::needs_reports(cmd);
                if let Some(t) = deadline {
                    self.quota_deadline = Some(self.quota_deadline.unwrap_or(t).min(t));
                }
            }
        }
        Ok(stale)
    }
    fn schedule_wake(&self, batch: &mut Batch, risk: &Risk, now: f64, wall: i64) {
        if let Some(t) = self.quota_deadline {
            batch.by(t);
        }
        if let Some(at) = risk.quota.timer() {
            batch.by(now + (at - wall).max(0) as f64 / 1000.);
        }
    }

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
            let deadline = self.command_deadline(&cmd)?;
            if let Some(t) = deadline {
                self.quota_deadline = Some(self.quota_deadline.unwrap_or(t).min(t));
            }
            self.quota_watch |= Self::needs_reports(&cmd);
            let key = risk
                .quota
                .request(&id, usage, op.into(), symbol, wall, deadline);
            self.quota_waits.insert(key, cmd);
        }
        if self.quota_waits.is_empty() {
            return Ok(batch);
        }
        if !risk
            .quota
            .contains(*self.quota_waits.first_key_value().unwrap().0)
            && self.stop.is_none()
        {
            return Err(invalid("流控请求已中断"));
        }
        let stale = self.invalidated(book, now)?;
        if stale.is_empty()
            && !risk
                .quota
                .head(wall)
                .is_some_and(|k| self.quota_waits.contains_key(&k))
        {
            self.schedule_wake(&mut batch, risk, now, wall);
            return Ok(batch);
        }
        let window = usage.window(wall)?;
        let source = usage.source.clone();
        let mut stale = stale.into_iter();
        while let Some(key) = stale.next().or_else(|| {
            risk.quota
                .head(wall)
                .filter(|k| self.quota_waits.contains_key(k))
        }) {
            let cmd = &self.quota_waits[&key];
            let _leg = crate::decision::leg(cmd.leg);
            let check = self.eligible(book, risk, cmd, now, &risk.controls[&id], &window);
            let failure = if matches!(&check, Ok(true)) {
                let usage = risk.controls.get_mut(&id).unwrap();
                match risk.quota.reserve(usage, key, &window)? {
                    Admission::Waiting => continue,
                    Admission::Reserved => {
                        let (order, replace) = match &cmd.action {
                            Action::Cancel(k, replace) => (Some(k.1.clone()), *replace),
                            Action::Trades(k) | Action::Reconcile(k) => (Some(k.1.clone()), false),
                            _ => (None, false),
                        };
                        self.dispatching.insert(cmd.ticket, (key, order, replace));
                        batch.commands.push(self.quota_waits.remove(&key).unwrap());
                        continue;
                    }
                    Admission::Blocked(receipt) => {
                        let order = match &cmd.action {
                            Action::Cancel(k, _) | Action::Trades(k) | Action::Reconcile(k) => {
                                Some(k.1.clone())
                            }
                            _ => None,
                        };
                        let message = blocked_message(&receipt.0, receipt.3.as_ref().unwrap());
                        // 预检阻断不再分派给柜台，按本次额度请求记录一次操作异常。
                        let (ticket, _, operation, symbol, _) = &receipt.0;
                        let time = chrono::DateTime::from_timestamp_millis(receipt.1)
                            .ok_or_else(|| invalid("额度时间无效"))?
                            .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
                        book.record_failure((
                            format!("quota:{run}:{ticket}"),
                            operation.clone(),
                            "blocked".into(),
                            symbol.clone().unwrap_or_default(),
                            order.clone(),
                            message.clone(),
                            time,
                        ));
                        usage.record(receipt, &source, order, None);
                        Some(Failure::blocked("COMMON.ACCOUNT_CONTROL.BLOCKED", message))
                    }
                }
            } else {
                risk.quota.release(key, wall);
                let failure = check.err();
                // @trace 未授权发送本次请求
                trace!(
                    cmd.ticket,
                    error = failure.as_ref().map(|e| e.code.as_str()),
                    retry = failure.as_ref().and_then(|e| e.retry_after),
                );
                failure
            };
            let cmd = self.quota_waits.remove(&key).unwrap();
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
        if self.quota_waits.is_empty() {
            self.quota_watch = false;
            self.quota_deadline = None;
        } else {
            self.schedule_wake(&mut batch, risk, now, wall);
        }
        Ok(batch)
    }
}

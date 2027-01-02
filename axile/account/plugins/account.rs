//! 账户时钟驱动插件计时。先恢复订阅和账本，再向实例交付可交易快照。
use super::*;

impl Runtime {
    pub(in crate::runtime) fn refresh(&self) {
        self.dirty.notify_one();
    }
}

impl Account {
    fn sync_plugins(&self) -> Result<bool> {
        let runtime = &self.plugins;
        runtime.collect_failures();
        let residents = runtime.residents();
        // Even the last instance has a depth lease to release.
        let before = runtime.revision.load(Ordering::Acquire);
        let recovering: Vec<_> = residents
            .iter()
            .map(Arc::as_ref)
            .filter(|s| s.phase() == Phase::Reconciling)
            .collect();
        let (broker, market) = if self.protection.has_active() || residents.iter().any(|s| s.live())
        {
            let (broker, state) = self.subscription_broker(
                recovering.iter().any(|s| s.initializing()),
                !recovering.is_empty() || self.protection.has_active(),
            )?;
            (broker, state.market_available())
        } else if let Ok(broker) = self.broker() {
            (broker, true)
        } else {
            return Ok(false);
        };
        // 行情断开时先撤权，交易连接仍可补查已发出的委托。订阅恢复前不能重新授权。
        let revision = if market {
            self.apply_depth(&mut self.subscriptions.lock().unwrap(), false)
        } else {
            runtime.market_lost();
            Err(Error::unavailable("行情连接未恢复"))
        };
        // 迟到的终态或最后一组保护解除也能完成清仓交接，不需要下一次调仓。
        let retiring =
            self.plugins.has_retiring() && self.config.lock().unwrap()["is_started"] != true;
        let retry = self.repair_resident_orders(&recovering, &broker, retiring)?;
        let revision = revision?;
        if recovering.is_empty() {
            return Ok(retry);
        }
        // Keep the account snapshot and its position in each FIFO atomic with
        // report delivery. No broker access or plugin code under either lock.
        let book = self.ledger.lock();
        let read_only = broker.host.read_only_orders.lock().unwrap();
        let _instances = runtime.registry();
        let waiting = runtime.waiting.lock().unwrap();
        if before != revision || revision != runtime.revision.load(Ordering::Acquire) {
            return Err(Error::unavailable("订阅期间账户会话已变化"));
        }
        let mut pending = false;
        // 只恢复本轮实际核对过的实例。核对期间新失效的实例已请求下一轮恢复。
        for task in recovering {
            let contract = task.api.contract();
            let blocked = contract.map_or(!waiting.is_empty(), |k| waiting.contains_key(k));
            if blocked || read_only.check(contract).is_err() || !task.restore(&book) {
                pending = true;
            }
        }
        if pending {
            return Err(Error::unavailable("常驻实例等待持仓和委托核对"));
        }
        Ok(retry)
    }

    // 订阅恢复和保护份额共用账户回报与核对结果。柜台补查期间仍能提交别的合约的决定。
    pub(in crate::runtime) async fn maintain_plugins(self: Arc<Self>) {
        let mut recovery = tokio::task::JoinSet::new();
        let mut exits = tokio::task::JoinSet::new();
        let mut retry = None;
        let mut deadline = self.protection.has_active().then(|| self.clock.time_us());
        let mut previous = deadline
            .is_none()
            .then(|| self.generation.load(Ordering::Acquire));
        let mut failed = false;
        while self.active() {
            tokio::select! {
                _ = async {
                    tokio::select! {
                        _ = self.plugins.dirty.notified() => (),
                        _ = self.clock.wait_until(retry.unwrap_or_default()), if retry.is_some() => (),
                    }
                }, if recovery.is_empty() => {
                    if !self.active() {
                        break;
                    }
                    let a = self.clone();
                    recovery.spawn_blocking(crate::runtime::trace::Operation::capture(move || a.sync_plugins()));
                }
                Some(done) = recovery.join_next(), if !recovery.is_empty() => {
                    let result = done.map_err(Error::from).and_then(|r| r);
                    retry = (!matches!(result, Ok(false))).then(|| self.clock.time_us() + 1_000_000);
                    if let Err(e) = result {
                        // @trace 常驻行情、订阅或账户恢复尚未完成
                        trace!(e.message);
                    }
                }
                Some(done) = exits.join_next(), if !exits.is_empty() => {
                    if done.is_err() {
                        self.stop(false);
                    }
                }
                _ = async {
                    tokio::select! {
                        _ = self.protection.wake.notified(), if !failed => (),
                        _ = self.clock.wait_until(deadline.unwrap_or_default()), if deadline.is_some() => (),
                    }
                } => {
                    deadline = None;
                    failed = false;
                    let generation = self.generation.load(Ordering::Acquire);
                    if !self.protection.has_active() || !self.active() {
                        previous = Some(generation);
                        continue;
                    }
                    match self.blocking(move |a| a.claim_exits(previous)).await {
                        Ok((claims, due)) => {
                            previous = Some(generation);
                            deadline = due;
                            for claim in claims {
                                let a = self.clone();
                                exits.spawn_blocking(crate::runtime::trace::Operation::capture(move || a.consume_exit(claim)));
                            }
                        }
                        Err(e) => {
                            self.conditional_status("degraded", &e.message);
                            previous = None;
                            failed = true;
                            deadline = Some(self.clock.time_us() + 1_000_000);
                        }
                    }
                }
            }
        }
        self.risk.interrupt();
        while exits.join_next().await.is_some() {}
        while recovery.join_next().await.is_some() {}
    }
}

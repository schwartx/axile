//! 账户时钟驱动插件计时。先恢复订阅和账本，再向实例交付可交易快照。
use super::*;

impl Runtime {
    pub(in crate::runtime) fn refresh(&self) {
        self.dirty.notify_one();
    }
}

impl Account {
    // 每个执行批次等待上一批结束。账户调度只派发就绪工作，不在时钟线程执行插件。
    pub(in crate::runtime) async fn drive_plugins(self: Arc<Self>, mut jobs: mpsc::Receiver<Job>) {
        let mut next = None;
        let mut ready = Vec::<Job>::new();
        loop {
            // 只有账户事件或定时器到期才扫描常驻实例。调仓批次已经带有就绪实例。
            if ready.is_empty() {
                next = None;
                ready.extend(
                    self.plugins
                        .residents()
                        .into_iter()
                        .filter_map(|s| s.poll(&mut next)),
                );
            }
            for job in ready.drain(..) {
                tokio::task::spawn_blocking(job);
            }
            tokio::select! {
                Some(job) = jobs.recv() => ready.push(job),
                _ = self.plugins.wake.notified() => (),
                _ = self.clock.wait_until(next.unwrap_or_default()), if next.is_some() => (),
            }
        }
    }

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
        let (broker, market) =
            if self.conditional.has_active() || residents.iter().any(|s| s.live()) {
                let (broker, state) = self.subscription_broker(
                    recovering.iter().any(|s| s.initializing()),
                    !recovering.is_empty() || self.conditional.has_active(),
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

    pub(in crate::runtime) async fn maintain_plugins(self: Arc<Self>) {
        let mut retry = None;
        while self.active() {
            tokio::select! {
                _=self.plugins.dirty.notified()=>(),
                _=self.clock.wait_until(retry.unwrap_or_default()), if retry.is_some()=>(),
            }
            let result = self.blocking(|a| a.sync_plugins()).await;
            retry = (!matches!(result, Ok(false)))
                .then(|| self.clock.time_us().saturating_add(1_000_000));
            if let Err(e) = result {
                // @trace 常驻行情、订阅或账户恢复尚未完成
                trace!(e.message);
            }
        }
    }
}

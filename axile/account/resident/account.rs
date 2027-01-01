//! 账户时钟驱动插件计时。先恢复订阅和账本，再向实例交付可交易快照。
use super::*;

impl Runtime {
    pub(in crate::runtime) async fn drive_clock(self: Arc<Self>) {
        loop {
            if let Some(next) = self.poll() {
                tokio::select! {
                    _=self.wake.notified()=>(),
                    _=self.clock.wait_until(next)=>(),
                }
            } else {
                self.wake.notified().await;
            }
        }
    }

    pub(in crate::runtime) fn refresh(&self) {
        self.dirty.notify_one();
    }
}

impl Account {
    fn sync_residents(&self) -> Result<()> {
        let runtime = &self.residents;
        runtime.collect_failures();
        let slots = runtime.slots();
        // Even the last instance has a depth lease to release.
        let before = runtime.revision.load(Ordering::Acquire);
        let recovering: Vec<_> = slots
            .iter()
            .map(Arc::as_ref)
            .filter(|s| s.phase() == Phase::Reconciling)
            .collect();
        let (broker, market) = if self.conditional.has_active() || slots.iter().any(|s| s.live()) {
            let (broker, state) = self.subscription_broker(
                recovering.iter().any(|s| s.initializing()),
                !recovering.is_empty() || self.conditional.has_active(),
            )?;
            (broker, state.market_available())
        } else if let Ok(broker) = self.broker() {
            (broker, true)
        } else {
            return Ok(());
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
            self.residents.has_retiring() && self.config.lock().unwrap()["is_started"] != true;
        self.repair_resident_orders(&recovering, &broker, retiring)?;
        let revision = revision?;
        if slots.is_empty() {
            return Ok(());
        }
        // Keep the account snapshot and its position in each FIFO atomic with
        // report delivery. No broker access or plugin code under either lock.
        let book = self.ledger.lock();
        let read_only = broker.host.read_only_orders.lock().unwrap();
        let _instances = runtime.instances.lock().unwrap();
        let waiting = runtime.waiting.lock().unwrap();
        if before != revision || revision != runtime.revision.load(Ordering::Acquire) {
            return Err(Error::unavailable("订阅期间账户会话已变化"));
        }
        let mut pending = false;
        for slot in slots {
            if slot.phase() != Phase::Reconciling {
                continue;
            }
            let contract = slot.assignment.contract();
            let blocked = match contract {
                Some(k) => waiting.contains_key(k),
                None => !waiting.is_empty(),
            };
            if blocked || read_only.check(contract).is_err() || !slot.restore(&book) {
                pending = true;
            }
        }
        if pending {
            return Err(Error::unavailable("常驻实例等待持仓和委托核对"));
        }
        Ok(())
    }

    pub(in crate::runtime) async fn maintain_residents(self: Arc<Self>) {
        let mut retry = None;
        while self.active() {
            tokio::select! {
                _=self.residents.dirty.notified()=>(),
                _=self.clock.wait_until(retry.unwrap_or_default()), if retry.is_some()=>(),
            }
            let result = self.blocking(|a| a.sync_residents()).await;
            retry = result
                .as_ref()
                .err()
                .map(|_| self.clock.time_us().saturating_add(1_000_000));
            if let Err(e) = result {
                // @trace 常驻行情、订阅或账户恢复尚未完成
                trace!(e.message);
            }
        }
    }
}

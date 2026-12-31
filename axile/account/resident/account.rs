//! Serialize replacement subscriptions, never called from a vendor callback.
//! Valuation (valuation=true / signal_hold) already has its own broker lease.
use super::*;
use crate::runtime::broker::QuoteUse;
use serde_json::json;

#[derive(Default)]
pub(super) struct Subscriptions {
    execution: Vec<String>,
    applied: Vec<String>,
    revision: u64,
}

impl Subscriptions {
    fn union(&self, mut residents: Vec<String>) -> Vec<String> {
        residents.extend(self.execution.iter().cloned());
        residents.sort();
        residents.dedup();
        residents
    }
}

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

    pub(in crate::runtime) fn owns(&self, permit: &Permit) -> bool {
        permit.slot.upgrade().is_some_and(|slot| {
            self.registry
                .lock()
                .unwrap()
                .slots
                .get(&slot.spec.id)
                .is_some_and(|s| Arc::ptr_eq(s, &slot))
        })
    }
}

impl Account {
    pub fn start_resident(
        &self,
        spec: Spec,
        saved: Option<Checkpoint>,
        plugin: impl Plugin,
    ) -> Result<Handle> {
        self.require_active()?;
        self.residents.start(spec, saved, plugin)
    }

    pub fn resident_health(&self) -> BTreeMap<String, Health> {
        self.residents.health()
    }

    pub(in crate::runtime) fn set_execution_symbols(&self, symbols: &[String]) -> Result<()> {
        let mut leases = self.residents.subscriptions.lock().unwrap();
        leases.execution = symbols.to_vec();
        let refresh = !symbols.is_empty() || leases.applied.is_empty();
        self.apply_depth(&mut leases, refresh).map(drop)
    }

    pub(in crate::runtime) fn extend_execution_symbols(&self, symbols: &[&str]) -> Result<()> {
        let mut leases = self.residents.subscriptions.lock().unwrap();
        for &symbol in symbols {
            if !leases.execution.iter().any(|s| s == symbol) {
                leases.execution.push(symbol.into());
            }
        }
        self.apply_depth(&mut leases, true).map(drop)
    }

    pub(in crate::runtime) fn refresh_depth(&self) -> Result<()> {
        self.apply_depth(&mut self.residents.subscriptions.lock().unwrap(), true)
            .map(drop)
    }

    fn apply_depth(&self, leases: &mut Subscriptions, force: bool) -> Result<u64> {
        let revision = self.residents.revision.load(Ordering::Acquire);
        let mut shared = self.residents.symbols();
        shared.extend(self.conditional.symbols());
        let symbols = leases.union(shared);
        if !force && symbols == leases.applied && revision == leases.revision {
            return Ok(revision);
        }
        let broker = self.broker()?;
        if let Some(stream) = self.simulation_stream() {
            stream.request("signal_subscribe", &json!({"symbols":symbols}), None, None)?;
            if symbols.is_empty() {
                broker.host.quotes.clear_books();
            }
        } else if symbols.is_empty() {
            broker.request(
                "subscribe",
                &json!({"symbols":[],"contracts":{}}),
                None,
                None,
            )?;
        } else {
            broker.quotes(
                &symbols.iter().map(String::as_str).collect::<Vec<_>>(),
                QuoteUse::Execution,
            )?;
        }
        leases.applied = symbols;
        leases.revision = revision;
        Ok(revision)
    }

    fn prepare_residents(&self, slots: &[Arc<Slot>]) -> Result<()> {
        // Bootstrap once on explicit registration. An explicit account
        // disconnect must not be undone by a background subscription retry.
        if self.broker().is_err() && slots.iter().any(|s| s.initializing()) {
            let _slot = self.reserve()?;
            if self.connection.lock().unwrap().status() == "disconnected" {
                return Err(Error::unavailable("账户已主动断开"));
            }
            self.current()?;
            if self.plugin.manifest["signal"] == true {
                self.load_simulation()?;
            } else {
                self.connect(false, false)?;
            }
        }
        let reconciling = slots.iter().any(|s| s.health().phase == Phase::Reconciling);
        // Real sessions clear order uncertainty during connection recovery.
        // The local simulator has no login loop. A full order query must
        // clear its ledger error before require_ready can succeed.
        if reconciling
            && self.plugin.manifest["signal"] == true
            && self.ledger.read(|b| !b.complete() && b.error().is_some())
        {
            let _slot = self.reserve()?;
            self.broker()?.refresh_orders(None, None)?;
        }
        if reconciling && self.ledger.read(|b| b.error().is_some()) {
            self.maintenance.notify_one();
        }
        let broker = self
            .require_ready()
            .and_then(|broker| {
                if broker.state()?.market_status.as_deref() == Some("disconnected") {
                    return Err(Error::unavailable("行情连接未恢复"));
                }
                Ok(broker)
            })
            .inspect_err(|_| {
                if slots
                    .iter()
                    .any(|s| matches!(s.health().phase, Phase::Running | Phase::Paused))
                {
                    self.residents.disconnect();
                }
            })?;
        if reconciling {
            if self.ledger.read(|b| !b.valid() || !b.complete()) {
                let _slot = self.reserve()?;
                broker.assets(None, false)?;
            }
            for slot in slots.iter().filter(|s| s.live()) {
                broker.check_portfolio_orders(Some(&slot.spec.symbol))?;
            }
        }
        Ok(())
    }

    fn sync_residents(&self) -> Result<()> {
        let runtime = &self.residents;
        let slots = runtime.slots();
        for slot in &slots {
            if let Some(reason) = slot.take_alarm() {
                let generation = slot.generation;
                // @trace 常驻实例异常，已阻断意图，需要核对后重建
                trace!(generation, reason);
                if let Some(replay) = self.ledger.replay() {
                    let processed = slot.health().processed;
                    replay.observe("/resident", |_| {
                        Some(json!({
                            "instance":slot.spec.id, "generation":generation,
                            "symbol":slot.spec.symbol, "phase":"failed", "processed":processed
                        }))
                    });
                }
            }
        }
        if slots.is_empty() {
            return Ok(());
        }
        let before = runtime.revision.load(Ordering::Acquire);
        if slots.iter().any(|s| s.live()) {
            self.prepare_residents(&slots)?;
        } else if self.broker().is_err() {
            return Ok(());
        }
        let revision = {
            let mut leases = runtime.subscriptions.lock().unwrap();
            if leases.applied.is_empty() && slots.iter().all(|s| !s.live()) {
                return Ok(());
            }
            self.apply_depth(&mut leases, false)?
        };
        // Keep the account snapshot and its position in each FIFO atomic with
        // report delivery. No broker access or plugin code under either lock.
        let book = self.ledger.lock();
        let _registry = runtime.registry.lock().unwrap();
        if before != revision || revision != runtime.revision.load(Ordering::Acquire) {
            return Err(Error::unavailable("订阅期间账户会话已变化"));
        }
        let mut pending = false;
        for slot in slots {
            if slot.health().phase != Phase::Reconciling {
                continue;
            }
            let symbol = &slot.spec.symbol;
            let open = book.session.active(Some(symbol), true);
            if book.complete()
                && book.error().is_none()
                && !book.unknown.contains(symbol)
                && open
                    .iter()
                    .all(|o| axile_accounting::activity::active(&o.status))
                && !book.pending_fill_keys().any(|key| &key.0 == symbol)
            {
                if let Ok(position) = book.position_quantities(symbol) {
                    slot.reconcile(book.current_trading_day(), position, &open);
                    continue;
                }
            }
            pending = true;
        }
        if pending {
            return Err(Error::unavailable("常驻实例等待持仓和委托核对"));
        }
        Ok(())
    }

    pub(in crate::runtime) async fn maintain_residents(self: Arc<Self>) {
        while self.active() {
            self.residents.dirty.notified().await;
            while self.active() {
                let result = self.blocking(|a| a.sync_residents()).await;
                for slot in self.residents.slots() {
                    slot.subscription_error(result.as_ref().err().map(|e| e.message.as_str()));
                }
                match result {
                    Ok(()) => break,
                    Err(e) => {
                        // @trace 常驻实例等待订阅或账户恢复
                        trace!(e.message);
                        let retry = self.clock.time_us().saturating_add(1_000_000);
                        tokio::select! {
                            _=self.residents.dirty.notified()=>(),
                            _=self.clock.wait_until(retry)=>(),
                        }
                    }
                }
            }
        }
    }
}

//! Serialize replacement subscriptions, never called from a vendor callback.
//! Valuation (valuation=true / signal_hold) already has its own broker lease.
use super::*;
use crate::runtime::broker::{Broker, QuoteUse};
use serde_json::json;
use std::collections::HashSet;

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
        if spec.role.decides() {
            let strategy = self.config.lock().unwrap()["decision"]["mode"] == "strategy";
            if strategy != (spec.role == Role::Strategy) || (strategy && !spec.symbol.is_empty()) {
                return Err(Error::invalid("常驻实例不属于当前账户模式"));
            }
        }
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

    fn monitored_symbols(&self) -> Vec<String> {
        let mut symbols = self.residents.symbols();
        symbols.extend(self.conditional.symbols());
        symbols
    }

    fn apply_depth(&self, leases: &mut Subscriptions, force: bool) -> Result<u64> {
        let revision = self.residents.revision.load(Ordering::Acquire);
        let stream = self.simulation_stream();
        let mut symbols = self.monitored_symbols();
        if stream.is_some() {
            // 推送式本地柜台靠后续盘口撮合。下单者退出后，挂单仍是盘口的消费者。
            self.ledger.read(|book| {
                symbols.extend(book.session.active_keys().map(|key| key.0.clone()));
            });
        }
        let symbols = leases.union(symbols);
        if !force
            && symbols == leases.applied
            && (symbols.is_empty() || revision == leases.revision)
        {
            return Ok(revision);
        }
        let broker = self.broker()?;
        if let Some(stream) = stream {
            stream.request("signal_subscribe", &json!({"symbols":symbols}), None, None)?;
            if symbols.is_empty() {
                broker.host.quotes.clear_books();
            }
        } else if self.plugin.manifest["signal"] == true {
            if let Err(e) = broker.subscribe_market(&symbols, revision) {
                // 换订先释放原连接。失败后不能沿用原集合的成功标记或旧行情。
                leases.applied.clear();
                broker.host.quotes.clear_books();
                if self.residents.slots().iter().any(|s| s.health().subscribed) {
                    self.residents.disconnect();
                }
                return Err(e);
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

    fn prepare_residents(&self, slots: &[Arc<Slot>], reconciling: bool) -> Result<Arc<Broker>> {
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
        self.require_ready()
            .and_then(|broker| {
                if !broker.state()?.market_available() {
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
            })
    }

    fn repair_resident_orders(&self, symbols: &HashSet<&str>, broker: &Broker) -> Result<()> {
        // Reuse connection recovery for orders and fills. A missing order
        // need not imply a broken connection or an invalid asset snapshot.
        if !symbols.is_empty()
            && self.ledger.read(|book| {
                if symbols.contains("") {
                    return !account_ready(book) || book.needs_asset_refresh();
                }
                symbols
                    .iter()
                    .any(|s| book.reconciled_position(s).is_none())
            })
        {
            let _slot = self.reserve()?;
            broker.repair_order_gaps(self, |symbol| {
                symbols.contains("") || symbols.contains(symbol)
            })?;
            if self.ledger.read(|b| b.needs_asset_refresh()) {
                broker.assets(None, false)?;
            }
        }
        Ok(())
    }

    fn sync_residents(&self) -> Result<()> {
        let runtime = &self.residents;
        runtime.reap();
        let slots = runtime.slots();
        // Even the last instance has a depth lease to release.
        let before = runtime.revision.load(Ordering::Acquire);
        let symbols = slots
            .iter()
            .filter(|s| s.health().phase == Phase::Reconciling)
            .map(|s| s.spec.symbol.as_str())
            .collect::<HashSet<_>>();
        let broker = if self.conditional.has_active() || slots.iter().any(|s| s.live()) {
            self.prepare_residents(&slots, !symbols.is_empty())?
        } else if let Ok(broker) = self.broker() {
            broker
        } else {
            return Ok(());
        };
        // 保护组不依赖策略的委托修复。先合并订阅，订阅失败时仍要继续核对已发出的委托。
        let revision = self.apply_depth(&mut runtime.subscriptions.lock().unwrap(), false);
        // 迟到的终态或最后一组保护解除也能完成清仓交接，不需要下一次调仓。
        let retiring =
            self.host.has_retiring() && self.config.lock().unwrap()["is_started"] != true;
        if self.host.orders.load(Ordering::Acquire) || retiring {
            let _gate = self.recover_resident_orders(&broker, None)?;
            if retiring && self.execution_frame().execution_id.is_none() {
                self.release_flat_assignments()?;
            }
        }
        let repair = self.repair_resident_orders(&symbols, &broker);
        let revision = revision?;
        if slots.is_empty() {
            return Ok(());
        }
        // Keep the account snapshot and its position in each FIFO atomic with
        // report delivery. No broker access or plugin code under either lock.
        // 接管判断和重新授权必须互斥。锁顺序与条件单发送相同，先条件单、再账本。
        let groups = self.conditional.book.lock().unwrap();
        let book = self.ledger.lock();
        let read_only = broker.host.read_only_orders.lock().unwrap();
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
            if symbol.is_empty() {
                if read_only.check(None).is_err() || !self.host.waiting.lock().unwrap().is_empty() {
                    pending = true;
                    continue;
                }
                if let Some(positions) = account_positions(&book) {
                    slot.restore(
                        book.current_trading_day(),
                        Default::default(),
                        &book.session.active(None, true),
                        positions,
                    );
                } else {
                    pending = true;
                }
                continue;
            }
            if slot.spec.role.decides() && groups.blocks_orders(symbol, self.clock.ms()) {
                // 解除接管时由条件单唤醒，无需在这里轮询。
                continue;
            }
            if self.host.waiting.lock().unwrap().contains_key(symbol) {
                pending = true;
                continue;
            }
            if let Some(position) = book
                .reconciled_position(symbol)
                .filter(|_| read_only.check(Some(symbol)).is_ok())
            {
                let open = book.session.active(Some(symbol), true);
                slot.reconcile(book.current_trading_day(), position, &open);
                continue;
            }
            pending = true;
        }
        if pending {
            repair?;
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
            for slot in self.residents.slots() {
                slot.subscription_error(result.as_ref().err().map(|e| e.message.as_str()));
            }
            if let Err(e) = result {
                // @trace 常驻行情、订阅或账户恢复尚未完成
                trace!(e.message);
            }
        }
    }
}

//! 账户只保管插件授权和基准目标。行情与交易事实始终沿用账户的 Quotes 和 Ledger。
use super::*;
use crate::runtime::{execution::native, Topic};
use axile_storage::resident::{self as store, Binding, Decision, Handoff, Mode};
use serde_json::{json, Map};

pub(in crate::runtime) fn validate_config(
    data: &Map<String, Value>,
    current: &Value,
) -> Result<()> {
    let field = |k: &str| data.get(k).unwrap_or(&current[k]);
    if field("decision").is_null() {
        return Ok(());
    }
    let d = Decision::parse(field("decision")).map_err(|e| Error::invalid(e.to_string()))?;
    d.validate(field("portfolio_id"), field("is_started") == true)
        .map_err(|e| Error::invalid(e.to_string()))?;
    if d.bindings().next().is_none()
        || data.get("is_started") == Some(&Value::Bool(false)) && !data.contains_key("decision")
    {
        return Ok(());
    }
    let broker = field("broker_type").as_str().unwrap_or_default();
    let market = field("market").as_str().unwrap_or_default();
    let (model, _) = crate::broker_registry::algorithm_context(broker, market, vec![])?;
    for (_, binding) in d.bindings() {
        native::validate_resident(
            binding,
            kind(d.mode),
            broker,
            model.as_deref().unwrap_or_default(),
        )?;
    }
    Ok(())
}

pub(super) fn kind(mode: Mode) -> &'static str {
    match mode {
        Mode::Strategy => "strategy",
        Mode::Portfolio => "algorithm",
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Base {
    pub version: String,
    pub target: f64,
    pub long: f64,
    pub short: f64,
    pub sides: Option<(f64, f64)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Assignment {
    pub owner: String,
    pub symbol: String,
    pub plugin: String,
    pub base: Option<Base>,
    #[serde(default)]
    pub retiring: bool,
}

pub(super) struct Entry {
    assignment: Assignment,
    pub(super) slot: Option<Arc<Slot>>,
    failed: Option<Health>,
    error: Option<String>,
}

impl Runtime {
    pub(in crate::runtime) fn stop_for_clear(&self) {
        for entry in self.instances.lock().unwrap().values_mut() {
            entry.assignment.retiring = true;
        }
    }
    pub(super) fn has_retiring(&self) -> bool {
        self.instances
            .lock()
            .unwrap()
            .values()
            .any(|entry| entry.assignment.retiring)
    }
    pub(in crate::runtime) fn disarm(&self) {
        for entry in self.instances.lock().unwrap().values_mut() {
            if let Some(handle) = entry.slot.take() {
                handle.stop();
            }
        }
    }

    pub(super) fn is_generation(&self, a: &Assignment, generation: u64) -> bool {
        self.instances
            .lock()
            .unwrap()
            .get(&a.symbol)
            .filter(|e| !e.assignment.retiring && e.assignment.owner == a.owner)
            .and_then(|e| e.slot.as_ref())
            .is_some_and(|h| h.generation == generation && h.live())
    }

    pub(super) fn collect_failures(&self) {
        let mut failed = Vec::new();
        for entry in self.instances.lock().unwrap().values_mut() {
            if let Some(slot) = entry.slot.take_if(|s| !s.live()) {
                entry.failed = Some(slot.health());
                failed.push(slot);
            }
        }
        for slot in failed {
            slot.report_failure();
        }
    }

    pub(super) fn assignments(&self) -> Vec<Assignment> {
        self.instances
            .lock()
            .unwrap()
            .values()
            .map(|e| e.assignment.clone())
            .collect()
    }
}

impl Account {
    pub(in crate::runtime) fn require_portfolio(&self) -> Result<()> {
        if self.config.lock().unwrap()["decision"]["mode"] == "strategy" {
            return Err(Error::invalid("独立策略账户不受理组合调仓"));
        }
        Ok(())
    }

    pub(in crate::runtime) fn check_handoff(
        &self,
        current: &Value,
        patch: &Value,
        accept: &Value,
    ) -> Result<()> {
        let old = Decision::parse(&current["decision"])?;
        let next = Decision::parse(patch.get("decision").unwrap_or(&current["decision"]))?;
        let handoff = old.handoff(&next, current, patch);
        if matches!(&handoff, Handoff::Contracts(symbols) if symbols.is_empty()) {
            return Ok(());
        }
        // 配置队列和终止锁已经挡住新指令。先收齐旧回执，再释放交接锁查询柜台。
        drop(self.residents.gate.blocking_write());
        if self
            .conditional
            .symbols()
            .iter()
            .any(|s| handoff.includes(s))
        {
            return Err(Error::invalid("仍有生效的条件单，禁止切换交易归属"));
        }
        // 无旧常驻归属时允许离线修正连接配置。提交事务仍会复查保护组和委托。
        if matches!(handoff, Handoff::Account)
            && old.mode == next.mode
            && old.bindings().next().is_none()
            && !self.residents.orders.load(Ordering::Acquire)
        {
            return Ok(());
        }
        if self.plugin.manifest["signal"] == true {
            if self.broker().is_err() {
                self.load_simulation()?;
            }
        } else {
            self.connect(false, false)?;
        }
        let broker = self.require_ready()?;
        self.risk.scoped(self, "order_query", || {
            if let Handoff::Contracts(symbols) = &handoff {
                for symbol in symbols {
                    broker.refresh_orders(Some(symbol), None)?;
                }
                broker.repair_order_gaps(self, |s| handoff.includes(s))?;
                // 交易日和资产基准可信时，局部成交缺口由对应合约核对。
                if !self.ledger.read(|b| b.needs_asset_refresh()) {
                    return Ok(());
                }
            }
            broker.refresh_orders(None, None)?;
            broker.assets(None, false).map(drop)
        })?;
        let _gate = self.recover_resident_orders(&broker, Some(&handoff))?;
        let book = self.ledger.lock();
        let unresolved = || Error::invalid("交接前请核清涉及合约的委托、留单、成交和持仓");
        if book.error().is_some()
            || self
                .residents
                .waiting
                .lock()
                .unwrap()
                .keys()
                .any(|s| handoff.includes(s))
        {
            return Err(unresolved());
        }
        let mut held = BTreeMap::new();
        let mut confirm = |symbol: &str| -> Result<()> {
            let (_, long, short, ..) = book.reconciled_position(symbol).ok_or_else(unresolved)?;
            if long > 0. || short > 0. {
                held.insert(symbol.to_owned(), [long, short]);
            }
            Ok(())
        };
        match &handoff {
            Handoff::Account => {
                broker.check_portfolio_orders(None)?;
                if !book.orders_idle(false) || !book.unknown.is_empty() {
                    return Err(unresolved());
                }
                for symbol in book.held_symbols()? {
                    confirm(&symbol)?;
                }
            }
            Handoff::Contracts(symbols) => {
                for symbol in symbols {
                    broker.check_portfolio_orders(Some(symbol))?;
                    if book.sending_on(symbol) || !book.pending(Some(symbol)).is_empty() {
                        return Err(unresolved());
                    }
                    confirm(symbol)?;
                }
            }
        }
        if !held.is_empty() || !accept.is_null() {
            let confirmed = serde_json::from_value::<BTreeMap<String, [f64; 2]>>(accept.clone())
                .ok()
                .map(|mut positions| {
                    positions.retain(|symbol, _| handoff.includes(symbol));
                    positions
                });
            if confirmed.as_ref() != Some(&held) {
                return Err(Error::invalid(format!(
                    "请确认交接当前多空持仓 {}，不会自动清仓",
                    json!(held)
                )));
            }
        }
        Ok(())
    }

    pub(super) fn new_assignment(
        &self,
        symbol: &str,
        binding: &Binding,
        base: Option<Base>,
    ) -> Result<Assignment> {
        let assignment = Assignment {
            owner: format!("resident-{}", crate::runtime::id()),
            symbol: symbol.into(),
            plugin: binding.plugin.clone(),
            base,
            retiring: false,
        };
        store::assign(
            &self.path,
            self.account_id,
            symbol,
            &assignment.owner,
            &json!(assignment),
        )?;
        Ok(assignment)
    }

    // 调用方持有交接写锁，已进入发送区的回执都已收齐。
    pub(super) fn withdraw_base(&self, a: &Assignment) -> Result<()> {
        if a.retiring {
            return Ok(());
        }
        store::withdraw_base(&self.path, self.account_id, &a.owner)?;
        if let Some(entry) = self.residents.instances.lock().unwrap().get_mut(&a.symbol) {
            entry.assignment.retiring = true;
            if let Some(h) = entry.slot.take() {
                h.stop();
            }
        }
        self.notify(Topic::Basic);
        Ok(())
    }

    pub(super) fn retire_resident(&self, a: &Assignment) -> Result<()> {
        store::retire(&self.path, self.account_id, &a.owner)?;
        if let Some(e) = self.residents.instances.lock().unwrap().remove(&a.symbol) {
            if let Some(h) = e.slot {
                h.stop();
            }
        }
        self.notify(Topic::Basic);
        Ok(())
    }

    pub(in crate::runtime) fn configure_instances(&self) -> Result<()> {
        let config = self.config.lock().unwrap().clone();
        let d = Decision::parse(&config["decision"])?;
        let enabled = config["is_started"] == true;
        d.validate(&config["portfolio_id"], enabled)?;
        let mut saved = BTreeMap::new();
        for row in store::states(&self.path, self.account_id)? {
            let a: Assignment = serde_json::from_value(row["assignment"].clone())?;
            let mut checkpoint: Option<Checkpoint> =
                serde_json::from_value(row["checkpoint"].clone())?;
            if let (Some(c), Some(cutoff)) = (
                &mut checkpoint,
                row["assignment"]["timer_cutoff_us"].as_i64(),
            ) {
                c.expire_through(cutoff);
            }
            if let (Some(c), Some(cutoffs)) =
                (&mut checkpoint, row["assignment"].get("timer_cutoffs"))
            {
                c.timer_cutoffs = serde_json::from_value(cutoffs.clone())?;
            }
            saved.insert(a.symbol.clone(), (a, checkpoint));
        }
        self.residents.instances.lock().unwrap().retain(|s, e| {
            let keep = saved.get(s).is_some_and(|(a, _)| {
                a.owner == e.assignment.owner && a.retiring == e.assignment.retiring
            });
            if !keep || !enabled {
                if let Some(h) = e.slot.take() {
                    h.stop();
                }
            }
            keep
        });
        for (key, b) in d.bindings() {
            let symbol = key.to_owned();
            let binding = b.clone();
            let (assignment, mut checkpoint) = match saved.remove(&symbol) {
                Some((a, c))
                    if a.plugin == binding.plugin
                        && (a.base.is_some() == (d.mode == Mode::Portfolio)) =>
                {
                    (a, c)
                }
                Some(_) => return Err(Error::invalid("常驻授权与配置不一致，需要核对")),
                None if enabled && d.mode == Mode::Strategy => {
                    (self.new_assignment(&symbol, &binding, None)?, None)
                }
                None => continue,
            };
            let mut entries = self.residents.instances.lock().unwrap();
            self.require_active()?;
            if entries.iter().any(|(key, e)| {
                key != &symbol
                    && (key.is_empty() || symbol.is_empty())
                    && e.slot.as_ref().is_some_and(|s| s.live())
            }) {
                return Err(Error::busy("独立策略和组合增强不能同时运行"));
            }
            let entry = entries.entry(symbol.clone()).or_insert_with(|| Entry {
                assignment: assignment.clone(),
                slot: None,
                failed: None,
                error: None,
            });
            if !enabled || assignment.retiring {
                continue;
            }
            if let Some(slot) = &entry.slot {
                if slot.live() {
                    slot.pause(binding.paused)?;
                    continue;
                }
                entry.failed = Some(slot.health());
                entry.slot = None;
            }
            if entry.failed.is_some() {
                if binding.paused {
                    entry.failed = None;
                    entry.error = None;
                }
                continue;
            }
            let role = if d.mode == Mode::Strategy {
                Role::Strategy
            } else {
                Role::Enhancement
            };
            if let Some(c) = checkpoint.as_mut() {
                c.paused = binding.paused;
            }
            let spec = Spec::new(&assignment.owner, &symbol, role);
            let plugin =
                super::plugin::Adapter::new(self.owner.clone(), assignment, binding.clone());
            match self.residents.start(spec, checkpoint, plugin) {
                Ok(h) => {
                    if binding.paused {
                        h.pause(true)?;
                    }
                    entry.slot = Some(h);
                    entry.error = None;
                }
                Err(e) => entry.error = Some(e.message),
            }
        }
        self.residents.refresh();
        self.notify(Topic::Basic);
        Ok(())
    }
}

impl Account {
    /// 面板只读宿主和账本快照，不负责连接、续订行情或触发恢复。
    pub(in crate::runtime) fn resident_view(&self, catalog: bool, recent: bool) -> Result<Value> {
        let config = self.config.lock().unwrap().clone();
        let decision = Decision::parse(&config["decision"])?;
        let waiting = self.residents.waiting.lock().unwrap().clone();
        let mut rows = BTreeMap::new();
        {
            let entries = self.residents.instances.lock().unwrap();
            for (symbol, binding) in decision.bindings() {
                let entry = entries.get(symbol);
                rows.insert(symbol, json!({
                    "symbol": symbol, "plugin": binding.plugin,
                    "owner": entry.map(|e| &e.assignment.owner),
                    "base": entry.and_then(|e| e.assignment.base.as_ref()),
                    "health": entry.and_then(|e| e.slot.as_ref().map(|s|s.health()).or_else(||e.failed.clone())),
                    "error": waiting.get(symbol).map(String::as_str).or_else(|| entry.and_then(|e| {
                        match (e.assignment.retiring, e.assignment.base.is_some()) {
                            (true, true) => Some("原增强已撤权，等待组合核清保护并接回合约"),
                            (true, false) => Some("策略已停止，保留原归属核对委托和持仓"),
                            _ => e.error.as_deref(),
                        }
                    })),
                }));
            }
        }
        let mut held = BTreeMap::new();
        let ready = {
            let book = self.ledger.lock();
            for (symbol, row) in &mut rows {
                if decision.mode == Mode::Strategy {
                    continue;
                }
                if let Some((net, long, short, free_long, free_short)) =
                    book.reconciled_position(symbol)
                {
                    row["position"] = json!({"net": net,"long": long,"short": short,
                                            "free_long": free_long,"free_short": free_short});
                    if let Some(base) = row["base"]["target"].as_f64() {
                        row["deviation"] = json!(net - base);
                    }
                }
            }
            // 未核清的合约不能按零仓展示。已核清的数量仍可用于局部交接。
            let mut complete = book.complete() && book.error().is_none() && book.readable(None);
            for symbol in book
                .symbols()
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>()
            {
                match book.reconciled_position(symbol) {
                    Some((_, long, short, ..)) if long > 0. || short > 0. => {
                        held.insert(symbol.to_owned(), [long, short]);
                    }
                    None => complete = false,
                    _ => {}
                }
            }
            complete
        };
        let mut result = json!({"decision":decision,"is_started":config["is_started"],
            "instances":rows.into_values().collect::<Vec<_>>(), "waiting":waiting,
            "held":null});
        if ready || !held.is_empty() {
            result[if ready { "held" } else { "partial_held" }] = json!(held);
        }
        if catalog {
            let broker = self.plugin.id();
            let market = config["market"].as_str().unwrap_or_default();
            let plugins = crate::broker_registry::algorithm_context(broker, market, vec![])
                .and_then(|(model, _)| {
                    native::resident_catalog(broker, model.as_deref().unwrap_or_default())
                });
            match plugins {
                Ok(list) => result["catalog"] = json!(list),
                Err(e) => result["catalog_error"] = json!(e.message),
            }
        }
        if recent {
            result["orders"] = json!(store::history(&self.path, self.account_id, None)?);
        }
        Ok(result)
    }
}

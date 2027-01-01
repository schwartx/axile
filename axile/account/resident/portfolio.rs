//! 组合只发布定量后的基准。做 T 的浮动仓位不进入下一轮基准差额。
use super::{
    host::{Assignment, Base},
    *,
};
use crate::runtime::execution::driver::Run;
use axile_accounting::engine::{Candidate, Summary};
use axile_accounting::execution::same;
use axile_storage::resident::{Decision, Handoff, Mode};
use serde_json::json;
use std::collections::HashSet;

impl Account {
    pub(in crate::runtime) fn enhanced_symbols(&self) -> Vec<String> {
        self.residents
            .assignments()
            .into_iter()
            .filter(|a| a.base.is_some())
            .map(|a| a.symbol)
            .collect()
    }

    // 整户清仓和停用后的首轮执行在旧单扫描之前取回全部常驻委托。
    pub(in crate::runtime) fn prepare_portfolio(&self, clear: bool) -> Result<()> {
        let _gate =
            self.recover_resident_orders(self.require_ready()?.as_ref(), Some(&Handoff::Account))?;
        if !self.residents.waiting.lock().unwrap().is_empty() {
            return Err(Error::unavailable("仍有未核清的常驻委托，不能开始调仓"));
        }
        if clear {
            return self.preserve_portfolio_orders(&[], true);
        }
        let enabled = self.config.lock().unwrap()["is_started"] == true;
        let protected = self.conditional.resident_symbols();
        let mut owners = Vec::new();
        for a in self.residents.assignments() {
            if !enabled && (a.base.is_none() || !protected.contains(&a.symbol)) {
                self.retire_resident(&a)?;
                continue;
            }
            if !enabled {
                self.withdraw_base(&a)?;
            }
            owners.push(a.owner);
        }
        self.preserve_portfolio_orders(&owners, false)
    }

    // 清仓执行和保护组分开收尾。只要还有保护、待确认委托或仓位，就保留原归属供核单和接管。
    pub(in crate::runtime) fn retire_cleared_assignments(&self) -> Result<()> {
        let _gate = self.residents.gate.blocking_write();
        self.restore_resident_orders(&Handoff::Account)?;
        self.release_flat_assignments()
    }

    // 调用方在交接写锁内已按最新账本核过旧委托。
    pub(super) fn release_flat_assignments(&self) -> Result<()> {
        if self.config.lock().unwrap()["is_started"] == true || !self.residents.has_retiring() {
            return Ok(());
        }
        let Ok(broker) = self.require_ready() else {
            return Ok(());
        };
        let protected = self.conditional.resident_symbols();
        for a in self
            .residents
            .assignments()
            .into_iter()
            .filter(|a| a.retiring)
        {
            let s = &a.symbol;
            if a.base.is_none() {
                if protected.is_empty()
                    && self.residents.waiting.lock().unwrap().is_empty()
                    && broker.check_portfolio_orders(None).is_ok()
                    && self.ledger.read(|b| {
                        b.complete()
                            && b.error().is_none()
                            && b.held_symbols().is_ok_and(|v| v.is_empty())
                            && b.orders_idle(false)
                            && b.unknown.is_empty()
                            && b.pending_fill_keys().next().is_none()
                    })
                {
                    self.retire_resident(&a)?;
                }
                continue;
            }
            if protected.contains(s) || self.residents.waiting.lock().unwrap().contains_key(s) {
                continue;
            }
            if broker
                .settled_holdings(&self.ledger.lock(), s)
                .is_some_and(|(l, r)| same(l, 0.) && same(r, 0.))
            {
                self.retire_resident(&a)?;
            }
        }
        Ok(())
    }

    // 在冻结输入后、全闭市返回前撤权。余单留待开市后由 Driver 核对和接管。
    pub(in crate::runtime) fn retire_closed_bases(&self, exits: &HashSet<String>) -> Result<()> {
        if exits.is_empty() {
            return Ok(());
        }
        let _gate = self.residents.gate.blocking_write();
        let protected = self.conditional.resident_symbols();
        for a in self.residents.assignments() {
            if a.base.is_some() && exits.contains(&a.symbol) {
                if protected.contains(&a.symbol) {
                    self.withdraw_base(&a)?;
                } else {
                    self.retire_resident(&a)?;
                }
            }
        }
        Ok(())
    }

    pub(in crate::runtime) async fn route_bases(
        &self,
        run: &Run,
        candidates: &[Candidate],
    ) -> Result<HashSet<String>> {
        // 等待旧回执时也可能发生条件单接管，拿到交接权再读取本轮接管集合。
        let _gate = self.residents.gate.write().await;
        let taken = self.protection_takeovers(&run.key)?;
        let entries = self.residents.assignments();
        let continuing = |symbol: &str| entries.iter().find(|a| a.symbol == symbol);
        let protected = self.conditional.resident_symbols();
        if run.inputs.trigger == "empty_positions" || entries.is_empty() && protected.is_empty() {
            return Ok(taken);
        }
        for (symbol, weight, risk, closed) in candidates {
            if *closed {
                continue;
            }
            let target = run.engine.driver().base_target(symbol);
            if let Some(a) = continuing(symbol) {
                let Some(base) = &a.base else {
                    continue;
                };
                if !a.retiring
                    && !risk
                    && target
                        .is_some_and(|(net, sides)| same(base.target, net) && base.sides == sides)
                {
                    run.engine
                        .driver()
                        .retain_base(&self.ledger.lock(), symbol)?;
                    continue;
                }
                if target.is_none() && !risk && !same(*weight, 0.) {
                    continue;
                }
                if !protected.contains(symbol) {
                    self.retire_resident(a)?;
                    run.engine.driver().reclaim(&mut self.ledger.lock(), symbol);
                    continue;
                }
                self.withdraw_base(a)?;
                if !taken.contains(symbol) && self.reclaim_protected_base(run, a, base)? {
                    continue;
                }
            }
            if protected.contains(symbol) {
                run.engine.driver().defer_base(
                    symbol,
                    "原保护正在接管或归属、成交尚未核清，保留保护并暂停本合约调仓",
                );
            }
        }
        Ok(taken)
    }

    // 第一次定量只发起撤单扫描。第二次定量按刷新后的实际持仓交还增量，不能再次发起扫描。
    fn reclaim_protected_base(&self, run: &Run, a: &Assignment, base: &Base) -> Result<bool> {
        let symbol = &a.symbol;
        let planned = run.engine.driver().can_accept_base(symbol);
        if !planned || !self.can_reclaim_protection(symbol, &a.owner) {
            return Ok(false);
        }
        if run.engine.driver().reclaim(&mut self.ledger.lock(), symbol) {
            return Ok(true);
        }
        if !self.release_base_protection(symbol, &a.owner, base.target, &run.key)? {
            return Ok(false);
        }
        self.retire_resident(a)?;
        Ok(true)
    }

    // 调用柜台前不占保护组写锁。拿锁后只在本地核对接管和冻结的多空数，直到结果事务结束。
    pub(in crate::runtime) fn prepare_base_commit(
        &self,
        request: &mut Value,
    ) -> Result<Option<std::sync::MutexGuard<'_, ()>>> {
        if !request["resident_bases"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty())
        {
            return Ok(None);
        }
        let run = request["execution_id"]
            .as_str()
            .ok_or_else(|| Error::invalid("底仓缺少执行编号"))?
            .to_owned();
        let bases = request["resident_bases"].as_array_mut().unwrap();
        let generation = self.generation.load(Ordering::Acquire);
        let Ok(broker) = self.require_ready() else {
            bases.clear();
            return Ok(None);
        };
        let guard = self.guard_base_publication(&run, bases)?;
        let book = self.ledger.lock();
        if generation != self.generation.load(Ordering::Acquire) {
            bases.clear();
            return Ok(None);
        }
        bases.retain(|a| {
            let Some(symbol) = a["symbol"].as_str() else {
                return false;
            };
            let base = &a["base"];
            broker
                .settled_holdings(&book, symbol)
                .is_some_and(|(l, s)| {
                    base["long"].as_f64().is_some_and(|n| same(n, l))
                        && base["short"].as_f64().is_some_and(|n| same(n, s))
                })
        });
        Ok((!bases.is_empty()).then_some(guard))
    }

    pub(in crate::runtime) fn stage_bases(
        &self,
        run: &Run,
        summary: &Summary,
        execution: &str,
    ) -> Result<Vec<Value>> {
        let config = self.config.lock().unwrap().clone();
        if config["is_started"] != true || summary.unavailable {
            return Ok(Vec::new());
        }
        let d = Decision::parse(&config["decision"])?;
        if d.mode != Mode::Portfolio || d.instances.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for (row, _, _) in &summary.rows {
            let symbol = &row.0;
            if !matches!(row.1, "NOOP" | "SUCCEEDED") || row.3.is_some() {
                continue;
            }
            let Some(binding) = d.instances.get(symbol) else {
                continue;
            };
            let Some((target, sides)) = run.engine.driver().base_target(symbol) else {
                continue;
            };
            if same(target, 0.) {
                continue;
            }
            let book = self.ledger.lock();
            let Some((net, long, short, ..)) = book.reconciled_position(symbol) else {
                continue;
            };
            if book.session.has_active(symbol)
                || book.sending_on(symbol)
                || !same(net, target)
                || sides.is_some_and(|(l, s)| !same(l, long) || !same(s, short))
            {
                continue;
            }
            let assignment = Assignment {
                owner: format!("resident-{}", crate::runtime::id()),
                symbol: symbol.clone(),
                plugin: binding.plugin.clone(),
                retiring: false,
                base: Some(Base {
                    version: execution.into(),
                    target,
                    long,
                    short,
                    sides,
                }),
            };
            out.push(json!(assignment));
        }
        Ok(out)
    }
}

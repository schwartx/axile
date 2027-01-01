use super::{Account, Error, Result, Slot};
use crate::runtime::{broker::Broker, Topic};
use axile_accounting::{resident::Key, session::OrderMetadata};
use axile_storage::resident as store;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::atomic::Ordering,
};
use tokio::sync::RwLockWriteGuard;

impl Account {
    // 交接调用方已独占账户操作槽。查询时放开写锁，返回前在同一把锁下重新认领。
    pub(super) fn recover_resident_orders(
        &self,
        broker: &Broker,
        scope: &store::Handoff,
    ) -> Result<RwLockWriteGuard<'_, ()>> {
        let mut gate = self.residents.gate.blocking_write();
        let missing = self.restore_resident_orders(scope)?;
        if !missing.is_empty() {
            drop(gate);
            self.risk.scoped(self, "order_query", || {
                broker.reconcile_orders(self, missing)
            })?;
            gate = self.residents.gate.blocking_write();
            self.restore_resident_orders(scope)?;
        }
        Ok(gate)
    }

    // 一次维护只补查一次同一委托。先认领已知订单，再合并账本缺口和本地缺单。
    pub(super) fn repair_resident_orders(
        &self,
        recovering: &[&Slot],
        broker: &Broker,
        retiring: bool,
    ) -> Result<bool> {
        let claim = || {
            let _gate = self
                .residents
                .gate
                .try_write()
                .map_err(|_| Error::busy("等待常驻委托回执"))?;
            let missing = self.restore_resident_orders(&store::Handoff::Account)?;
            if retiring && self.execution_frame().execution_id.is_none() {
                self.release_flat_assignments()?;
            }
            Ok::<_, Error>(missing)
        };
        let active = retiring || self.residents.orders.load(Ordering::Acquire);
        let mut keys = if active { claim()? } else { BTreeSet::new() };
        let reclaim = !keys.is_empty();
        let generation = self.generation.load(Ordering::Acquire);
        let protected = self.protection_keys(&mut keys);
        let restore = protected.values().any(Option::is_some);
        let watching = !protected.is_empty();
        let refresh = (!recovering.is_empty() || watching)
            && self.ledger.read(|book| {
                keys.extend(book.order_gaps(|k| {
                    protected.contains_key(k) || recovering.iter().any(|s| s.assignment.accepts(k))
                }));
                book.needs_asset_refresh()
            });
        if keys.is_empty() && !refresh && !restore {
            return Ok(false);
        }
        // 正在调仓时仍允许已核清的合约恢复。缺单合约由 waiting 和账本继续阻断。
        let _slot = match self.reserve() {
            Ok(slot) => slot,
            Err(_) if !recovering.is_empty() => return Ok(true),
            Err(e) => return Err(e),
        };
        self.risk.scoped(self, "order_query", || {
            if restore && !self.ledger.read(|b| b.complete()) {
                broker.refresh_orders(None, None)?;
            }
            let mut failed = broker.reconcile_orders(self, keys)?;
            if reclaim {
                claim()?;
            }
            broker.refresh_reconciled_assets(self, restore)?;
            if restore {
                failed.extend(self.residents.waiting.lock().unwrap().clone());
                self.resume_protection(protected, failed, generation)?;
            }
            Ok(())
        })?;
        // 已发出的撤单即使没有终态推送，也由账户统一唤醒下一次核对。
        Ok(watching)
    }

    pub(super) fn restore_resident_orders(&self, scope: &store::Handoff) -> Result<BTreeSet<Key>> {
        let mut missing = BTreeSet::new();
        if !self.residents.orders.load(Ordering::Acquire) {
            return Ok(missing);
        }
        self.recover_protection_receipts()?;
        let mut waiting = BTreeMap::new();
        let mut live = false;
        for row in store::live_orders(&self.path, self.account_id)? {
            if !scope.includes(row["symbol"].as_str().unwrap_or_default()) {
                live = true;
                continue;
            }
            match self.recover_one(&row, &mut missing) {
                Ok(active) => live |= active,
                Err(e) => {
                    live = true;
                    waiting.insert(
                        row["symbol"].as_str().unwrap_or_default().to_owned(),
                        e.message,
                    );
                }
            }
        }
        self.residents.orders.store(live, Ordering::Release);
        let mut old = self.residents.waiting.lock().unwrap();
        // 局部交接不改变其他合约的认领和阻断状态。
        waiting.extend(
            old.iter()
                .filter(|(s, _)| !scope.includes(s))
                .map(|(s, reason)| (s.clone(), reason.clone())),
        );
        if *old != waiting {
            let blocked = waiting
                .keys()
                .filter(|s| !old.contains_key(*s))
                .cloned()
                .collect::<Vec<_>>();
            *old = waiting;
            drop(old);
            for symbol in blocked {
                self.residents
                    .publish(&symbol, super::Event::Position(None));
            }
            self.residents.refresh();
            self.notify(Topic::Basic);
        }
        Ok(missing)
    }

    // 只认发送前持久化的柜台编号，不靠价格、方向或时间猜单。
    fn recover_one(&self, row: &Value, missing: &mut BTreeSet<Key>) -> Result<bool> {
        let get = |k: &str| {
            row[k].as_str().filter(|s| !s.is_empty()).ok_or_else(|| {
                Error::unavailable(format!("常驻委托缺少 {k}，发送结果待核对，禁止重报"))
            })
        };
        let (symbol, owner, intent, id) = (
            get("symbol")?,
            get("owner")?,
            get("intent")?,
            get("order_id")?,
        );
        let key = (symbol.to_owned(), id.to_owned());
        let request = &row["request"];
        let side = super::trading::side(request["side"].as_str().unwrap_or_default())?;
        let quantity = request["quantity"]
            .as_f64()
            .ok_or_else(|| Error::invalid("委托量缺失"))?;
        let cost = request["unit_cost"]
            .as_f64()
            .ok_or_else(|| Error::invalid("开仓资金依据缺失"))?;
        let day = row["day"].as_str().unwrap_or_default();
        let done = {
            let mut book = self.ledger.lock();
            let Some(order) = book.session.present(&key) else {
                missing.insert(key);
                return Err(Error::unavailable(format!("未查到常驻委托 {id}，禁止重报")));
            };
            let actual = if order.info.trading_day.is_empty() {
                book.current_trading_day()
            } else {
                &order.info.trading_day
            };
            if !day.is_empty() && actual != day {
                return Err(Error::unavailable(format!(
                    "委托 {id} 的交易日不一致，禁止跨日认领"
                )));
            }
            drop(order);
            if book.managed_owner(&key) != Some(owner) {
                book.restore_managed(&key, owner, side, quantity, cost)?;
                book.remember_metadata(
                    key.clone(),
                    OrderMetadata {
                        leg: None,
                        execution_id: Some(owner.into()),
                        intent_id: Some(intent.into()),
                        parent_order_id: None,
                        position_side: None,
                        context: (symbol.into(), request.to_string()),
                    },
                );
                self.ledger.publish_trades(&mut book)?;
            }
            book.account.order_ready(&key)
        };
        if done || row["state"] != "working" {
            store::receipt(
                &self.path,
                self.account_id,
                owner,
                intent,
                Some(id),
                if done { "terminal" } else { "working" },
                None,
                false,
            )?;
            self.notify(Topic::Basic);
        }
        Ok(!done)
    }
}

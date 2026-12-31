use super::{Account, Error, Result};
use crate::runtime::{broker::Broker, Topic};
use axile_accounting::{resident::Key, session::OrderMetadata};
use axile_storage::resident as store;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    sync::{atomic::Ordering, RwLockWriteGuard},
};

impl Account {
    // 只在读取当前持久化意图和认领账本委托时排斥发送。补查期间允许其他合约继续报撤单。
    // 返回的写锁让调仓可以在同一个快照上确认交接。
    pub(super) fn recover_resident_orders(
        &self,
        broker: &Broker,
        handoff: Option<&store::Handoff>,
    ) -> Result<RwLockWriteGuard<'_, ()>> {
        let background = handoff.is_none();
        let scope = handoff.unwrap_or(&store::Handoff::Account);
        let lock = || {
            if background {
                self.host
                    .gate
                    .try_write()
                    .map_err(|_| Error::busy("等待常驻委托回执"))
            } else {
                Ok(self.host.gate.write().unwrap())
            }
        };
        let gate = lock()?;
        let missing = self.restore_resident_orders(scope)?;
        if missing.is_empty() {
            return Ok(gate);
        }
        // 配置交接和调仓已占用账户操作槽。后台查询不借用正在执行的调仓会话。
        let _slot = if background {
            let Ok(slot) = self.reserve() else {
                // 仍让其他已核清的合约完成恢复。缺单合约保留在 waiting 中，下轮再查。
                return Ok(gate);
            };
            Some(slot)
        } else {
            None
        };
        drop(gate);
        self.risk.scoped(self, "order_query", || {
            for key in missing {
                if let Err(e) = broker
                    .reconcile_order(&key, None)
                    .and_then(|_| broker.repair_order_trades(&key, None))
                {
                    // @trace 常驻委托补查未完成，按最新账本逐合约判断
                    trace!(symbol = key.0, order = key.1, e.message);
                }
            }
            Ok(())
        })?;
        let gate = lock()?;
        // 查询期间可能有新的委托、终态回报或交易日切换。不得按旧列表覆盖等待状态。
        self.restore_resident_orders(scope)?;
        Ok(gate)
    }

    fn restore_resident_orders(&self, scope: &store::Handoff) -> Result<Vec<Key>> {
        let mut missing = Vec::new();
        if !self.host.orders.load(Ordering::Acquire) {
            return Ok(missing);
        }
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
        self.host.orders.store(live, Ordering::Release);
        let mut old = self.host.waiting.lock().unwrap();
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
    fn recover_one(&self, row: &Value, missing: &mut Vec<Key>) -> Result<bool> {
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
        let side = super::trading::side(&request["side"])?;
        let quantity = request["quantity"]
            .as_f64()
            .ok_or_else(|| Error::invalid("委托量缺失"))?;
        let cost = request["unit_cost"]
            .as_f64()
            .ok_or_else(|| Error::invalid("开仓资金依据缺失"))?;
        let day = row["day"].as_str().unwrap_or_default();
        let done = {
            let mut book = self.ledger.lock();
            let Some(order) = book.order(&key) else {
                missing.push(key);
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
            )?;
            self.notify(Topic::Basic);
        }
        Ok(!done)
    }
}

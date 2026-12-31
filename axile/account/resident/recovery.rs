use super::{Account, Error, Result};
use crate::runtime::{broker::Broker, Topic};
use axile_accounting::session::OrderMetadata;
use axile_storage::resident as store;
use serde_json::Value;
use std::{collections::BTreeMap, sync::atomic::Ordering};

impl Account {
    // 调用方持有交接写锁。恢复只认发送前持久化的柜台编号，不靠价格、方向或时间猜单。
    pub(in crate::runtime) fn recover_resident_orders(
        &self,
        broker: &Broker,
        query: bool,
    ) -> Result<()> {
        if !self.host.orders.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut waiting = BTreeMap::new();
        let mut live = false;
        for row in store::live_orders(&self.path, self.account_id)? {
            match self.recover_one(broker, &row, query) {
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
        if *old != waiting {
            *old = waiting;
            self.notify(Topic::Basic);
        }
        Ok(())
    }

    fn recover_one(&self, b: &Broker, row: &Value, query: bool) -> Result<bool> {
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
        let missing = self.ledger.read(|book| book.order(&key).is_none());
        if query && missing {
            self.risk.scoped(self, "order_query", || {
                b.reconcile_order(&key, None)?;
                b.repair_order_trades(&key, None)
            })?;
        }
        let done = {
            let mut book = self.ledger.lock();
            let order = book
                .order(&key)
                .ok_or_else(|| Error::unavailable(format!("未查到常驻委托 {id}，禁止重报")))?;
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

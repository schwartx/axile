//! 人工操作与策略共享额度和账本。提交成功只表示已发出，终态以委托回报为准。
use super::{db, pb, Account, Broker, Error, Result, Topic};
use axile_accounting::{
    activity::{self, OrderRow},
    resident::{Key, Resident},
};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    sync::atomic::Ordering,
};

mod activity_view;

#[derive(Default)]
pub(super) struct Cancellations {
    commands: HashMap<String, usize>,
    receipts: Vec<Value>,
}

impl Cancellations {
    fn settle(&mut self, instance: &str, ledger: &Resident) {
        for row in self.receipts.iter_mut().filter(|r| pending(r)) {
            let key = order_key(row);
            if let Some(terminal) = ledger.terminal_order(&key) {
                row["state"] = json!("terminal");
                row["message"] = json!(format!("订单实际状态：{}", terminal.1 .4));
                row["order"] = public_order(&terminal, None);
            } else if let Some(reason) = ledger.cancel_rejection(&format!(
                "{instance}:{}",
                row["request_id"].as_str().unwrap()
            )) {
                row["state"] = json!("failed");
                row["message"] = json!(reason);
                if let Some(order) = ledger.order(&key) {
                    row["order"] = public_order(&order, None);
                }
            }
        }
    }

    fn pending_request(&self, symbol: &str, order_id: &str) -> Option<usize> {
        self.receipts
            .iter()
            .position(|r| pending(r) && r["symbol"] == symbol && r["order_id"] == order_id)
    }
}

fn order_key(data: &Value) -> Key {
    (
        data["symbol"].as_str().unwrap().into(),
        data["order_id"].as_str().unwrap().into(),
    )
}
fn pending(data: &Value) -> bool {
    !matches!(data["state"].as_str(), Some("terminal" | "failed"))
}
fn optional(s: &str) -> Option<&str> {
    (!s.is_empty()).then_some(s)
}

fn public_order(
    (
        (symbol, order_id),
        (direction, kind, volume, price, status, filled, avg, created, updated),
        info,
        raw,
    ): &OrderRow,
    execution: Option<String>,
) -> Value {
    let mut identity = json!({"exchange_id":info.exchange_id,"trading_day":info.trading_day,"client_order_id":info.client_order_id,
        "exchange_order_id":info.exchange_order_id,"native_symbol":info.native_symbol});
    if let Some(fields) = &info.native_identity {
        for (name, value) in fields {
            identity[name] = json!(value);
        }
    }
    identity.as_object_mut().unwrap().retain(|_, v| v != "");
    let priced = *filled > 0. && avg.is_finite() && *avg > 0.;
    json!({"raw":raw.for_display(),"position_side":optional(&info.position_side),"avg_price":priced.then_some(avg),
        "avg_price_source":priced.then_some(if info.avg_from_trades {"trades"}else{"native"}),
        "order_id":order_id,"symbol":symbol,"direction":direction,"offset":optional(&info.offset),
        "order_type":kind,"price":price,"volume":volume,"filled_volume":filled,"remaining_volume":(volume-filled).max(0.),
        "status":status,"create_time":optional(created),"execution_id":execution,"native_identity":identity,
        "uncertain":!activity::active(status) && !activity::terminal(status),
        "update_time":info.native_identity.is_none().then_some(updated),"reason":optional(&info.last_msg)})
}

impl Account {
    fn session_id(&self) -> String {
        format!(
            "{}:{}",
            self.instance,
            self.generation.load(Ordering::Acquire)
        )
    }

    fn link_orders(&self, rows: &mut [Value]) -> Result<()> {
        let identities: HashSet<Key> = rows
            .iter()
            .filter(|o| o["execution_id"].is_null())
            .map(order_key)
            .collect();
        if identities.is_empty() {
            return Ok(());
        }
        let links = db::order_execution_links(
            &self.path,
            &json!({"account_id":self.account_id,"identities":identities}),
        )?;
        let links: HashMap<_, _> = links
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                (
                    (row[0].as_str().unwrap(), row[1].as_str().unwrap()),
                    &row[2],
                )
            })
            .collect();
        for row in rows {
            let key = (
                row["symbol"].as_str().unwrap(),
                row["order_id"].as_str().unwrap(),
            );
            if row["execution_id"].is_null() {
                if let Some(id) = links.get(&key) {
                    row["execution_id"] = (*id).clone();
                }
            }
        }
        Ok(())
    }

    // 部分柜台只回传委托键。同一会话每笔委托最多有一个待确认的手工撤单。
    pub(super) fn pending_cancel_id(&self, symbol: &str, order_id: &str) -> Option<String> {
        let commands = self.cancellations.lock().unwrap();
        let i = commands.pending_request(symbol, order_id)?;
        Some(format!(
            "{}:{}",
            self.session_id(),
            commands.receipts[i]["request_id"].as_str()?
        ))
    }

    pub(super) fn current_orders(&self) -> Result<Value> {
        let mut commands = self.cancellations.lock().unwrap();
        let instance = self.session_id();
        let (orders, _, mut complete, error, version, sampled) = self.ledger.read(|book| {
            commands.settle(&instance, book);
            book.order_snapshot(false)
        });
        // 历史回执留作幂等判定。页面只显示最近 50 条，较早的未决请求仍影响完整性。
        let (older, recent) = commands
            .receipts
            .split_at(commands.receipts.len().saturating_sub(50));
        let mut items: Vec<_> = older
            .iter()
            .filter(|r| pending(r))
            .chain(recent)
            .cloned()
            .collect();
        drop(commands);
        let mut active: HashMap<_, _> = orders
            .into_iter()
            .map(|(o, execution)| (o.0.clone(), public_order(&o, execution)))
            .collect();
        for row in items.iter_mut().filter(|r| pending(r)) {
            let key = order_key(row);
            if let Some(order) = active.get(&key) {
                row["order"] = order.clone();
            } else {
                complete = false;
                row["state"] = json!("unknown");
                row["message"] = json!("未查询到订单终态，撤单结果待确认");
                let mut uncertain = row["order"].clone();
                if !uncertain.is_null() {
                    uncertain["uncertain"] = json!(true);
                    active.insert(key, uncertain);
                }
            }
        }
        let mut rows: Vec<_> = active.into_values().collect();
        rows.sort_by(|a, b| {
            b["create_time"]
                .as_str()
                .cmp(&a["create_time"].as_str())
                .then_with(|| b["order_id"].as_str().cmp(&a["order_id"].as_str()))
        });
        self.link_orders(&mut rows)?;
        Ok(
            json!({"data":rows,"count":complete.then_some(rows.len()),"complete":complete,"instance_id":instance,
            "sampled_at":sampled,"version":version,"error":error,"cancellations":&items[items.len().saturating_sub(50)..]}),
        )
    }

    fn verify_orders(&self, broker: &Broker) -> Result<()> {
        broker.refresh_orders(None, None)?;
        let tracked: Vec<_> = {
            let mut commands = self.cancellations.lock().unwrap();
            let book = self.ledger.lock();
            commands.settle(&self.session_id(), &book);
            commands
                .receipts
                .iter()
                .filter(|r| pending(r))
                .map(order_key)
                .filter(|key| book.session.missing(key) || book.session.get(key).is_none())
                .collect()
        };
        for key in tracked {
            if broker.reconcile_order(&key, None).is_err() {
                eprintln!("撤单终态待核实 {key:?}");
            }
        }
        self.notify(Topic::Orders);
        Ok(())
    }

    fn send_cancel(&self, key: &Key, event: &str) -> Result<(&'static str, &'static str, Value)> {
        let broker = self.require_ready()?;
        self.risk.scoped(self, "manual_cancel", || {
            if !self.ledger.read(|ledger| ledger.complete()) {
                broker.refresh_orders(None, None)?;
            }
            let mut order = self.ledger.lock().order(key);
            if order.is_none() {
                broker.reconcile_order(key, None)?;
                order = self.ledger.lock().order(key);
            }
            let Some(order) = order else {
                return Ok((
                    "failed",
                    "未找到当前委托，订单状态待确认；未提交撤单",
                    Value::Null,
                ));
            };
            let mut before = || {
                let book = self.ledger.lock();
                if book.complete()
                    && !book.session.missing(key)
                    && book
                        .session
                        .get(key)
                        .is_some_and(|o| activity::active(&o.fields.4))
                {
                    Ok(())
                } else {
                    Err(Error::unavailable("等待撤单期间原单已结束或状态待核对"))
                }
            };
            let (state, message) = if activity::terminal(&order.1 .4) {
                ("terminal", "订单已结束，未提交撤单")
            } else if !activity::active(&order.1 .4) {
                ("failed", "订单状态未知，未提交撤单")
            } else {
                broker.cancel_order(key, Some(event), None, &mut before)?;
                ("submitted", "撤单请求已提交，等待实际回报")
            };
            Ok((state, message, public_order(&order, None)))
        })
    }

    pub(super) fn cancel_order(&self, request: pb::CancelRequest) -> Result<Value> {
        self.current()?;
        let order = request.order.unwrap_or_default();
        let id = request.command_id;
        for (value, limit) in [(&id, 100), (&order.symbol, 100), (&order.order_id, 200)] {
            if value.is_empty() || value.chars().count() > limit {
                return Err(Error::invalid("无效的撤单标识"));
            }
        }
        let key = (order.symbol, order.order_id);
        let _resources = self.resources.lock().unwrap();
        let mut commands = self.cancellations.lock().unwrap();
        if request.instance_id != self.session_id() {
            return Err(Error::invalid("委托会话已变化"));
        }
        commands.settle(&request.instance_id, &self.ledger.lock());
        if let Some(i) = commands.commands.get(&id) {
            let receipt = &commands.receipts[*i];
            if key != order_key(receipt) {
                return Err(Error::invalid("同一请求标识不能用于不同订单"));
            }
            return Ok(receipt.clone());
        }
        if let Some(i) = commands.pending_request(&key.0, &key.1) {
            commands.commands.insert(id, i);
            return Ok(commands.receipts[i].clone());
        }
        // 先占用命令标识，再向柜台报撤。网络断开不释放标识。
        let index = commands.receipts.len();
        commands.commands.insert(id.clone(), index);
        commands.receipts.push(
            json!({"request_id":id,"symbol":key.0,"order_id":key.1,"requested_at":self.clock.now(),
            "state":"submitting","message":"正在提交撤单请求","order":null}),
        );
        drop(commands);
        let (state, message, order) = match self
            .send_cancel(&key, &format!("{}:{id}", request.instance_id))
        {
            Ok((state, message, order)) => (state, message.to_string(), order),
            Err(e) if e.details["cancel_unknown"] == true || e.code == tonic::Code::Internal => {
                ("unknown", "撤单结果待确认，未自动重发".into(), Value::Null)
            }
            Err(e) => ("failed", e.message, Value::Null),
        };
        let mut commands = self.cancellations.lock().unwrap();
        // 柜台回报可能先于撤单调用返回。终态或明确拒绝优先于发送结果。
        commands.settle(&request.instance_id, &self.ledger.lock());
        let row = &mut commands.receipts[index];
        if pending(row) {
            row["state"] = json!(state);
            row["message"] = json!(message);
        }
        if row["order"].is_null() {
            row["order"] = order;
        }
        self.notify(Topic::Orders);
        Ok(row.clone())
    }

    fn balances(&self, assets: bool, flows: bool) -> Result<String> {
        if flows && self.plugin.descriptor()["cash_flow_sync"] != true {
            return Err(Error::unsupported("该交易接口暂不支持流水同步，请手工录入"));
        }
        if assets {
            let data = self.with_query(|broker| broker.assets(None, false))?;
            db::asset_snapshot_write(
                &self.path,
                &json!({"account_id":self.account_id,"created_at":self.clock.now(),"account_assets":super::ledger::snapshot::basis_json(&data)}),
            )?;
        }
        if !flows {
            return Ok(String::new());
        }
        let result = self
            .with_query(|broker| broker.query("cash_flows", Value::Null))
            .and_then(|response| {
                let request = json!({"op":"sync","account_id":self.account_id,"rows":response.value,
                    "now":self.clock.now(),"config_key":self.key});
                Ok(db::cash_flows(&self.path, &request)?)
            });
        match result {
            Ok(_) => Ok("updated".into()),
            Err(e) if assets => {
                eprintln!("资产已刷新，流水同步失败 {e}");
                Ok("failed".into())
            }
            Err(e) => Err(e),
        }
    }

    pub(super) fn sync(&self, request: pb::SyncRequest) -> Result<pb::SyncResult> {
        use pb::Fact::*;
        let symbol = &request.symbol;
        let facts: HashSet<_> = request
            .facts
            .into_iter()
            .map(|f| pb::Fact::try_from(f).unwrap_or_default())
            .collect();
        let (assets, flows, open, orders, trades) = (
            facts.contains(&Assets),
            facts.contains(&CashFlows),
            facts.contains(&OpenOrders),
            facts.contains(&Orders),
            facts.contains(&Trades),
        );
        if facts.is_empty()
            || facts.contains(&Unspecified)
            || (!symbol.is_empty() && (open || assets || flows || !valid_symbol(symbol)))
        {
            return Err(Error::invalid("无效的同步范围"));
        }
        let mut result = pb::SyncResult::default();
        if assets || flows {
            let _slot = self.reserve()?;
            result.cash_flow_sync = self.balances(assets, flows)?;
        }
        if open || orders || trades {
            let _permit = self
                .orders
                .try_lock()
                .map_err(|_| Error::busy("账户正在处理委托"))?;
            self.current()?;
            let _guard = self.resources.lock().unwrap();
            let broker = self.require_ready()?;
            result.errors = self.risk.scoped(self, "order_query", || {
                if open {
                    self.verify_orders(&broker)?;
                }
                if orders || trades {
                    self.sync_activity(&broker, symbol, orders, trades)
                } else {
                    Ok(Vec::new())
                }
            })?;
        }
        Ok(result)
    }
}

pub(super) fn valid_symbol(symbol: &str) -> bool {
    symbol.len() <= 100
        && symbol
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:/-".contains(&b))
}

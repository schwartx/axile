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
    receipts: Vec<pb::CancelReceipt>,
}

impl Cancellations {
    fn settle(&mut self, instance: &str, ledger: &Resident) {
        for row in self.receipts.iter_mut().filter(|r| pending(r)) {
            let key = order_key(row);
            if let Some(terminal) = ledger.terminal_order(&key) {
                row.state = "terminal".into();
                row.message = format!("订单实际状态：{}", terminal.status);
                row.order = Some(public_order(&terminal, None));
            } else if let Some(reason) =
                ledger.cancel_rejection(&format!("{instance}:{}", row.request_id))
            {
                row.state = "failed".into();
                row.message = reason.into();
                if let Some(order) = ledger.order(&key) {
                    row.order = Some(public_order(&order, None));
                }
            }
        }
    }

    fn pending_request(&self, symbol: &str, order_id: &str) -> Option<usize> {
        self.receipts
            .iter()
            .position(|r| pending(r) && r.symbol == symbol && r.order_id == order_id)
    }
}

fn order_key(data: &pb::CancelReceipt) -> Key {
    (data.symbol.clone(), data.order_id.clone())
}
fn pending(data: &pb::CancelReceipt) -> bool {
    !matches!(data.state.as_str(), "terminal" | "failed")
}
fn text(s: &str) -> Option<String> {
    optional(s).map(str::to_owned)
}
fn optional(s: &str) -> Option<&str> {
    (!s.is_empty()).then_some(s)
}

fn public_order(row: &OrderRow, execution: Option<String>) -> pb::LiveOrder {
    let OrderRow {
        key: (symbol, order_id),
        info,
        status,
        filled,
    } = row;
    let mut native_identity = std::collections::BTreeMap::from([
        ("exchange_id".into(), info.exchange_id.clone()),
        ("trading_day".into(), info.trading_day.clone()),
        ("client_order_id".into(), info.client_order_id.clone()),
        ("exchange_order_id".into(), info.exchange_order_id.clone()),
        ("native_symbol".into(), info.native_symbol.clone()),
    ]);
    if let Some(fields) = &info.native_identity {
        native_identity.extend(fields.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    native_identity.extend(info.display_fields.clone());
    native_identity.retain(|_, v| !v.is_empty());
    let priced = *filled > 0. && info.avg_price.is_finite() && info.avg_price > 0.;
    // 带原生身份的回报只显示柜台确认的更新时间，避免把本地补时当成柜台时间。
    let show_update =
        info.native_identity.is_none() || info.exchange_time.as_ref() == Some(&info.updated);
    pb::LiveOrder {
        position_side: text(&info.position_side),
        avg_price: priced.then_some(info.avg_price),
        avg_price_source: priced.then(|| {
            if info.avg_from_trades {
                "trades"
            } else {
                "native"
            }
            .into()
        }),
        order_id: order_id.clone(),
        symbol: symbol.clone(),
        direction: info.direction.clone(),
        offset: text(&info.offset),
        order_type: info.order_type.clone(),
        price: info.price,
        volume: info.volume,
        filled_volume: *filled,
        remaining_volume: row.remaining(),
        status: status.clone(),
        create_time: text(&info.created),
        execution_id: execution,
        native_identity,
        uncertain: !activity::active(status) && !activity::terminal(status),
        update_time: show_update.then(|| info.updated.clone()),
        reason: text(&info.last_msg),
    }
}

impl Account {
    fn session_id(&self) -> String {
        format!(
            "{}:{}",
            self.instance,
            self.generation.load(Ordering::Acquire)
        )
    }

    fn link_orders(&self, rows: &mut [pb::LiveOrder]) -> Result<()> {
        let identities: HashSet<Key> = rows
            .iter()
            .filter(|o| o.execution_id.is_none())
            .map(|o| (o.symbol.clone(), o.order_id.clone()))
            .collect();
        if identities.is_empty() {
            return Ok(());
        }
        let links =
            db::account_order_links(&self.path, self.account_id, &Vec::from_iter(identities))?;
        let links: HashMap<_, _> = links
            .iter()
            .map(|(symbol, order, id)| ((symbol, order), id))
            .collect();
        for row in rows.iter_mut().filter(|row| row.execution_id.is_none()) {
            if let Some(id) = links.get(&(&row.symbol, &row.order_id)) {
                row.execution_id = (*id).clone();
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
            commands.receipts[i].request_id
        ))
    }

    pub(super) fn current_orders(&self) -> Result<pb::OrderSnapshot> {
        let mut commands = self.cancellations.lock().unwrap();
        let instance = self.session_id();
        let (orders, _, mut complete, mut error, mut version, sampled) = self.ledger.read(|book| {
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
            .map(|(o, execution)| (o.key.clone(), public_order(&o, execution)))
            .collect();
        for row in items.iter_mut().filter(|r| pending(r)) {
            let key = order_key(row);
            if let Some(order) = active.get(&key) {
                row.order = Some(order.clone());
            } else {
                complete = false;
                row.state = "unknown".into();
                row.message = "未查询到订单终态，撤单结果待确认".into();
                if let Some(mut uncertain) = row.order.clone() {
                    uncertain.uncertain = true;
                    active.insert(key, uncertain);
                }
            }
        }
        let mut data: Vec<_> = active.into_values().collect();
        self.link_orders(&mut data)?;
        if let Ok(broker) = self.broker() {
            let view = broker.host.read_only_orders.lock().unwrap();
            if let Some(reason) = &view.error {
                complete = false;
                error.get_or_insert_with(|| reason.clone());
            }
            version += view.revision;
            data.extend(view.rows.iter().cloned());
        }
        data.sort_by(|a, b| {
            b.create_time
                .as_ref()
                .or(b.update_time.as_ref())
                .cmp(&a.create_time.as_ref().or(a.update_time.as_ref()))
                .then_with(|| b.order_id.cmp(&a.order_id))
        });
        items.drain(..items.len().saturating_sub(50));
        Ok(pb::OrderSnapshot {
            count: complete.then_some(data.len() as u32),
            data,
            complete,
            instance_id: Some(instance),
            sampled_at: sampled,
            version,
            error,
            cancellations: items,
        })
    }

    fn record_query_block(&self, error: &Error) {
        if let Some(block) = &error.quota_block {
            self.ledger.lock().record_failure(block.failure.clone());
            self.notify(Topic::Activity);
        }
    }

    fn verify_orders(&self, broker: &Broker) -> Result<()> {
        broker
            .refresh_orders(None, None)
            .inspect_err(|error| self.record_query_block(error))?;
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
            if let Err(error) = broker.reconcile_order(&key, None) {
                self.record_query_block(&error);
                // @trace 撤单终态待核实
                trace!();
            }
        }
        self.notify(Topic::Orders);
        if let Some(message) = broker.host.read_only_orders.lock().unwrap().error.clone() {
            return Err(Error::unavailable(message));
        }
        Ok(())
    }

    fn send_cancel(
        &self,
        key: &Key,
        event: &str,
    ) -> Result<(&'static str, &'static str, Option<pb::LiveOrder>)> {
        let broker = self.require_ready()?;
        if broker
            .host
            .read_only_orders
            .lock()
            .unwrap()
            .rows
            .iter()
            .any(|row| {
                (row.symbol.as_str(), row.order_id.as_str()) == (key.0.as_str(), key.1.as_str())
            })
        {
            return Ok(("failed", "只读委托需在原交易接口处理，未提交撤单", None));
        }
        self.risk.scoped(self, "manual_cancel", || {
            // 撤单前的补查有独立额度。只报告被拦截的查询，实际撤单由发送路径记录。
            let record_block = |error: &Error| self.record_query_block(error);
            if !self.ledger.read(|ledger| ledger.complete()) {
                broker
                    .refresh_orders(None, None)
                    .inspect_err(record_block)?;
            }
            let mut order = self.ledger.lock().order(key);
            if order.is_none() {
                broker
                    .reconcile_order(key, None)
                    .inspect_err(record_block)?;
                order = self.ledger.lock().order(key);
            }
            let Some(order) = order else {
                return Ok(("failed", "未找到当前委托，订单状态待确认；未提交撤单", None));
            };
            let mut before = || {
                let book = self.ledger.lock();
                if book.complete()
                    && !book.session.missing(key)
                    && book
                        .session
                        .get(key)
                        .is_some_and(|o| activity::active(o.status()))
                {
                    Ok(())
                } else {
                    Err(Error::unavailable("等待撤单期间原单已结束或状态待核对"))
                }
            };
            let (state, message) = if activity::terminal(&order.status) {
                ("terminal", "订单已结束，未提交撤单")
            } else if !activity::active(&order.status) {
                ("failed", "订单状态未知，未提交撤单")
            } else {
                broker.cancel_order(key, Some(event), None, &mut before)?;
                ("submitted", "撤单请求已提交，等待实际回报")
            };
            Ok((state, message, Some(public_order(&order, None))))
        })
    }

    pub(super) fn cancel_order(&self, request: pb::CancelRequest) -> Result<pb::CancelReceipt> {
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
        commands.receipts.push(pb::CancelReceipt {
            request_id: id.clone(),
            symbol: key.0.clone(),
            order_id: key.1.clone(),
            requested_at: self.clock.now(),
            state: "submitting".into(),
            message: "正在提交撤单请求".into(),
            order: None,
        });
        drop(commands);
        let (state, message, order) = match self
            .send_cancel(&key, &format!("{}:{id}", request.instance_id))
        {
            Ok((state, message, order)) => (state, message.to_string(), order),
            Err(e) if e.details["cancel_unknown"] == true || e.code == tonic::Code::Internal => {
                ("unknown", "撤单结果待确认，未自动重发".into(), None)
            }
            Err(e) => ("failed", e.message, None),
        };
        let mut commands = self.cancellations.lock().unwrap();
        // 柜台回报可能先于撤单调用返回。终态或明确拒绝优先于发送结果。
        commands.settle(&request.instance_id, &self.ledger.lock());
        let row = &mut commands.receipts[index];
        if pending(row) {
            row.state = state.into();
            row.message = message;
        }
        if row.order.is_none() {
            row.order = order;
        }
        self.notify(Topic::Orders);
        Ok(row.clone())
    }

    fn balances(&self, assets: bool, flows: bool) -> Result<String> {
        if flows && self.plugin.descriptor()["cash_flow_sync"] != true {
            return Err(Error::unsupported("该交易接口暂不支持流水同步，请手工录入"));
        }
        if assets {
            if self.plugin.manifest["signal"] == true {
                self.load_simulation()?;
            }
            let data = self.with_query(|broker| {
                broker
                    .assets(None, false)
                    .inspect_err(|error| self.record_query_block(error))
            })?;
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
            Err(_) if assets => {
                // @trace 资产已刷新，流水同步失败
                trace!();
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

use super::*;
use crate::runtime::{
    broker::{Broker, QuoteUse},
    price::validation::Validation,
};
use axile_accounting::{activity, market::ProductSession, resident::Resident};
use std::sync::Arc;

impl Group {
    fn collect(&mut self, book: &Resident, now: i64, id: &str, opening: bool) -> bool {
        let key = (self.symbol.clone(), id.to_owned());
        let expected = if opening == self.long {
            activity::BUY
        } else {
            activity::SELL
        };
        for ((_, day, exchange, trade), (order, time, quantity, price, _), info) in
            book.order_trades(key.clone())
        {
            if order != id
                || info.weak_identity
                || (!info.direction.is_empty() && info.direction != expected)
                || trade.trim().is_empty()
            {
                self.block(now, "成交归属或方向未核清");
                return false;
            }
            self.fill(
                now,
                pb::ConditionalFill {
                    order_id: order,
                    trade_id: format!("{day}/{exchange}/{trade}"),
                    quantity,
                    price,
                    opening,
                    time,
                },
            );
        }
        let Some(row) = book.terminal_order(&key) else {
            // 发送超时后取得真实在途回报才恢复跟踪。预登记编号本身不是柜台回执。
            if self.unknown_send
                && book.order(&key).is_some_and(|row| {
                    matches!(
                        row.status.as_str(),
                        activity::PENDING | activity::PARTIALLY_FILLED
                    ) && row.info.direction == expected
                })
            {
                self.unknown_send = false;
                self.log(now, format!("已核实在途委托 {id}"));
            }
            return false;
        };
        let sum: f64 = self
            .fills
            .iter()
            .filter(|f| f.order_id == id && f.opening == opening)
            .map(|f| f.quantity)
            .sum();
        if row.filled > sum + EPS {
            self.awaiting_fills = true;
            return false;
        }
        if row.info.direction != expected || (row.filled - sum).abs() > EPS {
            self.block(now, "委托终态与逐笔成交尚未核清");
            return false;
        }
        if !opening && row.status != activity::FILLED && self.remaining > EPS {
            let reason = format!("退出委托 {id} 未全部成交，剩余 {} 待核对", self.remaining);
            self.log(now, &reason);
            self.exit_issue = Some(reason);
        }
        true
    }
    pub(super) fn reconcile(&mut self, book: &Resident, now: i64) {
        self.awaiting_fills = false;
        if let Some(id) = &self.uncertain_cancel {
            if book
                .terminal_order(&(self.symbol.clone(), id.clone()))
                .is_some()
            {
                self.log(now, format!("已确认撤单终态 {id}"));
                self.uncertain_cancel = None;
            }
        }
        if !self.entry_done {
            if self.parent.is_empty() {
                self.block(now, "主单回执未知，禁止重发");
                return;
            }
            if self.collect(book, now, &self.parent.clone(), true) {
                self.unknown_send = false;
                self.entry_terminal(now)
            }
        }
        if let Some(intent) = self.exits.last().filter(|x| !x.terminal).cloned() {
            let Some(id) = intent.order_id else {
                self.block(now, "退出委托回执未知，禁止重发");
                return;
            };
            let done = self.collect(book, now, &id, false);
            let filled: f64 = self
                .fills
                .iter()
                .filter(|f| !f.opening && f.order_id == id)
                .map(|f| f.quantity)
                .sum();
            self.pending = if done {
                0.
            } else {
                (intent.quantity - filled).max(0.)
            };
            if done {
                self.unknown_send = false;
                self.exits.last_mut().unwrap().terminal = true
            }
            if self.closed > EPS && self.reason.is_empty() {
                if let Some(i) = self.winner {
                    self.orders[i].state = State::Partial
                }
            }
        }
        if self.winner.is_some() && self.remaining <= EPS && self.clear_id.is_empty() {
            self.finish(now, State::Invalidated, "保护数量已平仓")
        }
    }
    fn live_ids(&self) -> Vec<String> {
        let mut ids = vec![];
        if !self.entry_done && !self.parent.is_empty() {
            ids.push(self.parent.clone())
        }
        ids.extend(
            self.exits
                .iter()
                .filter(|i| !i.terminal)
                .filter_map(|i| i.order_id.clone()),
        );
        if let Some(order) = &self.uncertain_cancel {
            if !ids.contains(order) {
                ids.push(order.clone())
            }
        }
        ids
    }
    fn checked_price(&self, q: &PriceData, v: &Validation) -> Result<f64> {
        if q.valuation_reference || q.price_tick.is_some_and(|n| (n - self.tick).abs() > EPS) {
            return Err(Error::unavailable("行情基准或最小变价单位无效"));
        }
        if let Some(reason) = v.error(
            &self.symbol,
            Some(q),
            if self.basis == Basis::Last {
                "sizing"
            } else {
                "order"
            },
        ) {
            return Err(Error::unavailable(reason));
        }
        let price = match self.basis {
            Basis::Last => q.row.1,
            Basis::Bid => q.row.2[0].0,
            Basis::Ask => q.row.3[0].0,
        };
        if !model::aligned(price, self.tick) {
            return Err(Error::unavailable("价格不符合最小变价单位"));
        }
        Ok(price)
    }
}
#[derive(Default)]
struct Worker {
    generation: Option<u64>,
    symbols: Vec<String>,
    next_sample: i64,
    next_quote: i64,
    dirty: bool,
}

impl Account {
    fn conditional_status(&self, state: &str, reason: &str) {
        let mut b = self.conditional.book.lock().unwrap();
        if b.status != state || b.reason != reason {
            b.status = state.into();
            b.reason = reason.into();
            b.changed(self);
        }
    }
    pub(in crate::runtime) fn conditional_open(&self, symbol: &str) -> Result<bool> {
        let point = self.clock.shanghai();
        self.market(point, true)
            .product_session(symbol, point)
            .map(|s| matches!(s, ProductSession::Open(_)))
            .map_err(Error::unavailable)
    }
    fn restore_protection(&self, broker: &Broker) -> Result<()> {
        let groups = self
            .conditional
            .book
            .lock()
            .unwrap()
            .groups
            .values()
            .cloned()
            .collect::<Vec<_>>();
        if groups.is_empty() {
            return Ok(());
        }
        self.conditional_status("recovering", "");
        self.risk.scoped(self, "order_query", || {
            broker.refresh_orders(None, None)?;
            for g in &groups {
                if g.bound_key != self.key {
                    continue;
                }
                for id in g.live_ids() {
                    let key = (g.symbol.clone(), id);
                    if let Err(e) = broker
                        .reconcile_order(&key, None)
                        .and_then(|_| broker.repair_order_trades(&key, None))
                    {
                        self.update_group(&g.id, |row| {
                            row.block(
                                self.clock.ms(),
                                format!("恢复时无法核对委托 {} · {}", key.1, e.message),
                            );
                            Ok(())
                        })?;
                        break;
                    }
                }
            }
            // 未知发送尚无柜台回报时，资产快照无法消除本次占用。
            // 保持阻断，下一次恢复继续查单，避免重复申请无效的资金查询额度。
            {
                let ledger = self.ledger.lock();
                if !ledger.valid()
                    && groups.iter().any(|g| {
                        g.unknown_send
                            && ledger.unknown.contains(&g.symbol)
                            && g.live_ids()
                                .iter()
                                .any(|id| ledger.order(&(g.symbol.clone(), id.clone())).is_none())
                    })
                {
                    return Err(Error::unavailable("发送结果未知，等待柜台确认关联委托"));
                }
            }
            broker.assets(None, false)?;
            Ok(())
        })?;
        for g in groups {
            self.update_group(&g.id, |g| {
                let ledger = self.ledger.lock();
                if g.bound_key != self.key {
                    g.block(self.clock.ms(), "账户连接配置已变更，请核对保护归属")
                } else if g
                    .live_ids()
                    .iter()
                    .any(|id| ledger.order(&(g.symbol.clone(), id.clone())).is_none())
                {
                    if !g.unknown_send && g.uncertain_cancel.is_none() {
                        g.block(self.clock.ms(), "恢复未找到关联委托，禁止重发")
                    }
                } else {
                    g.reconcile(&ledger, self.clock.ms())
                }
                Ok(())
            })?;
        }
        self.check_coverage(self.clock.ms())
    }
    fn protect_cycle(&self, w: &mut Worker) -> Result<()> {
        let generation = self.generation.load(Ordering::Acquire);
        let simulation = self.plugin.manifest["signal"] == true;
        if simulation && self.broker().is_err() {
            self.load_simulation()?;
        }
        let broker = self.broker()?;
        if !(simulation && w.generation != Some(generation)) && !self.ready()? {
            w.generation = None;
            self.conditional.queue.lock().unwrap().clear();
            return Err(Error::unavailable("交易连接中断或正在核对"));
        }
        if w.generation != Some(generation) {
            self.conditional.queue.lock().unwrap().clear();
            if self.execution_frame().execution_id.is_some() {
                return Err(Error::unavailable("当前执行收尾后核对保护组"));
            }
            let _slot = self.reserve()?;
            self.restore_protection(&broker)?;
            if !self.ready()? {
                return Err(Error::unavailable("持仓或委托未核清"));
            }
            w.generation = Some(generation);
            w.symbols.clear();
        }
        let keys = self.conditional.symbols();
        let progress = self.execution_frame();
        let clearing = progress.kind == "clear_positions";
        if w.symbols != keys && progress.execution_id.is_none() {
            let Ok(_slot) = self.reserve() else {
                return Ok(());
            };
            self.subscribe_protection(&broker, &keys)?;
            w.symbols = keys;
            w.next_quote = self.clock.ms() + 1000;
        }
        let now = self.clock.ms();
        // 无推送的模拟柜台按业务钟取快照；暂停组合不影响独立持仓保护。
        if self.plugin.manifest["signal"] == true
            && self.simulation_stream().is_none()
            && now >= w.next_quote
            && !w.symbols.is_empty()
            && progress.execution_id.is_none()
        {
            w.next_quote = now + 1000;
            let symbols = w
                .symbols
                .iter()
                .filter(|s| self.conditional_open(s).unwrap_or(false))
                .map(String::as_str)
                .collect::<Vec<_>>();
            if !symbols.is_empty() {
                broker.quotes(&symbols, QuoteUse::Snapshot)?;
            }
        }
        self.conditional_status("running", "");
        let v = Validation::new(self);
        let (incoming, overflow) = {
            let mut queue = self.conditional.queue.lock().unwrap();
            (
                std::mem::take(&mut *queue),
                self.conditional.overflow.swap(false, Ordering::AcqRel),
            )
        };
        let market = broker.state()?.market_status;
        let ids = {
            let b = self.conditional.book.lock().unwrap();
            b.groups
                .keys()
                .filter(|i| !b.sending.contains(*i))
                .cloned()
                .collect::<Vec<_>>()
        };
        let mut queue = Vec::new();
        for id in ids {
            let Some(mut g) = self
                .conditional
                .book
                .lock()
                .unwrap()
                .groups
                .get(&id)
                .cloned()
            else {
                continue;
            };
            let version = g.revision;
            let previous_opened = g.opened;
            if overflow {
                g.block(now, "行情队列溢出，需重新核对触发条件")
            }
            if g.bound_key != self.key {
                g.block(now, "账户连接配置已变更，请核对保护归属")
            } else {
                g.reconcile(&self.ledger.lock(), now)
            }
            if clearing && g.active() && g.clear_id.is_empty() {
                g.clear_id = progress.execution_id.clone().unwrap_or_default();
                g.log(now, format!("整户清仓接管 {}", g.clear_id));
            }
            if !g.clear_id.is_empty() && !clearing && g.active() && progress.execution_id.is_none()
            {
                let book = self.ledger.lock();
                let flat = book.settled()
                    && book.pending(Some(&g.symbol)).is_empty()
                    && book
                        .position_quantities(&g.symbol)
                        .is_ok_and(|(_, l, s, ..)| l + s <= EPS);
                g.confirm_clear(now, flat);
            }
            let live = self.conditional_open(&g.symbol);
            let mut warning = None;
            let mut latest = None;
            if matches!(live, Ok(true)) {
                if matches!(
                    market.as_deref(),
                    Some("disconnected" | "error" | "recovering")
                ) {
                    warning = Some("行情订阅中断".to_string());
                } else {
                    for q in &incoming {
                        // 成交激活或均价变化前排队的旧行情不能套用新阈值。
                        if previous_opened != g.opened || q.row.0 != g.symbol {
                            continue;
                        }
                        if let Ok(price) = g.checked_price(q, &v) {
                            g.evaluate(now, Some(price))
                        }
                    }
                    match broker
                        .host
                        .quotes
                        .get(&g.symbol)
                        .map(|q| g.checked_price(&q, &v))
                    {
                        Some(Ok(price)) => latest = Some(price),
                        Some(Err(e)) => warning = Some(e.message),
                        None => warning = Some("等待有效行情".into()),
                    }
                }
            } else if let Err(e) = live {
                warning = Some(e.message)
            }
            g.evaluate(now, latest);
            if (g.taken() || g.cancel_due(now)) && g.takeover.is_empty() {
                g.takeover = progress
                    .execution_id
                    .clone()
                    .unwrap_or_else(|| g.takeover.clone())
            }
            {
                let mut b = self.conditional.book.lock().unwrap();
                if b.groups.get(&id).is_none_or(|g| g.revision != version) {
                    continue;
                }
                if b.warnings.get(&id) != warning.as_ref() {
                    b.warnings.remove(&id);
                    if let Some(reason) = warning {
                        b.warnings.insert(id.clone(), reason);
                    }
                    b.changed(self);
                }
                if latest != b.latest.get(&id).copied() {
                    w.dirty = true;
                    b.latest.remove(&id);
                    if let Some(price) = latest {
                        b.latest.insert(id.clone(), price);
                    }
                }
                if g.active() && g.clear_id.is_empty() && (g.cancel_due(now) || g.winner.is_some())
                {
                    queue.push((g.entry_done, id));
                }
                b.commit(self, g)?;
            }
        }
        // 先核对本轮全部逐笔，再处理每组撤单，最后才分配退出额度。
        self.check_coverage(now)?;
        queue.sort_by_key(|(entry_done, _)| *entry_done);
        for (_, id) in queue {
            if !self.active() {
                break;
            }
            let g = self
                .conditional
                .book
                .lock()
                .unwrap()
                .groups
                .get(&id)
                .cloned();
            let Some(g) = g else { continue };
            if !g.can_dispatch(now) {
                continue;
            }
            if let Err(e) = self.dispatch_protection(&broker, &g) {
                self.update_group(&id, |g| {
                    g.block(self.clock.ms(), e.message);
                    Ok(())
                })?;
            }
        }
        if w.dirty && now >= w.next_sample {
            self.notify(Topic::ConditionalDetail);
            w.dirty = false;
            w.next_sample = now + 250;
        }
        Ok(())
    }
    pub(in crate::runtime) fn subscribe_protection(
        &self,
        broker: &Broker,
        keys: &[String],
    ) -> Result<()> {
        if let Some(stream) = self.simulation_stream() {
            stream.request(
                "signal_subscribe",
                &serde_json::json!({"symbols":keys}),
                None,
                None,
            )?;
        } else {
            broker.quotes(
                &keys.iter().map(String::as_str).collect::<Vec<_>>(),
                QuoteUse::Execution,
            )?;
        }
        Ok(())
    }
    pub(in crate::runtime) async fn conditional_worker(self: Arc<Self>) {
        let mut w = Worker {
            generation: self
                .conditional
                .symbols()
                .is_empty()
                .then(|| self.generation.load(Ordering::Acquire)),
            ..Default::default()
        };
        while self.active() {
            if !self.conditional.has_active() && w.symbols.is_empty() {
                self.conditional.wake.notified().await;
                // 空账本唤醒后的第一组属于当前连接，不能等到执行结束才开始保护。
                w.generation = Some(self.generation.load(Ordering::Acquire));
                continue;
            }
            let result = self
                .blocking(move |a| {
                    let result = a.protect_cycle(&mut w);
                    Ok((w, result))
                })
                .await;
            let Ok((worker, status)) = result else {
                self.stop(false);
                break;
            };
            w = worker;
            if !self.active() {
                break;
            }
            if !self.conditional.has_active() {
                if w.symbols.is_empty() || self.execution_frame().execution_id.is_some() {
                    w.symbols.clear();
                } else if status.is_err() {
                    // 失去连接时无需为已结束的保护组重建会话。
                    w.symbols.clear();
                } else {
                    tokio::select! {
                        _=self.conditional.wake.notified()=>(),
                        _=self.clock.wait_until(self.clock.time_us()+250_000)=>(),
                    }
                }
                continue;
            }
            if let Err(e) = status {
                w.generation = None;
                self.conditional_status("degraded", &e.message);
                // 恢复查询本身会发布活动事件。失败时不能被自己的通知唤醒反复抢占账户。
                let retry = self.clock.time_us() + 1_000_000;
                while self.active() && self.clock.time_us() < retry && self.conditional.has_active()
                {
                    tokio::select! {
                        _=self.conditional.wake.notified()=>(),
                        _=self.clock.wait_until(retry)=>break,
                    }
                }
            } else {
                tokio::select! {
                  _=self.conditional.wake.notified()=>(),
                  _=self.clock.wait_until(self.clock.time_us()+250_000),if self.conditional.active.load(Ordering::Acquire)=>(),
                }
            }
        }
    }
}

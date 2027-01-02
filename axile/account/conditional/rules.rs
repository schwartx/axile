//! 规则的输入只有登记条件、主单事实、有效推送与业务时间。
use super::*;

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct Rules {
    pub basis: Basis,
    pub expires_ms: Option<i64>,
    pub relation: String,
    pub orders: Vec<Order>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<ExitIntent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel: Option<ExitIntent>,
}

// 主单核清后仍保留原始单号。已有仓位没有主单。
#[derive(Clone, Copy)]
pub struct Subject<'a> {
    pub group: &'a str,
    pub source: &'a str,
    pub symbol: &'a str,
    pub long: bool,
    pub tick: f64,
    pub parent: &'a str,
}

impl Plan {
    pub fn compile(
        &self,
        market: MarketSchedule,
        symbol: &str,
        tick: f64,
        quantity: f64,
        average: Option<f64>,
        now: i64,
    ) -> Result<Rules> {
        let start = self.signal_ms.unwrap_or(now);
        let attached = average.is_none();
        if self.id.trim().is_empty()
            || self.id.len() > 120
            || self.rules.is_empty()
            || self.rules.len() > 32
            || start <= 0
            || start > now
            || now - start > 31 * 86400_000
            || !valid(tick)
            || !valid(quantity)
            || self.expires_ms.is_some_and(|t| t <= now)
            || average.is_some_and(|p| !valid(p))
        {
            return Err(Error::invalid("条件单编号、数量、价格、信号或有效期无效"));
        }
        let mut orders = vec![];
        let mut exits = 0;
        let mut has_cancel = false;
        for (i, r) in self.rules.iter().enumerate() {
            let timed = matches!(r.kind, Kind::ExitAt | Kind::CancelEntry);
            if r.quantity.is_some_and(|n| !valid(n) || n > quantity)
                || !match r.kind {
                    Kind::TakeProfit | Kind::StopLoss => {
                        r.ticks.is_some_and(|n| n > 0) && r.price.is_none()
                    }
                    Kind::Above | Kind::Below => {
                        r.price.is_some_and(|p| aligned(p, tick)) && r.ticks.is_none()
                    }
                    _ => r.price.is_none() && r.ticks.is_none(),
                }
                || timed
                    != (r.at_ms.is_some()
                        || r.trading_minutes.is_some()
                        || r.before_close_seconds.is_some())
            {
                return Err(Error::invalid("条件与价格、时间或保护数量不匹配"));
            }
            let due_ms = timed
                .then(|| deadline(r, market, symbol, start))
                .transpose()?;
            if attached && due_ms.is_some_and(|d| d <= now) {
                return Err(Error::invalid("主单已超过撤单或退出时间"));
            }
            if r.kind == Kind::CancelEntry {
                if !attached || has_cancel || r.quantity.is_some() || r.algorithm.is_some() {
                    return Err(Error::invalid("撤余单条件必须唯一且关联主单"));
                }
                has_cancel = true;
            } else {
                exits += 1;
            }
            orders.push(Order {
                id: format!("{}-{}", self.id, i + 1),
                kind: r.kind,
                algorithm: r.algorithm.clone(),
                state: if attached && r.kind != Kind::CancelEntry {
                    State::Waiting
                } else {
                    State::Monitoring
                },
                level: r.price,
                ticks: r.ticks,
                due_ms,
                quantity: r.quantity,
                triggered_ms: None,
                evidence: None,
                quote_ms: None,
            });
        }
        if exits == 0 {
            return Err(Error::invalid("缺少退出条件"));
        }
        let relation = match (attached, exits > 1) {
            (true, true) => "OTOCO",
            (true, false) => "OTO",
            (false, true) => "OCO",
            _ => "Single",
        };

        Ok(Rules {
            basis: self.basis,
            expires_ms: self.expires_ms,
            relation: relation.into(),
            orders,
            intent: None,
            cancel: None,
        })
    }
}

impl Subject<'_> {
    pub fn proposal(self, order: &Order) -> Option<ExitIntent> {
        let cancel = order.kind == Kind::CancelEntry;
        Some(ExitIntent {
            id: format!("{}:{}", self.group, if cancel { "cancel" } else { "exit" }),
            source: self.source.into(),
            rule_id: order.id.clone(),
            group_id: self.group.into(),
            symbol: self.symbol.into(),
            long: self.long,
            tick: self.tick,
            quantity: order.quantity,
            parent: (!self.parent.is_empty()).then(|| self.parent.into()),
            kind: if cancel {
                ExitIntentKind::CancelEntry
            } else {
                ExitIntentKind::Reduce
            },
            algorithm: if cancel {
                serde_json::Value::Null
            } else {
                order.config().clone()
            },
            triggered_ms: order.triggered_ms?,
            evidence: order.evidence,
            quote_ms: order.quote_ms,
        })
    }

    pub fn expiry(self, now: i64) -> ExitIntent {
        ExitIntent {
            id: format!("{}:cancel", self.group),
            source: self.source.into(),
            rule_id: format!("{}:expiry", self.group),
            group_id: self.group.into(),
            symbol: self.symbol.into(),
            long: self.long,
            tick: self.tick,
            quantity: None,
            parent: Some(self.parent.into()),
            kind: ExitIntentKind::CancelEntry,
            algorithm: serde_json::Value::Null,
            triggered_ms: now,
            evidence: None,
            quote_ms: None,
        }
    }
}

impl Order {
    fn priority(&self) -> u8 {
        match self.kind {
            Kind::StopLoss => 0,
            Kind::ExitAt => 1,
            Kind::CancelEntry => 3,
            _ => 2,
        }
    }

    fn hit(&self, subject: Subject<'_>, now: i64, price: Option<f64>) -> bool {
        if self.state != State::Monitoring
            && !(self.kind == Kind::ExitAt && self.state == State::Waiting)
        {
            return false;
        }
        if let Some(due) = self.due_ms {
            return now >= due;
        }
        let Some((price, level)) = price.zip(self.level) else {
            return false;
        };
        let above = match self.kind {
            Kind::TakeProfit => subject.long,
            Kind::StopLoss => !subject.long,
            Kind::Above => true,
            _ => false,
        };
        if above {
            price >= level - subject.tick * 1e-8
        } else {
            price <= level + subject.tick * 1e-8
        }
    }
}

impl Rules {
    pub fn winner(&self) -> Option<usize> {
        let id = &self.intent.as_ref()?.rule_id;
        self.orders.iter().position(|o| &o.id == id)
    }

    pub fn deadline(&self) -> Option<i64> {
        if self.intent.is_some() {
            return None;
        }
        self.orders
            .iter()
            .filter(|o| matches!(o.state, State::Monitoring | State::Waiting))
            .filter_map(|o| o.due_ms)
            .chain(self.expires_ms)
            .min()
    }

    pub fn activate(&mut self, long: bool, tick: f64, avg: f64) -> Vec<String> {
        if self.intent.is_some() {
            return vec![];
        }
        let mut events = vec![];
        let mut activated = false;
        for o in &mut self.orders {
            if o.state == State::Waiting {
                o.state = State::Monitoring;
                activated = true
            }
            if o.state != State::Monitoring && !(o.state == State::Blocked && o.level.is_none()) {
                continue;
            }
            if let Some(n) = o.ticks {
                let above = (o.kind == Kind::TakeProfit) == long;
                let units = avg / tick;
                let threshold = if above {
                    (units - 1e-8).ceil() + f64::from(n)
                } else {
                    (units + 1e-8).floor() - f64::from(n)
                };
                let level = threshold * tick;
                if aligned(level, tick) {
                    o.level = Some(level);
                    o.state = State::Monitoring;
                } else {
                    if o.state != State::Blocked {
                        events.push(format!("{} 相对保护价无效，仅暂停该子单", o.id));
                    }
                    o.level = None;
                    o.state = State::Blocked;
                }
            }
        }
        if activated {
            events.push("首笔成交，保护已激活".into())
        }
        events
    }

    pub fn close_parent(&mut self) {
        for o in &mut self.orders {
            if o.kind == Kind::CancelEntry && o.state.active() {
                o.state = if o.triggered_ms.is_some() {
                    State::Completed
                } else {
                    State::Invalidated
                }
            }
        }
    }

    pub fn retire(&mut self, state: State) {
        for o in &mut self.orders {
            if o.state.active() {
                o.state = state;
            }
        }
    }

    // 未命中不复制状态。同帧保留所有命中证据，只让优先级最高的一条产生意图。
    pub fn observe(
        &self,
        subject: Subject<'_>,
        now: i64,
        quote: Option<(i64, f64)>,
        entry_done: bool,
    ) -> Option<Self> {
        if self.intent.is_some()
            || (!entry_done && subject.parent.is_empty())
            || !self.orders.iter().any(|o| o.state.active())
        {
            return None;
        }
        if self.expires_ms.is_some_and(|t| t <= now) {
            if !entry_done && self.cancel.is_some() {
                return None;
            }
            let mut next = self.clone();
            if entry_done {
                next.retire(State::Expired)
            } else {
                next.cancel = Some(subject.expiry(now));
            }
            return Some(next);
        }
        let price = quote.map(|(_, p)| p);
        let mut next = None;
        let mut selected = None;
        for (i, o) in self
            .orders
            .iter()
            .enumerate()
            .filter(|(_, o)| o.hit(subject, now, price))
        {
            let hit = &mut next.get_or_insert_with(|| self.clone()).orders[i];
            hit.state = State::Triggered;
            hit.triggered_ms = Some(now);
            hit.evidence = price;
            hit.quote_ms = quote.map(|(t, _)| t);
            let rank = (o.priority(), i);
            if selected.is_none_or(|best| rank < best) {
                selected = Some(rank);
            }
        }
        let mut next = next?;
        let (_, i) = selected?;
        let intent = subject.proposal(&next.orders[i])?;
        if intent.kind == ExitIntentKind::CancelEntry {
            next.cancel = Some(intent);
        } else {
            next.retire(State::Invalidated);
            next.orders[i].state = State::Triggered;
            next.intent = Some(intent);
        }
        Some(next)
    }
}

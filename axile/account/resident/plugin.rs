//! 语言适配只做事件与命令的编解码。加载、回调及销毁都发生在该实例自己的工作线程。
use super::{
    host::{kind, Assignment},
    trading::{Command, Port},
    *,
};
use crate::runtime::{execution::native, ledger::snapshot, trace::Operation, Topic};
use axile_storage::resident::{self as store, Binding, Mode};
use serde_json::json;

const BAR_TIMER: &str = "__axile_bar";

pub(super) struct Adapter {
    account: Weak<Account>,
    assignment: Assignment,
    binding: Binding,
    instance: Option<native::Instance>,
    quote: Option<Arc<PriceData>>,
    bar: Option<Bar>,
    observed_from: i64,
}

impl Adapter {
    pub fn new(account: Weak<Account>, assignment: Assignment, binding: Binding) -> Self {
        Self {
            account,
            assignment,
            binding,
            instance: None,
            quote: None,
            bar: None,
            observed_from: i64::MAX,
        }
    }
    fn load(&mut self, a: &Account) -> Result<()> {
        if self.instance.is_some() {
            return Ok(());
        }
        let broker = a.broker()?;
        let model = broker.state()?.parameter_model;
        let mode = if self.assignment.base.is_some() {
            Mode::Portfolio
        } else {
            Mode::Strategy
        };
        let plan = native::Plan::resident(&self.binding, kind(mode), a.plugin.id(), &model)?;
        let rules = json!({"mode":mode,"broker":a.plugin.id(),"model":model,"owner":self.assignment.owner,
            "plugin":plan.identity,"base":self.assignment.base,"max_order":self.binding.max_order,
            "max_position":self.binding.max_position,"max_add":self.binding.max_add,"max_reduce":self.binding.max_reduce,
            "bar_minutes":self.binding.bar_minutes});
        self.instance = Some(native::Instance::new(
            plan,
            &self.assignment.symbol,
            &serde_json::to_vec(&rules)?,
        )?);
        a.notify(Topic::Basic);
        Ok(())
    }

    fn payload(&self, a: &Account, event: &Delivery) -> (&'static str, Value) {
        match &event.event {
            Event::Reconciled {
                day,
                position,
                open,
                checkpoint,
            } => {
                let book = a.ledger.lock();
                let orders = open
                    .iter()
                    .map(|o| snapshot::order(o, book.order_execution(&o.key).map(String::from)))
                    .collect::<Vec<_>>();
                (
                    "reconciled",
                    json!({"day":day,"position":position,"orders":orders,
                    "checkpoint":checkpoint.payload,"processed":checkpoint.processed,"timers":checkpoint.timers}),
                )
            }
            Event::Quote(q) => ("quote", q.payload()),
            Event::Order(o) => (
                "order",
                snapshot::order(o, a.ledger.lock().order_execution(&o.key).map(String::from)),
            ),
            Event::Fill(f) => {
                let mut trade = snapshot::trade(f);
                trade["execution_id"] = json!(a
                    .ledger
                    .lock()
                    .order_execution(&(f.0 .0.clone(), f.1 .0.clone())));
                ("fill", trade)
            }
            Event::Connection(_) => ("connection", event.fact()),
            Event::Position(_) => ("position", event.fact()),
            Event::Target { .. } => ("target", event.fact()),
            Event::Outcome { .. } => ("outcome", event.fact()),
            Event::Timer { .. } => ("timer", event.fact()),
            Event::Stale => ("stale", Value::Null),
            Event::Paused => ("paused", Value::Null),
            Event::Resumed => ("resumed", Value::Null),
            Event::Receipt { .. } => ("receipt", event.fact()),
        }
    }

    fn deliver(
        &mut self,
        a: &Account,
        event: &Delivery,
        ctx: &mut Context,
        kind: &str,
        data: Value,
    ) -> Result<()> {
        let message = json!({"kind":kind,"data":data,"sequence":event.sequence,"time_us":event.time_us,
            "symbol":self.assignment.symbol,"owner":self.assignment.owner,"base":self.assignment.base});
        let commands = self
            .instance
            .as_mut()
            .unwrap()
            .resident_event(event.time_us, &message)?;
        // 先完整解码，再产生任何交易副作用。
        let batch = commands
            .into_iter()
            .map(|(id, value)| serde_json::from_value(value).map(|c: Command| (id, c)))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (id, command) in batch {
            let key_check = |key: &str| {
                if key.starts_with("__axile_") {
                    Err(Error::invalid("计时器标识由宿主保留"))
                } else {
                    Ok(())
                }
            };
            match command {
                Command::Timer {
                    key,
                    due_us,
                    expires_us,
                } => {
                    key_check(&key)?;
                    ctx.set_timer(key, Timer::at(due_us, expires_us)?)?;
                }
                Command::TradingTimer {
                    key,
                    minutes,
                    cutoff_us,
                } => {
                    key_check(&key)?;
                    ctx.set_timer(
                        key,
                        Timer::trading(
                            a.market_schedule,
                            &self.assignment.symbol,
                            event.time_us,
                            minutes,
                            cutoff_us,
                        )?,
                    )?;
                }
                Command::CancelTimer { key } => {
                    key_check(&key)?;
                    ctx.cancel_timer(key);
                }
                Command::Checkpoint { payload } => ctx.checkpoint(payload),
                Command::Trace { message } => {
                    // @trace 常驻插件日志
                    trace!(self.assignment.owner, self.assignment.symbol, message);
                }
                Command::Fail { message } => return Err(Error::invalid(message)),
                command => {
                    let port = Port {
                        account: a,
                        assignment: &self.assignment,
                        binding: &self.binding,
                        quote: self.quote.as_deref(),
                        permit: ctx.permit(),
                    };
                    let result = match ctx.slot.host_call(|| port.execute(command))? {
                        Ok(result) => json!({"ok":true,"value":result}),
                        Err(e) => {
                            // @trace 常驻交易请求被拒绝或尚未核清
                            trace!(self.assignment.owner, id, e.message);
                            json!({"ok":false,"code":e.reason(),"message":e.message,"accepted":e.details["accepted"]})
                        }
                    };
                    ctx.slot.push(Event::Receipt {
                        request_id: id,
                        result,
                    });
                }
            }
        }
        Ok(())
    }

    fn handle(&mut self, a: &Account, input: &Delivery, ctx: &mut Context) -> Result<()> {
        // 连接建立前可收到暂停、断线等通知。首个输入必须包含已核对的仓位和检查点。
        if self.instance.is_none() && !matches!(input.event, Event::Reconciled { .. }) {
            return Ok(());
        }
        self.load(a)?;
        match &input.event {
            Event::Quote(q) => {
                self.quote = Some(q.clone());
                if let Some(period) = self.binding.bar_minutes {
                    self.update_bar(a, input, ctx, q, period)?;
                }
            }
            Event::Timer { key, due_us, .. } if key == BAR_TIMER => {
                if self.bar.as_ref().is_some_and(|b| b.end_us == *due_us) {
                    self.seal(a, input, ctx)?;
                }
                return Ok(());
            }
            Event::Reconciled { .. }
            | Event::Stale
            | Event::Connection(false)
            | Event::Position(None) => {
                self.quote = None;
                self.bar = None;
                self.observed_from = input.time_us;
                if self.binding.bar_minutes.is_some() {
                    ctx.cancel_timer(BAR_TIMER);
                }
                a.notify(Topic::Basic);
            }
            _ => (),
        }
        let (kind, payload) = self.payload(a, input);
        self.deliver(a, input, ctx, kind, payload)
    }
}

impl Plugin for Adapter {
    fn on_event(&mut self, input: &Delivery, ctx: &mut Context) -> Result<()> {
        let a = self
            .account
            .upgrade()
            .ok_or_else(|| Error::unavailable("账户已退出"))?;
        Operation::new(a.account_id, self.assignment.owner.clone(), "resident")
            .run(|| self.handle(&a, input, ctx))
    }
    fn persist(&mut self, checkpoint: &Checkpoint, generation: u64) -> Result<()> {
        let Some(a) = self.account.upgrade() else {
            return Ok(());
        };
        let _gate = a.host.gate.read().unwrap();
        if !a.active() || !a.host.is_generation(&self.assignment, generation) {
            return Ok(());
        }
        // 计时器在任何可能报单的回调前先持久化失效标记。普通行情不逐帧写库。
        store::checkpoint(
            &a.path,
            a.account_id,
            &self.assignment.owner,
            &serde_json::to_string(checkpoint)?,
        )?;
        Ok(())
    }
    fn on_stop(&mut self) {
        self.instance.take();
        if let Some(a) = self.account.upgrade() {
            a.notify(Topic::Basic);
        }
    }
}

// 只聚合真实推送。休市、断流、重启均不补造价格，首个不完整区间不发出。
#[derive(Serialize)]
struct Bar {
    start_us: i64,
    end_us: i64,
    open: f64,
    high: f64,
    low: f64,
    close: f64,
    ticks: u64,
}

impl Adapter {
    fn seal(&mut self, a: &Account, event: &Delivery, ctx: &mut Context) -> Result<()> {
        if let Some(bar) = self.bar.take() {
            let complete = bar.start_us >= self.observed_from;
            self.observed_from = self.observed_from.max(bar.end_us);
            if complete {
                self.deliver(a, event, ctx, "bar", json!(bar))?;
            }
        }
        Ok(())
    }

    fn update_bar(
        &mut self,
        a: &Account,
        input: &Delivery,
        ctx: &mut Context,
        q: &PriceData,
        minutes: u32,
    ) -> Result<()> {
        let us = q.timestamp.saturating_mul(1000);
        let price = q.row.1;
        if us < self.observed_from
            || us <= 0
            || !price.is_finite()
            || price <= 0.
            || q.valuation_reference
        {
            return Ok(());
        }
        let width = i64::from(minutes) * 60_000_000;
        let start = us / width * width;
        if self.bar.as_ref().is_some_and(|bar| us >= bar.end_us) {
            self.seal(a, input, ctx)?;
        }
        if let Some(bar) = self.bar.as_mut() {
            bar.high = bar.high.max(price);
            bar.low = bar.low.min(price);
            bar.close = price;
            bar.ticks += 1;
        } else {
            let now = crate::runtime::clock::local(us);
            let session = a
                .market(now, true)
                .product_session(&self.assignment.symbol, now)
                .map_err(Error::invalid)?;
            let axile_accounting::market::ProductSession::Open(end) = session else {
                return Ok(());
            };
            let end_us = end.map_or(start + width, |s| (s * 1_000_000).min(start + width));
            self.bar = Some(Bar {
                start_us: start,
                end_us,
                open: price,
                high: price,
                low: price,
                close: price,
                ticks: 1,
            });
            ctx.set_timer(BAR_TIMER, Timer::at(end_us, None)?)?;
        }
        Ok(())
    }
}

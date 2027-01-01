//! 语言适配只做事件与命令的编解码。加载、回调及销毁都发生在该实例自己的工作线程。
use super::{
    host::{kind, Assignment},
    trading::{Command, Port},
    *,
};
use crate::runtime::timing::When;
use crate::runtime::{execution::native, ledger::snapshot, trace::Operation, Topic};
use axile_storage::resident::{self as store, Binding, Mode};
use serde_json::json;

pub(super) struct Adapter {
    account: Weak<Account>,
    assignment: Assignment,
    binding: Binding,
    instance: Option<native::Instance>,
}

impl Adapter {
    pub fn new(account: Weak<Account>, assignment: Assignment, binding: Binding) -> Self {
        Self {
            account,
            assignment,
            binding,
            instance: None,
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
            "max_position":self.binding.max_position,"max_add":self.binding.max_add,"max_reduce":self.binding.max_reduce});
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
                positions,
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
                    json!({"day":day,"position":self.assignment.base.as_ref().map(|_|position),"positions":positions,"orders":orders,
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
            Event::Holding(..) | Event::Position(_) => ("position", event.fact()),
            Event::Target { .. } => ("target", event.fact()),
            Event::Outcome { .. } => ("outcome", event.fact()),
            Event::Timer { .. } => ("timer", event.fact()),
            Event::QuoteExpired(_) => ("stale", event.fact()),
            Event::Stale => ("stale", Value::Null),
            Event::Paused => ("paused", Value::Null),
            Event::Resumed => ("resumed", Value::Null),
            Event::Receipt { .. } => ("receipt", event.fact()),
        }
    }

    fn handle(&mut self, a: &Account, event: &Delivery, ctx: &mut Context) -> Result<()> {
        // 连接建立前可收到暂停、断线等通知。首个输入必须包含已核对的仓位和检查点。
        if self.instance.is_none() && !matches!(event.event, Event::Reconciled { .. }) {
            return Ok(());
        }
        self.load(a)?;
        let symbol = match &event.event {
            Event::Quote(q) => &q.row.0,
            Event::Order(o) => &o.key.0,
            Event::Fill(f) => &f.0 .0,
            Event::Holding(symbol, _) | Event::QuoteExpired(symbol) => symbol,
            _ => &self.assignment.symbol,
        };
        if matches!(
            event.event,
            Event::Reconciled { .. }
                | Event::Stale
                | Event::QuoteExpired(_)
                | Event::Connection(false)
                | Event::Position(None)
        ) {
            a.notify(Topic::Basic);
        }
        let (kind, data) = self.payload(a, event);
        let message = json!({"kind":kind,"data":data,"sequence":event.sequence,"time_us":event.time_us,
            "symbol":symbol,"owner":self.assignment.owner,"base":self.assignment.base});
        let commands = self
            .instance
            .as_mut()
            .unwrap()
            .resident_event(event.time_us, &message)?;
        // 先完整解码，再产生任何交易副作用。
        let batch = commands
            .into_iter()
            .map(|(id, mut value)| {
                let requested = value
                    .as_object_mut()
                    .and_then(|v| v.remove("symbol"))
                    .map(serde_json::from_value::<String>)
                    .transpose()?;
                serde_json::from_value(value).map(|c: Command| (id, requested, c))
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (id, requested, command) in batch {
            let target = requested.as_ref().unwrap_or_else(|| {
                if matches!(command, Command::Snapshot) {
                    &self.assignment.symbol
                } else {
                    symbol
                }
            });
            let check = |key: &str| {
                if key.starts_with("__axile_") {
                    Err(Error::invalid("计时器标识由宿主保留"))
                } else {
                    Ok(())
                }
            };
            let mut arm = |key: String, when: When, expires| {
                check(&key)?;
                ctx.set_timer(
                    key,
                    when.resolve(a.market_schedule, target, event.time_us, expires)?,
                )
            };
            match command {
                Command::Timer {
                    key,
                    due_us,
                    expires_us,
                } => arm(key, When::DueUs(due_us), expires_us)?,
                Command::AfterTimer {
                    key,
                    after_us,
                    expires_us,
                } => arm(key, When::AfterUs(after_us), expires_us)?,
                Command::TradingTimer {
                    key,
                    minutes,
                    cutoff_us,
                } => {
                    if !valid_symbol(target)
                        || (self.assignment.base.is_some() && *target != self.assignment.symbol)
                    {
                        return Err(Error::invalid("交易分钟需要指定有效合约"));
                    }
                    arm(key, When::Minutes(minutes), Some(cutoff_us))?;
                }
                Command::CancelTimer { key } => {
                    check(&key)?;
                    ctx.cancel_timer(key);
                }
                Command::Checkpoint { payload } => ctx.checkpoint(payload),
                Command::Trace { message } => {
                    // @trace 常驻插件日志
                    trace!(self.assignment.owner, self.assignment.symbol, message);
                }
                Command::Fail { message } => return Err(Error::invalid(message)),
                command => {
                    let quote = ctx.slot.quote(target);
                    let mut permit = ctx.permit();
                    permit.target = Some(target.clone());
                    let port = Port {
                        symbol: target,
                        account: a,
                        assignment: &self.assignment,
                        binding: &self.binding,
                        quote: match &event.event {
                            Event::Quote(q) if &q.row.0 == target && quote.is_some() => {
                                Some(q.as_ref())
                            }
                            _ => quote.as_deref(),
                        },
                        permit,
                    };
                    let result = match ctx.slot.host_call(|| match command {
                        Command::Subscribe { symbols } => ctx
                            .slot
                            .subscribe(symbols, true, ctx.delivery_epoch)
                            .map(|v| json!({"subscriptions":v})),
                        Command::Unsubscribe { symbols } => ctx
                            .slot
                            .subscribe(symbols, false, ctx.delivery_epoch)
                            .map(|v| json!({"subscriptions":v})),
                        cmd => port.execute(cmd),
                    })? {
                        Ok(result) => json!({"ok":true,"value":result}),
                        Err(e) => {
                            // @trace 常驻交易请求被拒绝或尚未核清
                            trace!(self.assignment.owner, id, e.message);
                            json!({"ok":false,"code":e.reason(),"message":e.message,"accepted":e.details["accepted"]})
                        }
                    };
                    ctx.slot.receipt(id, result, port.permit);
                }
            }
        }
        Ok(())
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
        let _gate = a.host.gate.blocking_read();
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

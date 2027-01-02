//! 语言适配只做事件与命令的编解码。同一实例的原生调用串行执行。
use super::{
    host::Assignment,
    trading::{Command, Port},
    *,
};
use crate::runtime::timing::When;
use crate::runtime::{execution::native, ledger::snapshot, trace::Operation, Topic};
use axile_storage::resident::{self as store, Binding, Mode};
use serde_json::json;

pub(super) struct Adapter {
    account: Weak<Account>,
    pub(super) assignment: Arc<Assignment>,
    pub(super) binding: Binding,
    batch: Option<Arc<native::Batch>>,
    instance: Option<native::Instance>,
}

impl Adapter {
    pub fn new(
        account: Weak<Account>,
        assignment: Arc<Assignment>,
        binding: Binding,
        batch: Arc<native::Batch>,
    ) -> Self {
        Self {
            account,
            assignment,
            binding,
            batch: Some(batch),
            instance: None,
        }
    }
    fn load(&mut self, a: &Account, generation: u64) -> Result<()> {
        let Some(batch) = self.batch.take() else {
            return Ok(());
        };
        let broker = a.broker()?;
        let model = broker.state()?.parameter_model;
        let mode = if self.assignment.base.is_some() {
            Mode::Portfolio
        } else {
            Mode::Strategy
        };
        let plan = batch.resident(&self.binding, mode, a.plugin.id(), &model)?;
        let mut rules = json!({"mode":mode,"broker":a.plugin.id(),"model":model,"owner":self.assignment.owner,
            "plugin":plan.identity,"base":self.assignment.base,"max_order":self.binding.max_order,
            "max_position":self.binding.max_position,"max_add":self.binding.max_add,"max_reduce":self.binding.max_reduce});
        if plan.adapter {
            rules["runtime"] = json!(a.instance);
            rules["generation"] = json!(generation);
        }
        self.instance = Some(native::Instance::new(
            plan,
            &self.assignment.symbol,
            &serde_json::to_vec(&rules)?,
        )?);
        a.notify(Topic::Basic);
        Ok(())
    }

    fn payload(
        &self,
        a: &Account,
        event: &Delivery,
        task: &Task<Callback>,
    ) -> (&'static str, Value) {
        match &event.event {
            Event::Reconciled {
                day,
                position,
                positions,
                open,
            } => {
                // 同一实例串行消费，在交付时读取前一回调已提交的检查点。
                let checkpoint = task.inbox.lock().unwrap().checkpoint.clone();
                let book = a.ledger.lock();
                let orders = open
                    .iter()
                    .map(|o| snapshot::order(o, book.order_execution(&o.key).map(String::from)))
                    .collect::<Vec<_>>();
                (
                    "reconciled",
                    json!({"day":day,"position":position,"positions":positions,"orders":orders,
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
            Event::Stale(_) => ("stale", event.fact()),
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
        let commands = ctx.task.invoke(|deadline| {
            self.load(a, ctx.task.api.owner().instance.get())?;
            if matches!(
                event.event,
                Event::Reconciled { .. }
                    | Event::Stale(_)
                    | Event::Connection(false)
                    | Event::Position(None)
            ) {
                a.notify(Topic::Basic);
            }
            let (kind, data) = self.payload(a, event, &ctx.task);
            let message = json!({
                "kind": kind, "data": data, "sequence": event.sequence, "time_us": event.time_us,
                "symbol": event.event.symbol().unwrap_or(&self.assignment.symbol),
                "owner": self.assignment.owner, "base": self.assignment.base
            });
            self.instance
                .as_mut()
                .unwrap()
                .resident_event(event.time_us, &message, deadline)
        })?;
        let symbol = event.event.symbol().unwrap_or(&self.assignment.symbol);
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
            let mut arm = |key: String, when: When, expires| {
                check_timer_key(&key)?;
                let timer = when.resolve(a.market_schedule, target, event.time_us, expires)?;
                ctx.timers.insert(key, Some(timer));
                Ok::<_, Error>(())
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
                    check_timer_key(&key)?;
                    ctx.timers.insert(key, None);
                }
                Command::Checkpoint { payload } => ctx.checkpoint = Some(payload),
                Command::Trace { message } => {
                    // @trace 常驻插件日志
                    trace!(self.assignment.owner, self.assignment.symbol, message);
                }
                Command::Fail { message } => return Err(Error::invalid(message)),
                command => {
                    let quote = ctx.task.quote(target);
                    let mut permit = ctx.permit.clone();
                    permit.target = Some(target.clone());
                    let mut port = Port {
                        api: &ctx.task.api,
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
                    let reply = match command {
                        Command::Subscribe { symbols } => ctx
                            .task
                            .subscribe(symbols, true, event.epoch)
                            .map(|v| json!({"subscriptions":v})),
                        Command::Unsubscribe { symbols } => ctx
                            .task
                            .subscribe(symbols, false, event.epoch)
                            .map(|v| json!({"subscriptions":v})),
                        cmd => port.execute(cmd),
                    };
                    let result = match reply {
                        Ok(result) => json!({"ok":true,"value":result}),
                        Err(e) => {
                            // @trace 常驻交易请求被拒绝或尚未核清
                            trace!(self.assignment.owner, id, e.message);
                            json!({"ok":false,"code":e.reason(),"message":e.message,"accepted":e.details["accepted"]})
                        }
                    };
                    ctx.task.push(Event::Receipt {
                        request_id: id,
                        result,
                        permit: port.permit,
                    });
                }
            }
        }
        Ok(())
    }

    pub(super) fn on_event(&mut self, input: &Delivery, ctx: &mut Context) -> Result<()> {
        let a = self
            .account
            .upgrade()
            .ok_or_else(|| Error::unavailable("账户已退出"))?;
        Operation::new(a.account_id, self.assignment.owner.clone(), "resident")
            .run(|| self.handle(&a, input, ctx))
    }
    pub(super) fn persist(&mut self, checkpoint: &Checkpoint, generation: u64) -> Result<()> {
        let Some(a) = self.account.upgrade() else {
            return Ok(());
        };
        let _gate = a.plugins.gate.blocking_read();
        if !a.active() || !a.plugins.is_generation(&self.assignment, generation) {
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
}

impl Drop for Adapter {
    fn drop(&mut self) {
        if let Some(a) = self.account.upgrade() {
            let plugin = (self.instance.take(), self.batch.take());
            if plugin.0.is_some() || plugin.1.is_some() {
                // 最后一个引用可能由登记表释放。不要在锁内调用外部 stop / destroy。
                let active = a.plugins.active.subscribe();
                a.runtime.spawn_blocking(move || {
                    drop(plugin);
                    drop(active);
                });
            }
            a.notify(Topic::Basic);
        }
    }
}

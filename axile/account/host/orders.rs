//! 额度确认发生在 SDK 最终发送点。确认后抛错按未知结果处理，不能释放为未发送。
use super::{
    algorithm::Run,
    codec::observed,
    commands::{execution_error, rejected, truth},
    context::{validate_quote, Leg},
    dispatch,
    engine::PyCommand,
    ledger,
    price::PyPrice,
    Ledger, PyOrder,
};
use axile_accounting::{
    engine::{Action, Submission},
    resident::Key,
    session::OrderMetadata,
};
use pyo3::{exceptions::PyRuntimeError, prelude::*, types::PyDict};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};

pyo3::create_exception!(_trading, CancelNotAllowedError, PyRuntimeError);

pub(super) fn ctp_error(py: Python<'_>, message: &str) -> PyResult<PyErr> {
    Ok(PyErr::from_value(
        py.import("axile.brokers.ctp.errors")?
            .call_method1("CtpRequestError", (message,))?,
    ))
}
fn ready(py: Python<'_>, run: &Run) -> PyResult<()> {
    py.import("axile.brokers.ctp.settlement")?
        .call_method1("_require_ctp_order_ready", (&run.owner, &run.key))?;
    Ok(())
}
fn changed(book: &Bound<'_, Ledger>, source: &str) -> PyResult<()> {
    let event = book
        .py()
        .import("axile.shared.ledger")?
        .getattr("AccountEvent")?
        .getattr(source)?;
    book.call_method1("changed", (event,))?;
    Ok(())
}

fn invalidate_assets(ledger: &Ledger, book: &Bound<'_, Ledger>) -> PyResult<()> {
    ledger.lock().invalidate();
    changed(book, "BALANCE")
}

impl Run {
    fn authorize(&self, py: Python<'_>, cmd: &PyCommand, valuable: Option<bool>) -> PyResult<bool> {
        self.engine.try_borrow(py)?.check_command(
            py,
            &self.key,
            cmd,
            self.clock.monotonic(),
            self.clock.ms(),
            valuable,
        )
    }
    pub fn exercise(&self, py: Python<'_>, cmd: &PyCommand) -> PyResult<()> {
        self.checkpoint(py)?;
        let valuable = if cmd.0.requires_valuation() {
            Some(
                self.owner
                    .bind(py)
                    .getattr("broker")?
                    .call_method1("is_exercise_valuable", (&cmd.0.symbol,))?
                    .extract()?,
            )
        } else {
            None
        };
        self.authorize(py, cmd, valuable)?;
        ready(py, self)?;
        invalidate_assets(&self.native.engine.ledger, self.book.bind(py))
    }
    fn allows(&self, symbol: &str) -> bool {
        self.native
            .inputs
            .allows(symbol, self.clock.time_us() as f64 / 1e6)
    }
}

#[pyclass(frozen)]
struct Request {
    ledger: Ledger,
    owner: Py<PyAny>,
    symbol: String,
    execution: Option<(Py<Run>, Py<PyCommand>)>,
    order_id: Option<String>,
    event: Option<String>,
    ticket: Option<u64>,
    fields: Py<PyDict>,
    quote: Option<Py<PyPrice>>,
    confirmed: AtomicBool,
    registered: Mutex<Option<Key>>,
}

impl Request {
    fn operation(&self) -> &'static str {
        if self.order_id.is_some() {
            "cancel_order"
        } else {
            "place_order"
        }
    }
    fn invoke<'py>(self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let req = Bound::new(py, self)?;
        let data = req.get();
        py.import("axile.brokers.replay_actions")?.call_method1(
            "record_request",
            (
                &data.owner,
                data.operation(),
                &data.fields,
                req.getattr("dispatch")?,
            ),
        )
    }
    fn validate(&self, py: Python<'_>) -> PyResult<()> {
        let (run, cmd) = self.execution.as_ref().unwrap();
        let run = run.get();
        run.checkpoint(py)?;
        if self.owner.bind(py).getattr("broker_type")?.eq("ctp")? {
            ready(py, run)?;
        }
        run.authorize(py, cmd.get(), None)?;
        let Action::Submit(s) = &cmd.get().0.action else {
            unreachable!()
        };
        validate_quote(
            self.owner.bind(py),
            &cmd.get().0.symbol,
            self.quote.as_ref(),
            if s.market && s.parent.is_none() {
                "sizing"
            } else {
                "order"
            },
        )
    }
    fn place<'py>(
        &self,
        py: Python<'py>,
        authorize: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.validate(py)?;
        let (run, cmd) = self.execution.as_ref().unwrap();
        let Action::Submit(s) = &cmd.get().0.action else {
            unreachable!()
        };
        let owner = self.owner.bind(py);
        let strategy = run.get().strategy(py, &cmd.get().0.symbol)?;
        let kw = PyDict::new(py);
        if owner.getattr("order_param_model")?.eq("offset")? {
            kw.set_item("offset_flag", s.offset)?;
            kw.set_item("trade_rule", strategy.get_item("rules")?)?;
        }
        if let Some(side) = s.side {
            kw.set_item("position_side", side)?;
            kw.set_item("reduce_only", s.reduce_only)?;
        }
        let fields = self.fields.bind(py).as_any();
        let mut order = py.import("axile.brokers.orders")?.call_method(
            "send_order",
            (
                owner,
                authorize,
                &self.symbol,
                fields.get_item("direction")?,
                fields.get_item("order_type")?,
                s.quantity,
                s.price,
            ),
            Some(&kw),
        )?;
        let pricing = strategy.get_item("pricing")?;
        if !pricing.is_none() {
            order = order.call_method1("with_conversion", (pricing.getattr("conversion")?,))?;
        }
        let run = run.get();
        let wake = self.ledger.submitted(
            py,
            &self.symbol,
            self.ticket,
            order.cast::<PyOrder>()?.get(),
            observed(py, None)?,
        )?;
        if let Some(wake) = wake {
            run.book.call_method1(py, "orders_changed", (wake,))?;
        }
        Ok(order)
    }
    fn report(&self, book: &Bound<'_, Ledger>, message: &str, outcome: &str) -> PyResult<()> {
        let id = self
            .event
            .as_ref()
            .filter(|id| outcome != "unknown" && !id.is_empty())
            .cloned()
            .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
        let sampled = observed(book.py(), None)?;
        self.ledger.lock().record_failure((
            id,
            self.operation().into(),
            outcome.into(),
            self.symbol.clone(),
            self.order_id.clone(),
            message.into(),
            sampled,
        ));
        changed(book, "FAILURE")
    }
    fn failed(&self, book: &Bound<'_, Ledger>, err: &PyErr) -> PyResult<()> {
        let exc = err.value(book.py());
        let sent = self.confirmed.load(Ordering::Acquire);
        let (outcome, default) = if self.order_id.is_some() {
            let outcome = if truth(exc, "cancel_rejected") {
                "rejected"
            } else if sent {
                "unknown"
            } else {
                "blocked"
            };
            (
                outcome,
                if outcome == "blocked" {
                    "撤单请求未发送"
                } else {
                    "撤单未确认成功，请核对订单状态"
                },
            )
        } else {
            let blocked = !sent || rejected(exc);
            let registered = self.registered.lock().unwrap().take();
            if let Some(key) = registered {
                if blocked {
                    self.ledger.lock().not_sent(key);
                } else {
                    invalidate_assets(&self.ledger, book)?;
                }
            }
            let unknown = self
                .ledger
                .lock()
                .fail_send(&self.symbol, self.ticket.unwrap(), blocked)
                .map_err(ledger::error)?;
            (
                if unknown { "unknown" } else { "blocked" },
                "下单未确认成功，请查看执行详情；未据此认定订单已结束",
            )
        };
        let msg = if err.is_instance_of::<CancelNotAllowedError>(book.py()) {
            Some(exc.to_string())
        } else {
            exc.getattr("execution_error")
                .ok()
                .and_then(|v| v.extract::<String>().ok())
        };
        self.report(book, msg.as_deref().unwrap_or(default), outcome)
    }
}

#[pymethods]
impl Request {
    fn dispatch<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        let req = slf.get();
        let py = slf.py();
        let owner = req.owner.bind(py);
        let send = slf.getattr("send")?;
        let Some(id) = &req.order_id else {
            return dispatch::dispatch(
                owner,
                req.operation(),
                &send,
                Some(&req.symbol),
                req.ticket,
                None,
            );
        };
        let key = (req.symbol.clone(), id.clone());
        let fields = PyDict::new(py);
        fields.set_item("order_id", id)?;
        if !req.ledger.begin_cancel(key.clone()) {
            if req.event.is_some() {
                return Err(CancelNotAllowedError::new_err(
                    "该委托已有撤单请求在途，本次未重复提交",
                ));
            }
            return Ok(false.into_pyobject(py)?.to_owned().into_any());
        }
        let result = dispatch::dispatch(
            owner,
            req.operation(),
            &send,
            Some(&req.symbol),
            req.ticket,
            Some(&fields),
        );
        req.ledger.end_cancel(&key);
        match result {
            Err(err)
                if truth(err.value(py), "cancel_rejected")
                    && !truth(err.value(py), "requires_session_recovery") =>
            {
                Ok(false.into_pyobject(py)?.to_owned().into_any())
            }
            other => other,
        }
    }
    fn send<'py>(
        slf: &Bound<'py, Self>,
        confirm: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let req = slf.get();
        let owner = req.owner.bind(py);
        let book = owner.getattr("ledger")?.cast_into::<Ledger>()?;
        let authorize = py
            .import("functools")?
            .call_method1("partial", (slf.getattr("authorize")?, confirm))?;
        if let Some(id) = &req.order_id {
            let result = py.import("axile.brokers.orders")?.call_method1(
                "send_cancel",
                (owner, &req.symbol, id, authorize, &req.event),
            );
            match &result {
                Err(err) => req.failed(&book, err)?,
                Ok(sent) if sent.is_truthy()? => {
                    req.ledger.expire_orders();
                }
                Ok(_) => req.report(&book, "撤单未提交成功或结果待确认", "unknown")?,
            }
            return result;
        }
        // SDK 发送时可能同步推送回报，不能持有 Python 借用或账本锁。
        let session = req
            .ledger
            .lock()
            .begin_send(req.symbol.clone(), req.ticket)
            .map_err(ledger::error)?;
        let result = req.place(py, &authorize);
        let fail = match &result {
            Err(e) => req.failed(&book, e),
            Ok(_) => Ok(()),
        };
        let wake = req.ledger.lock().end_send(&req.symbol, session.as_deref());
        book.call_method1("orders_changed", (wake,))?;
        fail?;
        result
    }
    #[pyo3(signature=(confirm,order=None))]
    fn authorize(
        &self,
        py: Python<'_>,
        confirm: &Bound<'_, PyAny>,
        order: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        let owner = self.owner.bind(py);
        let stock = owner.getattr("broker_type")?.eq("gm")?;
        if self.order_id.is_some() {
            if let Some((run, cmd)) = &self.execution {
                if self.ticket.is_some() && !run.get().authorize(py, cmd.get(), None)? {
                    return Err(execution_error(
                        py,
                        "COMMON.EXECUTION.CANCELLED",
                        "原单已终态，无需撤销",
                        false,
                    )?);
                }
            }
            if stock
                && !owner
                    .getattr("runtime")?
                    .call_method0("stock_cancel_allowed")?
                    .is_truthy()?
            {
                return Err(CancelNotAllowedError::new_err(
                    "当前股票交易阶段不允许撤单，保留原委托并继续核实终态",
                ));
            }
        } else {
            self.validate(py)?;
            let (run, cmd) = self.execution.as_ref().unwrap();
            if !run.get().allows(&self.symbol) {
                return Err(execution_error(
                    py,
                    axile_accounting::conclusion::CLOSED,
                    axile_accounting::conclusion::CLOSED_MESSAGE,
                    true,
                )?);
            }
            if stock
                && matches!(&cmd.get().0.action,Action::Submit(s) if s.market)
                && owner
                    .getattr("runtime")?
                    .call_method0("stock_auction")?
                    .is_truthy()?
            {
                return Err(execution_error(
                    py,
                    axile_accounting::conclusion::CLOSED,
                    "集合竞价仅允许限价委托",
                    true,
                )?);
            }
            self.ledger
                .lock()
                .sending(&self.symbol, cmd.get().0.ticket)
                .map_err(ledger::command_error)?;
            if let Some(order) = order {
                let key = (
                    self.symbol.clone(),
                    order.getattr("order_id")?.extract::<String>()?,
                );
                let volume = order.getattr("volume")?.extract()?;
                if !self.ledger.lock().submit(key.clone(), volume) {
                    return Err(ctp_error(
                        py,
                        "原委托不属于本轮或未核清、补单额度不足或报单编号重复，禁止下单",
                    )?);
                }
                *self.registered.lock().unwrap() = Some(key);
            }
        }
        confirm.call0()?;
        self.confirmed.store(true, Ordering::Release);
        Ok(())
    }
}

pub(super) fn submit(
    slf: &Bound<'_, Run>,
    cmd: &Bound<'_, PyCommand>,
    sub: &Submission,
) -> PyResult<String> {
    let run = slf.get();
    let py = slf.py();
    let owner = run.owner.bind(py);
    let broker = owner.getattr("broker")?;
    let symbol = &cmd.get().0.symbol;
    let quote = run
        .legs
        .bind(py)
        .get_item(cmd.get().0.leg)?
        .map(|v| {
            v.cast_into::<Leg>()
                .map(|leg| leg.get().decision(py, sub.intent))
        })
        .transpose()?
        .flatten();
    if quote.is_none() {
        return Err(execution_error(
            py,
            "COMMON.EXECUTION.CANCELLED",
            "发送请求已撤回",
            true,
        )?);
    }
    let fields = PyDict::new(py);
    fields.set_item("symbol", symbol)?;
    let enums = py.import("axile.shared.constants.trading")?;
    fields.set_item(
        "direction",
        enums
            .getattr("OrderDirection")?
            .getattr(if sub.buy { "BUY" } else { "SELL" })?,
    )?;
    fields.set_item(
        "order_type",
        enums
            .getattr("OrderType")?
            .getattr(if sub.market { "MARKET" } else { "LIMIT" })?,
    )?;
    fields.set_item("price", sub.price)?;
    fields.set_item("quantity", sub.quantity)?;
    let req = Request {
        ledger: run.native.engine.ledger.clone(),
        owner: owner.clone().unbind(),
        symbol: broker
            .call_method1("_normalize_symbol", (symbol,))?
            .extract()?,
        execution: Some((slf.clone().unbind(), cmd.clone().unbind())),
        order_id: None,
        event: None,
        ticket: Some(cmd.get().0.ticket),
        fields: fields.unbind(),
        quote,
        confirmed: false.into(),
        registered: Mutex::default(),
    };
    let order = req.invoke(py)?;
    let id: String = order.getattr("order_id")?.extract()?;
    let algorithm: String = run.strategy(py, symbol)?.get_item("name")?.extract()?;
    let context = serde_json::json!({
        "trigger_source": run.native.inputs.trigger,
        "account_id": run.native.inputs.account_id,
        "algorithm": algorithm,
        "symbol": symbol,
    });
    let terminal = run.native.engine.ledger.record_metadata(
        (symbol.clone(), id.clone()),
        OrderMetadata {
            execution_id: Some(run.key.clone()),
            intent_id: Some(format!("{}:{}", run.key, sub.intent)),
            parent_order_id: sub.parent.as_ref().map(|p| p.0.clone()),
            position_side: sub.side.map(String::from),
            context: (symbol.clone(), context.to_string()),
        },
    )?;
    changed(run.book.bind(py), "ORDER")?;
    if terminal.is_none() && broker.hasattr("expect_order_ack")? {
        broker.call_method1("expect_order_ack", (symbol, &id))?;
    }
    Ok(id)
}

pub(crate) fn manual_cancel(owner: &Bound<'_, PyAny>, key: &Key, event: &str) -> PyResult<bool> {
    cancel(owner, key, Some(event), None)
}

pub(super) fn cancel(
    owner: &Bound<'_, PyAny>,
    key: &Key,
    event: Option<&str>,
    command: Option<(&Bound<'_, Run>, &Bound<'_, PyCommand>)>,
) -> PyResult<bool> {
    let py = owner.py();
    let mut ticket = None;
    if let Some((run, cmd)) = command {
        if matches!(cmd.get().0.action, Action::Cancel(..)) {
            if !run.get().authorize(py, cmd.get(), None)? {
                return Ok(true);
            }
            ticket = Some(cmd.get().0.ticket);
        }
    }
    let fields = PyDict::new(py);
    fields.set_item("symbol", &key.0)?;
    fields.set_item("order_id", &key.1)?;
    let req = Request {
        ledger: owner
            .getattr("ledger")?
            .cast::<Ledger>()?
            .try_borrow()?
            .clone(),
        owner: owner.clone().unbind(),
        symbol: owner
            .getattr("broker")?
            .call_method1("_normalize_symbol", (&key.0,))?
            .extract()?,
        execution: command.map(|(r, c)| (r.clone().unbind(), c.clone().unbind())),
        order_id: Some(key.1.clone()),
        event: event.map(String::from),
        ticket,
        fields: fields.unbind(),
        quote: None,
        confirmed: false.into(),
        registered: Mutex::default(),
    };
    req.invoke(py)?.extract()
}

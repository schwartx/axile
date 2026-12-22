use super::*;
use crate::runtime::{
    ledger::{OrderData, TradeData},
    price::PriceData,
};

// A vendor may keep a callback even after close. Retire its context while the
// host is still alive, waiting for any active callback to leave the read lock.
#[pyclass(frozen)]
pub(super) struct Events(pub RwLock<Option<AxHost>>);
unsafe impl Send for Events {}
unsafe impl Sync for Events {}

impl Events {
    fn emit(&self, f: impl FnOnce(&AxHost) -> PyResult<i32>) -> PyResult<()> {
        let guard = self.0.read().unwrap();
        if let Some(host) = guard.as_ref() {
            if f(host)? != 0 {
                return Err(PyRuntimeError::new_err("交易接口回报未被接受"));
            }
        }
        Ok(())
    }
    fn event(&self, name: &str, data: Value) -> PyResult<()> {
        self.emit(|h| Ok(unsafe { (h.event.unwrap())(h.ctx, s(name), s(&data.to_string())) }))
    }
}

#[pymethods]
impl Events {
    #[pyo3(signature=(id,status,details=None))]
    fn step(&self, id: &str, status: &str, details: Option<&Bound<'_, PyAny>>) -> PyResult<()> {
        self.event(
            "step",
            json!({"id":id,"status":status,"details":details.map(codec::payload).transpose()?}),
        )
    }
    fn lookup(&self, py: Python<'_>, name: &str, args: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        unsafe extern "C" fn copy(ctx: *mut std::ffi::c_void, value: AxStr) {
            if let Ok(s) = value.text() {
                *ctx.cast::<String>() = s.to_owned();
            }
        }
        let args = codec::payload(args)?.to_string();
        let (rc, data) = py.detach(|| -> PyResult<_> {
            let guard = self.0.read().unwrap();
            let host = guard
                .as_ref()
                .ok_or_else(|| PyRuntimeError::new_err("账户已关闭"))?;
            let mut data = String::new();
            let c = AxCall {
                ctx: std::ptr::from_mut(&mut data).cast(),
                result: Some(copy),
                error: Some(copy),
                ..Default::default()
            };
            let rc = unsafe { host.lookup.unwrap()(host.ctx, s(name), s(&args), &c) };
            Ok((rc, data))
        })?;
        let value: Value =
            serde_json::from_str(&data).map_err(|_| PyRuntimeError::new_err("账户资料响应无效"))?;
        if rc != 0 {
            return Err(PyRuntimeError::new_err(
                value["message"]
                    .as_str()
                    .unwrap_or("账户资料查询失败")
                    .to_owned(),
            ));
        }
        json_to_py(py, &value)
    }
    fn observe(&self, observation: &Bound<'_, PyAny>) -> PyResult<()> {
        self.event(
            "observation",
            codec::payload(&observation.getattr("__dict__")?)?,
        )
    }
    fn market(&self) -> PyResult<()> {
        self.event("market_changed", Value::Null)
    }
    #[pyo3(signature=(state,reason=""))]
    fn connection(&self, state: &str, reason: &str) -> PyResult<()> {
        match state {
            "disconnected" => self.event("disconnected", json!({"message":reason})),
            "uncertain" => self.event("uncertain", json!({"message":reason})),
            "clear_books" => self.event("clear_books", Value::Null),
            _ => Ok(()),
        }
    }
    fn quote(&self, q: &PriceData) -> PyResult<()> {
        self.emit(|h| Ok(rows::quote(q, |r| unsafe { (h.quote.unwrap())(h.ctx, r) })))
    }
    fn order(&self, value: &OrderData) -> PyResult<()> {
        self.emit(|h| rows::order(value, |r| unsafe { (h.order.unwrap())(h.ctx, r) }))
    }
    #[pyo3(signature=(value,order=None,*,unit=None))]
    fn trade(
        &self,
        value: &TradeData,
        order: Option<&OrderData>,
        unit: Option<f64>,
    ) -> PyResult<()> {
        let trade = rows::trade(value, unit);
        self.emit(|h| unsafe {
            let emit = h.trade.unwrap();
            match order {
                Some(o) => rows::order(o, |r| emit(h.ctx, &trade, r)),
                None => Ok(emit(h.ctx, &trade, std::ptr::null())),
            }
        })
    }
    fn cancel_rejected(&self, symbol: &str, order_id: &str, message: &str) -> PyResult<()> {
        self.event("cancel_rejected",json!({"symbol":symbol,"order_id":order_id,"message":message,"event_id":crate::runtime::id()}))
    }
    fn invalidate(&self) -> PyResult<()> {
        self.event("invalidate", Value::Null)
    }
}

// TQ calls the permit on its own event thread. It can only be consumed once,
// during the blocking SDK call that owns AxCall.
#[pyclass(frozen)]
pub(super) struct Permit(pub Mutex<Option<AxCall>>);
unsafe impl Send for Permit {}
unsafe impl Sync for Permit {}
#[pymethods]
impl Permit {
    #[pyo3(signature=(order_id=""))]
    fn __call__(&self, order_id: &str) -> PyResult<()> {
        let mut guard = self.0.lock().unwrap();
        let call = guard
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("报撤许可已使用或已过期"))?;
        if unsafe { call.authorize.unwrap()(call.ctx, s(order_id)) } != 0 {
            return Err(PyRuntimeError::new_err("报撤请求未获授权"));
        }
        Ok(())
    }
}

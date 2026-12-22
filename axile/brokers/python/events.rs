use super::*;

// A vendor may keep a callback even after close. Retire its context while the
// host is still alive, waiting for any active callback to leave the read lock.
#[pyclass(frozen)]
pub(super) struct Events(pub RwLock<Option<AxHost>>);
unsafe impl Send for Events {}
unsafe impl Sync for Events {}

impl Events {
    fn emit(&self, f: impl FnOnce(&AxHost) -> i32) -> PyResult<()> {
        let guard = self.0.read().unwrap();
        if let Some(host) = guard.as_ref() {
            if f(host) != 0 {
                return Err(PyRuntimeError::new_err("交易接口回报未被接受"));
            }
        }
        Ok(())
    }
    fn event(&self, name: &str, data: &str) -> PyResult<()> {
        self.emit(|h| unsafe { (h.event.unwrap())(h.ctx, s(name), s(data)) })
    }
}

#[pymethods]
impl Events {
    #[pyo3(signature=(id,status,details=None))]
    fn step(
        &self,
        py: Python<'_>,
        id: &str,
        status: &str,
        details: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        let fields = PyDict::new(py);
        fields.set_item("id", id)?;
        fields.set_item("status", status)?;
        fields.set_item("details", details)?;
        self.event("step", &encode(&fields)?)
    }
    fn lookup<'py>(
        &self,
        py: Python<'py>,
        name: &str,
        args: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let args = encode(args)?;
        let (rc, data) = py.detach(|| -> PyResult<_> {
            let guard = self.0.read().unwrap();
            let host = guard
                .as_ref()
                .ok_or_else(|| PyRuntimeError::new_err("账户已关闭"))?;
            Ok(json_reply(|call| unsafe {
                host.lookup.unwrap()(host.ctx, s(name), s(&args), call)
            }))
        })?;
        if rc == 0 {
            return decode(py, &data);
        }
        let error: Value =
            serde_json::from_str(&data).map_err(|_| PyRuntimeError::new_err("账户资料响应无效"))?;
        Err(PyRuntimeError::new_err(
            error["message"]
                .as_str()
                .unwrap_or("账户资料查询失败")
                .to_owned(),
        ))
    }
    fn observe(&self, observation: &Bound<'_, PyAny>) -> PyResult<()> {
        self.event("observation", &encode(&observation.getattr("__dict__")?)?)
    }
    fn market(&self) -> PyResult<()> {
        self.event("market_changed", "null")
    }
    #[pyo3(signature=(state,reason=""))]
    fn connection(&self, state: &str, reason: &str) -> PyResult<()> {
        match state {
            "disconnected" | "uncertain" => {
                self.event(state, &json!({"message":reason}).to_string())
            }
            "clear_books" => self.event(state, "null"),
            _ => Ok(()),
        }
    }
    fn quote(&self, q: &Bound<'_, PyAny>) -> PyResult<()> {
        rows::quote(q, |r| {
            self.emit(|h| unsafe { (h.quote.unwrap())(h.ctx, r) })
        })
    }
    fn order(&self, value: &Bound<'_, PyAny>) -> PyResult<()> {
        rows::order(value, |r| {
            self.emit(|h| unsafe { (h.order.unwrap())(h.ctx, r) })
        })
    }
    #[pyo3(signature=(value,order=None,*,unit=None))]
    fn trade(
        &self,
        value: &Bound<'_, PyAny>,
        order: Option<&Bound<'_, PyAny>>,
        unit: Option<f64>,
    ) -> PyResult<()> {
        rows::trade(value, unit, |trade| {
            let emit = |order: *const AxOrder| {
                self.emit(|h| unsafe { (h.trade.unwrap())(h.ctx, trade, order) })
            };
            match order {
                Some(o) => rows::order(o, |r| emit(r)),
                None => emit(std::ptr::null()),
            }
        })
    }
    fn cancel_rejected(&self, symbol: &str, order_id: &str, message: &str) -> PyResult<()> {
        self.event(
            "cancel_rejected",
            &json!({"symbol":symbol,"order_id":order_id,"message":message}).to_string(),
        )
    }
    fn invalidate(&self) -> PyResult<()> {
        self.event("invalidate", "null")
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

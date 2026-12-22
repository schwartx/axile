use super::*;

pub(super) unsafe extern "C" fn query(
    handle: Handle,
    name: AxStr,
    args: AxStr,
    call: *const AxCall,
) -> i32 {
    invoke(call, |py, c| {
        let name = text(&name)?;
        let args = json_arg(&args)?;
        if handle.is_null() {
            if name != "manifest" {
                return Err(PyValueError::new_err("交易接口未初始化"));
            }
            let target = args
                .as_str()
                .ok_or_else(|| PyValueError::new_err("缺少交易接口标识"))?;
            let metadata = py
                .import("axile.brokers.python")?
                .call_method1("manifest", (target,))?;
            c.result.unwrap()(c.ctx, s(&encode(&metadata)?));
            return Ok(());
        }
        let adapter = &*handle.cast::<Adapter>();
        let value = request(
            adapter.broker.bind(py),
            c,
            name,
            args,
            adapter.events.is_none(),
        )?;
        if !value.is_null() {
            c.result.unwrap()(c.ctx, s(&value.to_string()));
        }
        Ok(())
    })
}

fn snapshot(row: &Bound<'_, PyAny>, method: &str) -> PyResult<Value> {
    let encoded = row.call_method0(method)?;
    serde_json::from_str(encoded.extract::<&str>()?)
        .map_err(|e| PyValueError::new_err(e.to_string()))
}

fn meter(py: Python<'_>, c: &AxCall, name: &str) -> PyResult<()> {
    let callback = c.meter.unwrap();
    let ctx = c.ctx as usize;
    if py.detach(|| unsafe { callback(ctx as Handle, s(name), AxStr::default()) }) != 0 {
        return Err(PyRuntimeError::new_err("账户请求受限"));
    }
    Ok(())
}
fn trades(c: &AxCall, items: &Bound<'_, PyAny>) -> PyResult<()> {
    for t in items.try_iter()? {
        rows::trade(&t?, None, |row| {
            unsafe { c.trades.unwrap()(c.ctx, row, 1) };
            Ok(())
        })?;
    }
    Ok(())
}
fn request(
    b: &Bound<'_, PyAny>,
    c: &AxCall,
    name: &str,
    mut args: Value,
    market_only: bool,
) -> PyResult<Value> {
    let py = b.py();
    let symbol = args["symbol"].as_str();
    let id = args["order_id"].as_str();
    match name {
        "state" => {
            return Ok(json!({
                "connected":b.call_method0("is_connected")?.extract::<bool>()?,
                "revision":b.call_method0("connection_revision")?.extract::<u64>()?,
                "recovering":b.call_method0("connection_recovery_in_progress")?.extract::<bool>()?,
                "market_status":b.call_method0("market_status")?.extract::<Option<String>>()?,
                "account_mark":b.call_method0("account_mark")?.extract::<String>()?,
                "split_positions":b.call_method0("split_positions")?.extract::<bool>()?,
                "parameter_model":b.getattr("order_param_model")?.getattr("value")?.extract::<String>()?,
            }));
        }
        "connect" => {
            if args["login"] == true {
                b.call_method0("login")?;
            }
            b.call_method0("connect")?;
        }
        "assets" => {
            meter(py, c, "query_account")?;
            let result = b.call_method1(
                "account_snapshot",
                (args["refresh"] == true, args["execution_id"].as_str()),
            )?;
            let basis = snapshot(&result.get_item(0)?, "_basis_json")?;
            let fills = result.get_item(1)?;
            if !fills.is_none() && args["refresh"] != true {
                if fills.is_empty()? {
                    unsafe { c.trades.unwrap()(c.ctx, std::ptr::null(), 0) };
                } else {
                    trades(c, &fills)?;
                }
            }
            return Ok(json!({"snapshot":basis}));
        }
        "order" | "open_orders" | "recent_orders" => {
            let emit = |item: &Bound<'_, PyAny>| {
                rows::order(item, |o| unsafe {
                    c.orders.unwrap()(c.ctx, o, 1);
                    Ok(())
                })
            };
            if name == "order" {
                let item = b.call_method1("reconcile_terminal_order", (symbol, id))?;
                if !item.is_none() {
                    emit(&item)?;
                }
            } else {
                let method = if name == "open_orders" {
                    "get_pending_orders"
                } else {
                    "query_recent_orders"
                };
                for row in b.call_method1(method, (symbol,))?.try_iter()? {
                    emit(&row?)?;
                }
            }
        }
        "recent_trades" | "order_trades" => {
            let rows = if name == "recent_trades" {
                b.call_method1("query_recent_trades", (symbol,))?
            } else {
                b.call_method1("query_trades", (symbol, id))?
            };
            trades(c, &rows)?;
        }
        "market_connect" => {}
        "subscribe" if args["symbols"].as_array().is_some_and(Vec::is_empty) => {}
        "quotes" | "subscribe" => {
            meter(py, c, "query_depth_market_data")?;
            let mut symbols: Vec<String> = serde_json::from_value(args["symbols"].take())
                .map_err(|_| PyValueError::new_err("行情合约列表无效"))?;
            for key in &mut symbols {
                if let Some(exchange) = args["contracts"][key.as_str()]["exchange"].as_str() {
                    if !key.contains('.') {
                        *key = format!("{exchange}.{key}");
                    }
                }
            }
            let values = if market_only {
                let timeout = args["timeout"]
                    .as_f64()
                    .ok_or_else(|| PyValueError::new_err("缺少行情超时"))?;
                let options = PyDict::new(py);
                options.set_item("timeout", timeout)?;
                b.call_method("snapshot", (symbols,), Some(&options))?
            } else {
                if name == "subscribe" {
                    b.call_method1("initialize_websocket", (&symbols,))?;
                }
                b.call_method1("get_market_data", (symbols,))?
            };
            for (_, item) in values.cast::<PyDict>()?.iter() {
                if !item.is_none() {
                    rows::quote(&item, |q| unsafe {
                        c.quotes.unwrap()(c.ctx, q, 1);
                        Ok(())
                    })?;
                }
            }
        }
        "instruments" => {
            meter(py, c, "query_instruments")?;
            let items = b.call_method1(
                "download_instruments",
                (json_to_py(py, &args["keys"])?, args["by_product"] == true),
            )?;
            let mut rows = Vec::new();
            for item in items.try_iter()? {
                rows.push(snapshot(&item?, "_snapshot_json")?);
            }
            return Ok(Value::Array(rows));
        }
        "instrument_rules" => {
            let items = b.call_method1("instrument_rules", (json_to_py(py, &args)?,))?;
            let mut rules = serde_json::Map::new();
            for (key, row) in items.cast::<PyDict>()?.iter() {
                rules.insert(key.extract()?, snapshot(&row, "_snapshot_json")?);
            }
            return Ok(Value::Object(rules));
        }
        "select_equity" => {
            return Ok(json!(b
                .call_method1("select_equity", (json_to_py(py, &args)?,))?
                .extract::<bool>()?))
        }
        _ => {
            return Err(pyo3::exceptions::PyNotImplementedError::new_err(format!(
                "交易接口不支持 {name}"
            )))
        }
    }
    Ok(Value::Null)
}

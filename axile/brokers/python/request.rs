use super::*;
use crate::runtime::{
    catalog::InstrumentRules,
    ledger::{assets::PyAssets, TradeData},
    price::PriceData,
};
use pyo3::types::PyTuple;

pub(super) unsafe extern "C" fn query(
    handle: Handle,
    name: AxStr,
    args: AxStr,
    call: *const AxCall,
) -> i32 {
    invoke(handle, call, |b, c| {
        let value = request(
            b,
            c,
            text(&name)?,
            json_arg(&args)?,
            (*handle.cast::<Adapter>()).market_only,
        )?;
        if !value.is_null() {
            c.result.unwrap()(c.ctx, s(&value.to_string()));
        }
        Ok(())
    })
}

fn meter(c: &AxCall, name: &str) -> PyResult<()> {
    if unsafe { c.meter.unwrap()(c.ctx, s(name), AxStr::default()) } != 0 {
        return Err(PyRuntimeError::new_err("账户请求受限"));
    }
    Ok(())
}
fn trades(c: &AxCall, items: &Bound<'_, PyAny>) -> PyResult<()> {
    for t in items.try_iter()? {
        let t = t?;
        let row = rows::trade(t.cast::<TradeData>()?.get(), None);
        unsafe {
            c.trades.unwrap()(c.ctx, &row, 1);
        }
    }
    Ok(())
}
fn request(
    b: &Bound<'_, PyAny>,
    c: &AxCall,
    name: &str,
    args: Value,
    market_only: bool,
) -> PyResult<Value> {
    let py = b.py();
    let symbol = args["symbol"].as_str();
    let id = args["order_id"].as_str();
    match name {
        "state" => {
            let read = |name: &str| codec::payload(&b.call_method0(name)?);
            return Ok(json!({
                "connected":read("is_connected")?,"revision":read("connection_revision")?,
                "recovering":read("connection_recovery_in_progress")?,"market_status":read("market_status")?,
                "account_mark":read("account_mark")?,"split_positions":read("split_positions")?,
                "parameter_model":b.getattr("parameter_model")?.getattr("value")?.extract::<String>()?,
            }));
        }
        "connect" => {
            if args["login"] == true {
                b.call_method0("login")?;
            }
            b.call_method0("connect")?;
        }
        "assets" => {
            meter(c, "query_account")?;
            let result = b.call_method1(
                "account_snapshot",
                (args["refresh"] == true, args["execution_id"].as_str()),
            )?;
            let pair = result.cast::<PyTuple>()?;
            let basis = pair.get_item(0)?.cast::<PyAssets>()?.get().basis()?;
            trades(c, &pair.get_item(1)?)?;
            return Ok(
                json!({"snapshot":axile_accounting::assets::map_payload(basis,|p|p.for_display().to_owned())}),
            );
        }
        "order" | "open_orders" | "recent_orders" => {
            let emit = |item: &Bound<'_, PyAny>| {
                rows::order(item.cast::<OrderData>()?.get(), |o| unsafe {
                    c.orders.unwrap()(c.ctx, o, 1)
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
        "quotes" | "subscribe" => {
            meter(c, "query_depth_market_data")?;
            let symbols = json_to_py(py, &args["symbols"])?;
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
                    rows::quote(item.cast::<PriceData>()?.get(), |q| unsafe {
                        c.quotes.unwrap()(c.ctx, q, 1)
                    });
                }
            }
        }
        "instruments" => {
            meter(c, "query_instruments")?;
            let items = b.call_method1(
                "download_instruments",
                (json_to_py(py, &args["keys"])?, args["by_product"] == true),
            )?;
            return Ok(json!(items.extract::<Vec<crate::pb::Instrument>>()?));
        }
        "instrument_rules" => {
            let items = b.call_method1("instrument_rules", (json_to_py(py, &args)?,))?;
            return Ok(json!(items
                .extract::<std::collections::HashMap<String, InstrumentRules>>(
                )?));
        }
        "select_equity" => {
            return codec::payload(&b.call_method1("select_equity", (json_to_py(py, &args)?,))?)
        }
        _ => {
            return Err(pyo3::exceptions::PyNotImplementedError::new_err(format!(
                "交易接口不支持 {name}"
            )))
        }
    }
    Ok(Value::Null)
}

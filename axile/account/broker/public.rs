//! Public data sessions share no trading credentials or account state.
use super::*;
use std::{collections::HashMap, sync::LazyLock};

struct Market {
    broker: Broker,
    session: Session,
    connected: Mutex<bool>,
}

type Key = (String, Value);
static MARKETS: LazyLock<Mutex<HashMap<Key, Arc<Market>>>> = LazyLock::new(Default::default);

pub(in crate::runtime) fn close() {
    let sessions = std::mem::take(&mut *MARKETS.lock().unwrap());
    drop(sessions);
}

pub(in crate::runtime) fn read(
    entry: &Entry,
    info: &Value,
    id: &str,
    config: Value,
    operation: &str,
    args: &Value,
) -> Result<Response> {
    if !matches!(
        operation,
        "subscribe" | "signal_quotes" | "history_prices" | "income_start" | "signal_contract"
    ) {
        return Err(Error::invalid("未知的公开行情查询"));
    }
    let key = (id.to_owned(), config);
    let market = {
        let mut markets = MARKETS.lock().unwrap();
        if let Some(m) = markets.get(&key) {
            m.clone()
        } else {
            let preset = info["defaults"]["account_control_preset"]
                .as_str()
                .unwrap_or("default");
            let (broker, session) = Broker::standalone(entry, id, key.1.clone(), preset, true)?;
            let market = Arc::new(Market {
                broker,
                session,
                connected: Mutex::new(false),
            });
            markets.insert(key.clone(), market.clone());
            market
        }
    };
    let request = |op, params: &Value| market.broker.request(op, params, Some(&market.session));
    let result = (|| {
        if operation == "subscribe" {
            let mut connected = market.connected.lock().unwrap();
            if !*connected {
                request("market_connect", &Value::Null)?;
                *connected = true;
            }
        }
        let mut response = request(operation, args)?;
        if operation == "signal_quotes" {
            for q in &mut response.quotes {
                q.follow_events = serde_json::from_value(response.value[&q.row.0].take())?;
            }
        }
        Ok(response)
    })();
    if result.is_err() {
        let mut cache = MARKETS.lock().unwrap();
        if cache.get(&key).is_some_and(|m| Arc::ptr_eq(m, &market)) {
            cache.remove(&key);
        }
    }
    result
}

// Account RPC and the setup process must apply the same public-field projection.
pub(in crate::runtime) fn query(entry: &Entry, info: &Value, req: &Value) -> Value {
    let id = req["broker_type"].as_str().unwrap_or_default();
    let op = req["op"].as_str().unwrap_or_default();
    let result = (|| -> Result<Value> {
        if op == "income" {
            return Ok(read(entry, info, id, json!({}), "income_start", &Value::Null)?.value);
        }
        let source = &req[if op == "quotes" {
            "config"
        } else {
            "account_config"
        }];
        let fields = info["market_fields"]
            .as_array()
            .ok_or_else(|| Error::invalid("该交易接口不支持独立行情"))?;
        let mut config = json!({});
        for key in fields.iter().filter_map(Value::as_str) {
            if let Some(v) = source.get(key) {
                config[key] = v.clone();
            }
        }
        match op {
            "quotes" => {
                let args =
                    json!({"symbols":req["symbols"],"contracts":{},"timeout":req["timeout"]});
                let response = read(entry, info, id, config, "subscribe", &args)?;
                let mut rows = json!({});
                for row in response.quotes {
                    rows[&row.row.0] = row.payload();
                }
                Ok(rows)
            }
            "history" if info["history_prices"] == true => {
                let mut rows = json!({});
                let closes = req["closes"]
                    .as_object()
                    .ok_or_else(|| Error::invalid("缺少收盘时间"))?;
                for (symbol, times) in closes {
                    let args = json!({"symbol":symbol,"closes":times,"currency":req["currency"]});
                    let mut rates =
                        read(entry, info, id, config.clone(), "history_prices", &args)?.value;
                    rates
                        .as_object_mut()
                        .ok_or_else(|| Error::invalid("历史行情无效"))?
                        .retain(|_, price| price.as_f64().is_some_and(|p| p > 0.));
                    rows[symbol] = rates;
                }
                Ok(rows)
            }
            _ => Err(Error::invalid("交易接口不支持该查询")),
        }
    })();
    match result {
        Ok(value) => json!({"result":value}),
        Err(e) if op == "history" && e.code != tonic::Code::InvalidArgument => {
            json!({"status":502,"detail":"历史行情查询失败，请稍后重试"})
        }
        Err(e) => json!({"status":match e.code {
            tonic::Code::InvalidArgument=>422,tonic::Code::DeadlineExceeded=>504,_=>503
        },"detail":e.message}),
    }
}

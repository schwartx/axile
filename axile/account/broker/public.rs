//! 独立行情只接收清单声明的字段，不持有交易账户。
use super::*;
use std::{
    collections::HashMap,
    sync::{LazyLock, OnceLock},
};

type Market = OnceLock<Result<(Broker, Session)>>;
type Key = (String, Value);
static MARKETS: LazyLock<Mutex<HashMap<Key, Arc<Market>>>> = LazyLock::new(Default::default);

pub fn close() {
    let sessions = std::mem::take(&mut *MARKETS.lock().unwrap());
    drop(sessions);
}

pub(crate) fn market_config(plugin: &Plugin, source: &Value) -> Result<Value> {
    let fields = plugin.manifest["market_fields"]
        .as_array()
        .ok_or_else(|| Error::invalid("该交易接口不支持独立行情"))?;
    let mut config = json!({});
    for key in fields.iter().filter_map(Value::as_str) {
        if let Some(value) = source.get(key) {
            config[key] = value.clone();
        }
    }
    Ok(config)
}

pub(in crate::runtime) fn signal_events(response: &mut Response, args: &Value) -> Result<()> {
    let ids = response.value["depth_ids"]
        .as_object()
        .ok_or_else(|| Error::invalid("行情缺少盘口编号表"))?;
    if args["include_depth_ids"] == true
        && ids.values().any(|id| id.as_i64().is_none_or(|v| v <= 0))
    {
        return Err(Error::invalid("盘口更新编号无效"));
    }
    let mut events: HashMap<String, _> = serde_json::from_value(response.value["events"].take())?;
    for q in &mut response.quotes {
        q.follow_events = events.remove(&q.row.0);
    }
    Ok(())
}

pub fn read(
    plugin: &Plugin,
    source: &Value,
    operation: &'static str,
    args: &Value,
) -> Result<Response> {
    let config = match operation {
        "income_start" | "signal_contract" | "signal_parameters" => json!({}),
        "securities" | "subscribe" | "signal_quotes" | "history_prices" => {
            market_config(plugin, source)?
        }
        _ => return Err(Error::invalid("未知的公开行情查询")),
    };
    let key = (plugin.id().to_owned(), config);
    // 相同配置只创建一次会话，调用插件时不持有全局锁。
    let market = MARKETS
        .lock()
        .unwrap()
        .entry(key.clone())
        .or_default()
        .clone();
    let result = (|| {
        let (broker, session) = market
            .get_or_init(|| Broker::standalone(plugin, &key.1, true))
            .as_ref()
            .map_err(Clone::clone)?;
        let mut response = broker.request(operation, args, Some(session), None)?;
        if operation == "income_start" {
            // 可查起点和已结束的交易日必须依据同一个柜台时钟。
            response.value = json!({
                "first": response.value,
                "today": broker.host.clock.shanghai().date_naive().to_string(),
            });
        }
        if operation == "signal_quotes" {
            signal_events(&mut response, args)?;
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

pub(in crate::runtime) fn query(plugin: &Plugin, req: &Value) -> Value {
    let op = req["op"].as_str().unwrap_or_default();
    let result = (|| -> Result<Value> {
        match op {
            "securities" if plugin.id() == "gm" => {
                Ok(read(plugin, &req["config"], "securities", &json!({"symbols":[]}))?.value)
            }
            "income" => Ok(read(plugin, &Value::Null, "income_start", &Value::Null)?.value),
            "signal_quotes" | "quotes" => {
                let (operation, args) = if op == "signal_quotes" {
                    (
                        "signal_quotes",
                        json!({"symbols":req["symbols"],"starts":{}}),
                    )
                } else {
                    (
                        "subscribe",
                        json!({"symbols":req["symbols"],"contracts":{},"timeout":req["timeout"],"allow_partial":req["allow_partial"]}),
                    )
                };
                let response = read(plugin, &req["config"], operation, &args)?;
                let mut rows = json!({});
                for row in response.quotes {
                    rows[&row.row.0] = row.payload();
                }
                Ok(rows)
            }
            "history" if plugin.manifest["history_prices"] == true => {
                let mut rows = json!({});
                let closes = req["closes"]
                    .as_object()
                    .ok_or_else(|| Error::invalid("缺少收盘时间"))?;
                for (symbol, times) in closes {
                    let args = json!({"symbol":symbol,"closes":times,"currency":req["currency"]});
                    let mut rates =
                        read(plugin, &req["account_config"], "history_prices", &args)?.value;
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

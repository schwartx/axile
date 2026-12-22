//! 内置飞书卡片。样例只替换成交和目标数量，资产与执行通知共用同一个投影。
use axile_storage::server::execution_notification_context;
use serde_json::{json, Value};

pub(super) fn account(context: &Value) -> Result<Value, String> {
    if context["event_type"] == "supplement.cancelled" {
        let text = format!(
            "账户：{}\n原因：{}\n请求时间：{}",
            context["account"]["name"].as_str().unwrap_or_default(),
            context["supplement"]["reason"].as_str().unwrap_or_default(),
            context["supplement"]["cancel_requested_at"]
                .as_str()
                .unwrap_or_default()
        );
        return Ok(
            json!({"header":{"title":{"tag":"plain_text","content":"剩余补发已取消"}},
                "elements":[{"tag":"markdown","content":text}]}),
        );
    }
    let fields = context["default_feishu_variables"]
        .as_object()
        .ok_or("缺少默认通知数据")?;
    let mut data = json!({});
    for key in [
        "account_mark",
        "dt",
        "algorithm",
        "total_assets",
        "available_cash",
        "market_value",
        "positions",
        "trades",
    ] {
        data[key] = fields
            .get(key)
            .ok_or_else(|| format!("缺少默认通知数据: {key}"))?
            .clone();
    }
    Ok(json!({"type":"template","data":{"template_id":"AAqRUQhyOM90g","template_variable":data}}))
}

pub(super) fn sample(profile: &Value, assets: &Value, time: &str) -> Result<Value, String> {
    let mut symbols = json!({});
    let mut count = 0;
    for position in assets["positions"].as_array().into_iter().flatten().take(2) {
        let volume = position["volume"].as_f64().unwrap_or_default();
        if volume <= 0.0 {
            continue;
        }
        let mut price = position["avg_price"].as_f64().unwrap_or_default();
        if price <= 0.0 {
            let multiple = position["volume_multiple"]
                .as_f64()
                .filter(|v| *v != 0.0)
                .unwrap_or(1.0);
            if multiple > 0.0 {
                price = position["market_value"].as_f64().unwrap_or_default() / (volume * multiple);
            }
        }
        if price <= 0.0 {
            continue;
        }
        count += 1;
        let (side, traded, target) = if count == 1 {
            ("BUY", volume, volume * 2.0)
        } else {
            ("SELL", volume / 2.0, volume / 2.0)
        };
        let symbol = position["symbol"].as_str().ok_or("持仓缺少品种")?;
        let order = format!("sample-order-{count}");
        symbols[symbol] = json!({
            "status":"SUCCEEDED","target_volume":target,
            "orders":[{"symbol":symbol,"order_id":order,"direction":side,"status":"FILLED"}],
            "trades":[{"symbol":symbol,"order_id":order,"trade_id":format!("sample-trade-{count}"),
                "trade_time":time,"trade_volume":traded,"trade_price":price}]
        });
    }
    let mark = format!("{}（样例）", profile["name"].as_str().unwrap_or_default());
    let context = execution_notification_context(&json!({
        "account_mark":mark,"now":time,"result":{
            "inputs":{"algorithm":profile["algorithm"]},"account_assets":assets,
            "symbol_results":symbols,"status":"SUCCEEDED","broker_type":profile["broker_type"]
        }
    }))
    .map_err(|e| e.error)?;
    account(&context)
}

fn quota(context: &Value, name: &str) -> Value {
    let quota = &context["quota"];
    let title = if context["is_test"] == true {
        "系统告警试跑"
    } else {
        "账户额度预警"
    };
    let operation = if quota["operation"] == "place_order" {
        "报单"
    } else {
        "撤单"
    };
    let content = format!(
        "**账户：** {name}\n**操作：** {operation}\n**已用：** {} / {} 次\n**剩余：** {} 次\n\
         **预警线：** {}%（{} 次）\n**统计日期：** {}（{}）\n**触发时间：** {}\n**执行：** {}\n\
         **口径：** Axile 本地流控放行次数，不代表柜台受理或成交次数。\n\
         本消息仅提醒用量，实际请求继续按现有额度规则处理。",
        quota["used"],
        quota["limit"],
        quota["remaining"],
        quota["warning_percent"],
        quota["threshold_count"],
        quota["control_date"].as_str().unwrap_or_default(),
        quota["timezone"].as_str().unwrap_or_default(),
        context["occurred_at"].as_str().unwrap_or_default(),
        context["execution_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("无")
    );
    json!({"header":{"title":{"tag":"plain_text","content":title},"template":"orange"},
        "elements":[{"tag":"markdown","content":content}]})
}

pub(super) fn system(context: &Value, ip: &str, time: &str) -> Value {
    let name = context["account"]["name"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("未指定");
    if context["event_type"] == "account_control.warning" {
        return quota(context, name);
    }
    let external = if ip.is_empty() || context["event_type"] == "account_connection_failure" {
        "**无法获取IP**"
    } else {
        ip
    };
    let info =
        format!("**⏰ 发生时间:** {time}  \n**👤 账户名称:** {name}  \n**🌐 外部IP:** {external}");
    let details = &context["error"];
    let message = details["message"].as_str().unwrap_or_default();
    let (title, color, error) = if context["event_type"] == "account_connection_failure" {
        let text = if message.is_empty() {
            "账户连接不可用"
        } else {
            message
        };
        ("账户连接告警", "orange", text.to_owned())
    } else {
        let trace = details["traceback"].as_str().unwrap_or_default();
        (
            "🚨 系统错误通知",
            "red",
            format!("{message}\n\n堆栈跟踪:\n{trace}"),
        )
    };
    let error = error.trim();
    let preview = error.split('\n').next().unwrap_or_default();
    json!({"header":{"title":{"tag":"plain_text","content":title},"template":color},"elements":[
        {"tag":"markdown","content":format!("📋 **基本信息**\n{info}")},
        {"tag":"hr"},
        {"tag":"markdown","content":format!("🔴 **错误预览:**\n {preview}")},
        {"tag":"markdown","content":format!("📝 **详细信息**\n\n```\n{error}\n```")},
        {"tag":"hr"},
        {"tag":"markdown","content":"⚠️ **处理建议**\n请立即检查系统状态，确认错误原因并及时处理。\n<at id=all></at> **请关注此错误**"}
    ]})
}

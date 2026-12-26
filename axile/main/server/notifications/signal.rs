//! 调仓信号使用入队时的持仓、账本和价格。与公开脚本保持同一金额舍入和卡片体积限制。
use std::fmt::Write;

use chrono::DateTime;
use rust_decimal::{Decimal, RoundingStrategy};
use serde_json::{json, Value};

type Result<T> = std::result::Result<T, String>;
const RANGE: &str = "调仓数据超出范围";

fn number(value: &Value) -> Result<Decimal> {
    value
        .to_string()
        .parse()
        .map_err(|_| "调仓数据缺少有效数值".into())
}

fn grouped(value: Decimal, digits: u32) -> String {
    let text = format!("{:.*}", digits as usize, value.round_dp(digits));
    let integer = text.split('.').next().unwrap_or_default();
    let mut formatted = String::new();
    let start = if text.starts_with('-') { 1 } else { 0 };
    for (index, ch) in integer.char_indices() {
        if index > start && (integer.len() - index).is_multiple_of(3) {
            formatted.push(',');
        }
        formatted.push(ch);
    }
    formatted.push_str(&text[integer.len()..]);
    formatted
}

fn quantity(mut value: Decimal, mut unit: &str, lots: bool, signed: bool) -> String {
    let hundred = Decimal::from(100);
    if lots && unit == "股" && value % hundred == Decimal::ZERO {
        value /= hundred;
        unit = "手";
    }
    let sign = if signed && value > Decimal::ZERO {
        "+"
    } else {
        ""
    };
    let value = value.normalize();
    format!("{sign}{} {unit}", grouped(value, value.scale()))
        .trim_end()
        .to_owned()
}

fn money(value: Decimal) -> String {
    grouped(value, if value.fract().is_zero() { 0 } else { 2 })
}

fn percent(value: Decimal, total: Decimal) -> Result<String> {
    let ratio = value
        .checked_div(total)
        .and_then(|n| n.checked_mul(Decimal::from(100)))
        .ok_or(RANGE)?;
    Ok(format!("{:.2}%", ratio.round_dp(2)))
}

fn plain(text: &str) -> Value {
    json!({"tag":"plain_text","content":text})
}

fn line(text: &str) -> Value {
    json!({"tag":"div","text":plain(text)})
}

fn markdown(text: &str) -> String {
    let mut output = String::new();
    for ch in text.chars() {
        match ch {
            '*' | '_' | '~' | '`' | '[' | ']' | '#' => {
                write!(&mut output, "&#{};", ch as u32).unwrap()
            }
            '&' => output.push_str("&amp;"),
            '>' => output.push_str("&gt;"),
            '<' => output.push_str("&lt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&#x27;"),
            _ => output.push(ch),
        }
    }
    output
}

fn panel(title: &str, mut elements: Vec<Value>, expanded: bool, omitted: usize) -> Value {
    if omitted > 0 {
        elements.push(line(&format!(
            "另有 {omitted} 项，请在 Axile 的「调仓记录」中查看。"
        )));
    }
    json!({"tag":"collapsible_panel","expanded":expanded,
        "header":{"title":plain(title),
            "icon":{"tag":"standard_icon","token":"down-small-ccm_outlined","size":"16px 16px"},
            "icon_position":"right","icon_expanded_angle":180},
        "border":{"color":"grey","corner_radius":"8px"},"padding":"8px",
        "vertical_spacing":"6px","elements":elements})
}

fn ledger_line(ledger: &Value, stock: bool) -> Result<Value> {
    let equity = number(&ledger["equity"])?;
    let cash = number(&ledger["cash"])?;
    let mut fields = vec![
        format!("权益 {}", money(equity)),
        format!("可用资金 {}", money(cash)),
    ];
    if let Some(margin) = ledger.get("margin") {
        fields.push(format!("保证金 {}", money(number(margin)?)));
        fields.push(format!(
            "资金费支出 {}",
            money(number(&ledger["report"]["funding"])?)
        ));
    }
    if stock && ledger["status"] == "settled" && equity > Decimal::ZERO {
        fields.push(format!(
            "总仓位 {}",
            percent(equity.checked_sub(cash).ok_or(RANGE)?, equity)?
        ));
    }
    Ok(line(&fields.join(" · ")))
}

fn column(text: String, weight: u8, align: &str) -> Value {
    json!({"tag":"column","width":"weighted","weight":weight,
        "elements":[{"tag":"markdown","content":text,"text_align":align}]})
}

fn comparison(label: &str, diff: &Value, unit: &str, limit: usize) -> Result<Value> {
    let mut lines = Vec::new();
    let mut omitted = 0;
    if let Some(changes) = diff["changes"].as_object() {
        omitted = changes.len().saturating_sub(limit);
        for (symbol, change) in changes.iter().take(limit) {
            let before = quantity(number(&change["before"])?, unit, false, false);
            let after = quantity(number(&change["after"])?, unit, false, false);
            lines.push(line(&format!("{symbol}  {before} → {after}")));
        }
    }
    if lines.is_empty() {
        lines.push(line(match diff["status"].as_str() {
            Some("first") => "首次生成",
            Some("missing") => "上一节点无结果",
            Some("unknown") => "实仓未知",
            _ if label == "较上一节点" => "无变化",
            _ => "已对齐目标",
        }));
    }
    Ok(panel(label, lines, false, omitted))
}

struct Signal<'a> {
    data: &'a Value,
    unit: &'a str,
    stock: bool,
    orders: Vec<(&'a str, Decimal)>,
    other_targets: Vec<(&'a str, Decimal)>,
    error: Option<&'a str>,
}

impl<'a> Signal<'a> {
    fn read(data: &'a Value, stock: bool) -> Result<Self> {
        let error = data["execution"]["error"]
            .as_str()
            .filter(|v| !v.is_empty());
        let mut signal = Self {
            data,
            stock,
            unit: data["quantity_unit"].as_str().unwrap_or_default(),
            orders: Vec::new(),
            other_targets: Vec::new(),
            error,
        };
        if error.is_some() {
            return Ok(signal);
        }
        let diff = &data["adjustment"];
        let compared = diff["kind"] == "order" && diff["status"] == "compared";
        if compared {
            for (symbol, change) in diff["changes"].as_object().into_iter().flatten() {
                let delta = number(&change["delta"])?;
                if !delta.is_zero() {
                    signal.orders.push((symbol, delta));
                }
            }
        }
        for (symbol, value) in data["targets"]["current"].as_object().into_iter().flatten() {
            let target = number(value)?;
            let ordered = compared
                && diff["changes"][symbol]["delta"]
                    .as_f64()
                    .is_some_and(|v| v != 0.0);
            if !target.is_zero() && !ordered {
                signal.other_targets.push((symbol, target));
            }
        }
        Ok(signal)
    }

    fn status(&self) -> Result<(&'static str, &'static str)> {
        if self.error.is_some() {
            return Ok(("信号生成失败", "orange"));
        }
        let ledger = &self.data["follow_ledger"];
        if ledger.is_object() && ledger["status"] != "settled" {
            let label = match ledger["status"].as_str() {
                Some("insufficient_cash") => "资金不足，本次未模拟成交",
                Some("long_only") => "目标含空头，本次未模拟成交",
                Some("partial") => "模拟部分成交",
                Some("rejected") => "模拟未成交",
                Some("liquidating") => "模拟强平未完成",
                Some("liquidated") => "模拟已强平",
                _ => return Err("未知信号账本状态".into()),
            };
            return Ok((label, "orange"));
        }
        let diff = &self.data["adjustment"];
        if diff["kind"] == "order" && diff["status"] == "compared" && self.orders.is_empty() {
            return Ok(("无需调仓", "grey"));
        }
        Ok((
            if ledger.is_object() {
                "信号持仓已更新"
            } else {
                "信号已生成"
            },
            "blue",
        ))
    }

    fn order(&self, symbol: &str, delta: Decimal) -> Result<[Value; 2]> {
        let (side, color) = if delta > Decimal::ZERO {
            ("买入", "red")
        } else {
            ("卖出", "green")
        };
        let target = self.data["targets"]["current"]
            .get(symbol)
            .map(number)
            .transpose()?
            .unwrap_or_default();
        let target_text = markdown(&quantity(target, self.unit, self.stock, false));
        let instruction = markdown(&quantity(delta, self.unit, self.stock, true));
        let left = format!(
            "**{}**　<font color='grey'>目标 {target_text}</font>",
            markdown(symbol)
        );
        let right = format!("**<font color='{color}'>{side} {instruction}</font>**");
        let heading = json!({"tag":"column_set","flex_mode":"none","horizontal_spacing":"8px",
            "columns":[column(left,3,"left"),column(right,2,"right")]});

        let ledger = &self.data["follow_ledger"];
        let price = self.data["settlement_prices"]
            .get(symbol)
            .filter(|v| !v.is_null())
            .map(number)
            .transpose()?;
        let mut fields = if let Some(quote) = price {
            let label = if ledger.is_object() && ledger["status"] != "settled" {
                "测算价 "
            } else {
                ""
            };
            let amount = delta
                .abs()
                .checked_mul(quote)
                .ok_or(RANGE)?
                .round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero);
            vec![
                format!(
                    "{label}¥{}",
                    grouped(quote, quote.normalize().scale().max(2))
                ),
                format!("金额 ¥{}", money(amount)),
            ]
        } else {
            vec!["参考价 —".to_owned(), "金额 —".to_owned()]
        };
        if ledger["status"] == "settled" {
            let equity = number(&ledger["equity"])?;
            if target.is_zero() {
                fields.push("清仓".into());
            } else if let Some(price) = price.filter(|_| equity > Decimal::ZERO) {
                fields.push(format!(
                    "权重 {}",
                    percent(target.checked_mul(price).ok_or(RANGE)?, equity)?
                ));
            }
        }
        let text = format!("<font color='grey'>{}</font>", fields.join(" · "));
        Ok([
            heading,
            json!({"tag":"markdown","content":text,"text_size":"notation"}),
        ])
    }

    fn elements(&self, limit: usize) -> Result<Vec<Value>> {
        if let Some(error) = self.error {
            return Ok(vec![line(error)]);
        }
        let mut elements = Vec::new();
        let ledger = &self.data["follow_ledger"];
        if ledger.is_object() {
            elements.push(ledger_line(ledger, self.stock)?);
        }
        let count = self.orders.len();
        if count > 0 {
            let mut details = Vec::new();
            for (symbol, delta) in self.orders.iter().take(limit) {
                if !details.is_empty() {
                    details.push(json!({"tag":"hr"}));
                }
                details.extend(self.order(symbol, *delta)?);
            }
            elements.push(panel(
                &format!("调仓明细 · {count} 项"),
                details,
                true,
                count.saturating_sub(limit),
            ));
        }
        let other = self.other_targets.len();
        if other > 0 {
            let lines = self
                .other_targets
                .iter()
                .take(limit)
                .map(|(symbol, value)| {
                    line(&format!(
                        "{symbol} · {}",
                        quantity(*value, self.unit, self.stock, false)
                    ))
                })
                .collect();
            let label = if count > 0 {
                "其他目标持仓"
            } else {
                "目标持仓"
            };
            elements.push(panel(
                &format!("{label} · {other} 个品种"),
                lines,
                count == 0,
                other.saturating_sub(limit),
            ));
        } else if count == 0 {
            elements.push(line(if self.data["targets"]["current"].is_null() {
                "尚未计算目标持仓"
            } else {
                "目标空仓"
            }));
        }
        let diff = &self.data["adjustment"];
        if diff["kind"] == "order" {
            if diff["status"] != "compared" {
                let reason = if diff["status"] == "unknown" {
                    "持仓未知"
                } else {
                    "持仓或目标含空头"
                };
                elements.push(line(&format!("{reason}，无法生成下单指示")));
            }
        } else if diff.is_object() {
            elements.push(comparison("待调整", diff, self.unit, limit)?);
        }
        let change = &self.data["node_change"];
        if change.is_object() {
            elements.push(comparison("较上一节点", change, self.unit, limit)?);
        }
        Ok(elements)
    }
}

// 让同一条记录用公开 Python 函数推送时，仍展示相同数量的明细。
// json.dumps 默认把非 ASCII 字符转成 UTF-16 转义，并在冒号、逗号后加空格。
fn encoded_len(value: &Value) -> usize {
    match value {
        Value::Array(items) => items
            .iter()
            .map(|v| encoded_len(v) + 2)
            .sum::<usize>()
            .max(2),
        Value::Object(fields) => fields
            .iter()
            .map(|(k, v)| k.len() + 6 + encoded_len(v))
            .sum::<usize>()
            .max(2),
        Value::String(text) => {
            2 + text
                .chars()
                .map(|c| match c {
                    '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' | '"' | '\\' => 2,
                    ' '..='~' => 1,
                    _ => 6 * c.len_utf16(),
                })
                .sum::<usize>()
        }
        _ => value.to_string().len(),
    }
}

pub(super) fn card(data: &Value, brokers: &Value) -> Result<Value> {
    let account = &data["account"];
    let market = account["market"].as_str().unwrap_or_default();
    let selected = brokers
        .as_object()
        .into_iter()
        .flatten()
        .map(|(_, v)| &v["market"])
        .find(|m| m["id"] == market);
    let signal = Signal::read(data, market == "cn_stock")?;
    let (status, color) = signal.status()?;
    let test = if data["is_test"] == true {
        "【测试】"
    } else {
        ""
    };
    let name: String = account["name"]
        .as_str()
        .unwrap_or_default()
        .chars()
        .take(48)
        .collect();
    let title = format!("{test}{name} · 调仓信号");
    let execution = &data["execution"];
    let trigger = match execution["trigger_source"].as_str() {
        Some("manual") => "手动生成",
        Some("scheduler") => "定时生成",
        _ => "",
    };
    let mut timestamp = String::new();
    if let Some(at) = execution["notified_at"]
        .as_str()
        .filter(|v| !v.is_empty())
        .or_else(|| data["scheduled_at"].as_str())
        .filter(|v| !v.is_empty())
    {
        let time =
            DateTime::from_timestamp_micros(axile_storage::parse_time_us(at)?).ok_or(RANGE)?;
        timestamp = time
            .with_timezone(&chrono_tz::Asia::Shanghai)
            .format("%m-%d %H:%M")
            .to_string();
    }
    let label = selected
        .and_then(|v| v["label"].as_str())
        .unwrap_or(match market {
            "cn_stock" => "A股",
            "cn_futures" => "期货",
            _ => market,
        });
    let subtitle = [label, trigger, &timestamp, status]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    for limit in [30, 15, 5, 1] {
        let card = json!({"schema":"2.0",
            "config":{"update_multi":true,"width_mode":"compact","summary":{"content":format!("{title} · {status}")}},
            "header":{"title":plain(&title),"subtitle":plain(&subtitle),"template":color},
            "body":{"padding":"8px 12px","vertical_spacing":"8px","elements":signal.elements(limit)?}
        });
        if encoded_len(&card) + r#"{"msg_type": "interactive", "card": }"#.len() <= 19_000 {
            return Ok(card);
        }
    }
    Err("调仓信号卡片超过飞书消息体积限制".into())
}

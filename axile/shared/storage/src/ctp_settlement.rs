//! CTP 结算单正文解析。资金状况与逐笔成交分开读取，避免重复计入。
use crate::{analysis::failure, error::AnalysisError};
use regex::Regex;
use std::sync::LazyLock;

static DATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*日期\s*(?:Date)?\s*[:：]\s*(\d{8})\b").unwrap());
static EQUITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:客户权益|当日权益|期末权益)\s*(?:[A-Za-z ]+)?[：:]\s*([-+0-9,.]+)").unwrap()
});

pub fn trading_day<'a>(content: &'a str, day: &'a str) -> Result<&'a str, &'static str> {
    let Some(date) = DATE.captures(content) else {
        return Ok(day);
    };
    let body = date.get(1).unwrap().as_str();
    if !day.is_empty() && day != body {
        return Err("结算单正文日期与柜台交易日不符");
    }
    Ok(body)
}

pub struct Trade {
    pub key: String,
    pub direction: &'static str,
    pub offset: &'static str,
    pub price: f64,
    pub volume: f64,
    pub amount: f64,
    pub multiplier: Option<f64>,
}

fn number(text: &str) -> Option<f64> {
    text.replace(',', "")
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
}

pub fn equity(content: &str) -> Result<Option<f64>, AnalysisError> {
    EQUITY
        .captures(content)
        .map(|m| number(&m[1]).ok_or_else(|| failure("INVALID_REQUEST", "结算单权益无效")))
        .transpose()
}

fn exchange(name: &str) -> Option<&'static str> {
    Some(match name {
        "大商所" => "DCE",
        "郑商所" => "CZCE",
        "上期所" => "SHFE",
        "中金所" => "CFFEX",
        "能源中心" => "INE",
        "广期所" => "GFEX",
        _ => return None,
    })
}

fn trade(day: &str, header: &[&str], fields: &[&str]) -> Option<Trade> {
    if header.len() != fields.len() {
        return None;
    }
    let field = |name: &str| header.iter().position(|h| *h == name).map(|i| fields[i]);
    let exchange = exchange(field("交易所")?)?;
    let symbol = field("合约")?;
    let id = field("成交序号")?;
    let direction = match field("买/卖")? {
        "买" => "0",
        "卖" => "1",
        _ => return None,
    };
    let offset = match field("开平")? {
        "开" => "0",
        "平" => "1",
        "平今" => "3",
        "平昨" => "4",
        _ => return None,
    };
    let price = number(field("成交价")?)?;
    let volume = number(field("手数")?)?;
    let amount = number(field("手续费")?)?;
    if symbol.is_empty() || id.is_empty() || price <= 0.0 || volume <= 0.0 || amount < 0.0 {
        return None;
    }
    let multiplier = match field("成交额") {
        None | Some("") => None,
        Some(text) => {
            let m = number(text)? / (price * volume);
            (m > 0.0 && (m - m.round()).abs() < 1e-6).then_some(m.round())
        }
    };
    Some(Trade {
        key: format!("{exchange}:{day}:{symbol}:{id}"),
        direction,
        offset,
        price,
        volume,
        amount,
        multiplier,
    })
}

pub fn trades(day: &str, currency: &str, content: &str) -> Result<Vec<Trade>, AnalysisError> {
    if day.len() != 8 || !day.bytes().all(|b| b.is_ascii_digit()) || !matches!(currency, "" | "CNY")
    {
        return Err(failure("INVALID_REQUEST", "需要日期明确的人民币结算单"));
    }
    let mut header = Vec::new();
    let mut rows = Vec::new();
    for line in content
        .lines()
        .map(str::trim)
        .filter(|s| s.starts_with('|'))
    {
        let fields: Vec<_> = line[1..]
            .strip_suffix('|')
            .unwrap_or(&line[1..])
            .split('|')
            .map(str::trim)
            .collect();
        if fields.contains(&"成交序号") && fields.contains(&"手续费") {
            header = fields;
        } else if !header.is_empty() {
            let first = fields[0];
            if !first.is_empty() && first.bytes().all(|b| b.is_ascii_digit()) {
                rows.push(trade(day, &header, &fields).ok_or_else(|| {
                    failure("INVALID_REQUEST", "无法核对结算单成交字段，未更新手续费")
                })?);
            } else if first.contains("合计")
                || fields.contains(&"平仓日期")
                || fields.contains(&"开仓日期")
            {
                header.clear();
            }
        }
    }
    Ok(rows)
}

// 只接受资金状况中的日净额，不把出入金明细的单行或合计再算一次。
pub(crate) fn net_transfer(content: &str) -> Option<f64> {
    static TRANSFER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?:^|\s)(?:净?出\s*入\s*金|当日存取合计)\s*(?:[A-Za-z /&()]+)?[：:]\s*([+-]?(?:[0-9]+|[0-9]{1,3}(?:,[0-9]{3})+)(?:\.[0-9]+)?)(?:\s|$)"
        ).unwrap()
    });
    let mut amounts = content
        .lines()
        .skip_while(|line| !line.trim().starts_with("资金状况"))
        .take_while(|line| !line.trim().starts_with('|'))
        .filter_map(|line| TRANSFER.captures(line))
        .filter_map(|m| number(&m[1]));
    let value = amounts.next()?;
    amounts.next().is_none().then_some(value)
}

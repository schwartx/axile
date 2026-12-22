//! 国内期货静态时段（上海分钟）。OpenCTP http://dict.openctp.cn/times?types=futures
//! 仅 ProductClass=1，随版本更新，不在执行路径联网。
//! 静态快照，最后核对：2026-08-25。
//! 官方交易时间来源：
//! - SHFE: https://www.shfe.com.cn/services/standard/
//! - INE: https://www.ine.cn/rule/
//! - DCE: https://www.dce.com.cn/dalianshangpin/ywfw/jygl/jysj/index.html
//! - CZCE: https://www.czce.com.cn/cn/jysj/
//! - GFEX: https://www.gfex.com.cn/gfex/jysj/index.html
//! - CFFEX: https://www.cffex.com.cn/jygl/

use crate::futures::contract_prefix;

pub type Windows = &'static [(u16, u16)];
pub type Product = (&'static str, &'static str, Windows);

// 账户市场窗口覆盖所有品种。具体报单仍用下面的品种时段。
pub const NIGHT: (u16, u16) = (1260, 150);
pub const MARKET_WINDOWS: [(u16, u16); 3] = [(540, 690), (780, 915), NIGHT];

const DAY: Windows = &[(540, 615), (630, 690), (810, 900)];
const INDEX_DAY: Windows = &[(570, 690), (780, 900)];
const BOND_DAY: Windows = &[(570, 690), (780, 915)];
const NIGHT_23: Windows = &[(NIGHT.0, 1380), DAY[0], DAY[1], DAY[2]];
const NIGHT_01: Windows = &[(NIGHT.0, 60), DAY[0], DAY[1], DAY[2]];
const NIGHT_0230: Windows = &[NIGHT, DAY[0], DAY[1], DAY[2]];

const GROUPS: &[(&str, Windows, &[&str])] = &[
    ("CFFEX", INDEX_DAY, &["IC", "IF", "IH", "IM"]),
    ("CFFEX", BOND_DAY, &["T", "TF", "TL", "TS"]),
    (
        "CZCE",
        DAY,
        &[
            "AP", "CJ", "JR", "LR", "PK", "PM", "RI", "RS", "SF", "SM", "UR", "WH",
        ],
    ),
    (
        "CZCE",
        NIGHT_23,
        &[
            "CF", "CY", "FG", "MA", "OI", "PF", "PL", "PR", "PX", "RM", "SA", "SH", "SR", "TA",
            "ZC",
        ],
    ),
    (
        "DCE",
        NIGHT_23,
        &[
            "a", "b", "bz", "c", "cs", "eb", "eg", "i", "j", "jm", "l", "l_f", "m", "p", "pg",
            "pp", "pp_f", "rr", "v", "y",
        ],
    ),
    ("DCE", DAY, &["bb", "fb", "jd", "lg", "lh", "v_f"]),
    ("GFEX", DAY, &["lc", "pd", "ps", "pt", "si"]),
    ("INE", NIGHT_01, &["bc"]),
    ("INE", DAY, &["ec"]),
    ("INE", NIGHT_23, &["lu", "nr"]),
    ("INE", NIGHT_0230, &["sc"]),
    (
        "SHFE",
        NIGHT_01,
        &["ad", "al", "ao", "cu", "ni", "pb", "sn", "ss", "zn"],
    ),
    ("SHFE", NIGHT_0230, &["ag", "au"]),
    (
        "SHFE",
        NIGHT_23,
        &["br", "bu", "fu", "hc", "op", "rb", "ru", "sp"],
    ),
    ("SHFE", DAY, &["wr"]),
];

pub fn products() -> impl Iterator<Item = Product> {
    GROUPS.iter().flat_map(|&(exchange, windows, codes)| {
        codes.iter().map(move |&code| (exchange, code, windows))
    })
}

// 未限定交易所时，同名品种不能按目录顺序任选一个。
fn lookup(exchange: Option<&str>, code: &str) -> Option<Product> {
    let mut hits = products().filter(|(venue, name, _)| {
        name.eq_ignore_ascii_case(code) && exchange.is_none_or(|e| venue.eq_ignore_ascii_case(e))
    });
    let product = hits.next()?;
    hits.next().is_none().then_some(product)
}

// 柜台传入本地代码和原生交易所名，风控范围还允许交易所前缀及品种代码。
pub fn local_product(code: &str, exchange: &str) -> Option<Product> {
    lookup((!exchange.is_empty()).then_some(exchange), code)
        .filter(|(venue, ..)| exchange.is_empty() || exchange == *venue)
}

pub fn scope(symbol: &str) -> Option<Product> {
    let symbol = symbol.trim();
    let (market, local) = symbol
        .split_once('.')
        .map_or((None, symbol), |(m, c)| (Some(m), c));
    lookup(market, contract_prefix(local).unwrap_or(local))
}

/// 上期所同一数字成交号在柜台回报和结算单中分别以空格和零补位。
pub fn trade_id<'a>(exchange: &str, id: &'a str) -> &'a str {
    if exchange != "SHFE" || !id.starts_with('0') || !id.bytes().all(|b| b.is_ascii_digit()) {
        return id;
    }
    let digits = id.trim_start_matches('0');
    if digits.is_empty() {
        "0"
    } else {
        digits
    }
}

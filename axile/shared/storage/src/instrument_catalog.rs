//! 可重建的期货合约规格缓存。

pub mod rules;
pub mod securities;

use std::path::Path;

pub use rusqlite::params;
use serde_json::{json, Value};
use std::collections::HashSet;

use crate::error::AnalysisError;
use crate::writer_scope;

pub static PRODUCTS: std::sync::LazyLock<Vec<(String, &'static str, &'static str, &'static str)>> =
    std::sync::LazyLock::new(|| {
        let names: std::collections::HashMap<_, _> = "ic:中证500 if:沪深300 ih:上证50 im:中证1000 t:10年期国债 tf:5年期国债 tl:30年期国债 ts:2年期国债
        ap:苹果 cf:棉花 cj:红枣 cy:棉纱 fg:玻璃 jr:粳稻 lr:晚籼稻 ma:甲醇 oi:菜油 pf:短纤 pk:花生
        pl:丙烯 pm:普麦 pr:瓶片 px:对二甲苯 ri:早籼稻 rm:菜粕 rs:菜籽 sa:纯碱 sf:硅铁 sh:烧碱 sm:锰硅
        sr:白糖 ta:PTA ur:尿素 wh:强麦 zc:动力煤
        a:豆一 b:豆二 bb:胶合板 bz:纯苯 c:玉米 cs:玉米淀粉 eb:苯乙烯 eg:乙二醇 fb:纤维板 i:铁矿石
        j:焦炭 jd:鸡蛋 jm:焦煤 l:聚乙烯 lg:原木 lh:生猪 m:豆粕 p:棕榈油 pg:液化石油气 pp:聚丙烯
        rr:粳米 v:PVC y:豆油 lc:碳酸锂 pd:钯 ps:多晶硅 pt:铂 si:工业硅 bc:国际铜 lu:低硫燃料油
        nr:20号胶 sc:原油 ec:集运指数 ad:铸造铝合金 ag:白银 al:铝 ao:氧化铝 au:黄金 br:丁二烯橡胶
        bu:沥青 cu:铜 fu:燃料油 hc:热卷 ni:镍 op:胶版印刷纸 pb:铅 rb:螺纹钢 ru:天然橡胶
        sn:锡 sp:纸浆 ss:不锈钢 wr:线材 zn:锌"
            .split_whitespace().map(|item| item.split_once(':').unwrap()).collect();
        let mut products: Vec<_> = axile_accounting::china_futures::products()
            .filter(|(_, code, _)| code.bytes().all(|b| b.is_ascii_alphabetic()))
            .map(|(exchange, code, _)| {
                let key = code.to_ascii_lowercase();
                let name = names.get(key.as_str()).copied().unwrap_or(code);
                (key, exchange, code, name)
            })
            .collect();
        products.sort_by_key(|&(_, exchange, code, _)| (exchange, code));
        products
    });

pub fn product_name(code: &str) -> &str {
    PRODUCTS.iter().find(|p| p.0 == code).map_or(code, |p| p.3)
}

fn sql(error: rusqlite::Error) -> AnalysisError {
    AnalysisError::caused_by("INSTRUMENT_CATALOG_SQL", error)
}

pub fn list(path: &str, request: &Value) -> Result<Value, AnalysisError> {
    let search = request["search"].as_str().unwrap_or_default();
    let needle = search.to_lowercase();
    let products = json!(PRODUCTS
        .iter()
        .filter(|p| !needle.is_empty() && p.3.to_lowercase().contains(&needle))
        .map(|p| &p.0)
        .collect::<Vec<_>>())
    .to_string();
    let page = request["page"].as_i64().unwrap_or(1).max(1);
    const PAGE_SIZE: i64 = 10;
    const MATCHED: &str = "WITH catalog AS (
        SELECT *, lower(coalesce(
            nullif(rtrim(substr(underlying_instr_id, instr(underlying_instr_id, '.')+1),'0123456789'),''),
            nullif(product_id,''), rtrim(symbol,'0123456789')
        )) AS product_code FROM instrument_catalog
    ), matched AS (
        SELECT * FROM catalog
        WHERE instr(lower(exchange||'.'||symbol),lower(?1))>0
           OR instr(product_code,lower(?1))>0
           OR instr(lower(coalesce(product_id,'')),lower(?1))>0
           OR product_code IN (SELECT value FROM json_each(?2))
    ), groups AS (SELECT DISTINCT exchange,product_code FROM matched)";
    crate::with_read_snapshot(Path::new(path), |connection| {
        let (total, group_total): (i64, i64) = connection
            .query_row(
                &format!("{MATCHED} SELECT (SELECT count(*) FROM matched), (SELECT count(*) FROM groups)"),
                params![search, products],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(sql)?;
        let page = page.min(((group_total + PAGE_SIZE - 1) / PAGE_SIZE).max(1));
        let mut statement = connection.prepare(&format!(
            "{MATCHED}, selected AS (
                SELECT * FROM groups ORDER BY product_code,exchange LIMIT ?3 OFFSET ?4
             )
             SELECT exchange,symbol,kind,expiry,multiplier,tick,product_id,source,updated_at_us,product_code
             FROM matched JOIN selected USING(exchange,product_code)
             ORDER BY product_code,exchange,expiry='',expiry,symbol"
        )).map_err(sql)?;
        let rows = statement.query_map(params![search, products, PAGE_SIZE, (page - 1) * PAGE_SIZE], |row| {
            let code = row.get::<_, String>(9)?;
            Ok(json!({
                "exchange": row.get::<_, String>(0)?, "symbol": row.get::<_, String>(1)?,
                "kind": row.get::<_, String>(2)?, "expiry": row.get::<_, String>(3)?,
                "multiplier": row.get::<_, f64>(4)?, "tick": row.get::<_, f64>(5)?,
                "product_id": row.get::<_, Option<String>>(6)?, "source": row.get::<_, String>(7)?,
                "updated_at_us": row.get::<_, i64>(8)?,
                "product_code": code, "product_name": product_name(&code),
            }))
        }).map_err(sql)?.collect::<Result<Vec<_>, _>>().map_err(sql)?;
        Ok(
            json!({"rows": rows, "total": total, "group_total": group_total, "page": page, "page_size": PAGE_SIZE}),
        )
    })
}

pub fn delete(path: &str, exchange: &str, symbol: &str) -> Result<bool, AnalysisError> {
    let connection = writer_scope::open_writer(Path::new(path))?;
    let removed = connection
        .execute(
            "DELETE FROM instrument_catalog WHERE exchange=?1 AND symbol=?2",
            params![exchange, symbol],
        )
        .map_err(sql)?;
    Ok(removed != 0)
}

pub fn search(path: &str, prefix: &str, today: &str) -> Result<Value, AnalysisError> {
    let prefix = prefix.to_ascii_lowercase();
    let product = axile_accounting::china_futures::local_product(&prefix, "");
    crate::with_read_snapshot(Path::new(path), |connection| {
        let mut statement = connection
            .prepare(
                "SELECT exchange,symbol FROM instrument_catalog
             WHERE kind='FUTURE' AND (expiry='' OR expiry>=?1) AND instr(lower(symbol),?2)=1
             ORDER BY lower(symbol),exchange",
            )
            .map_err(sql)?;
        let mut data = Vec::new();
        let mut rows = statement.query(params![today, prefix]).map_err(sql)?;
        while let Some(row) = rows.next().map_err(sql)? {
            let exchange: String = row.get(0).map_err(sql)?;
            let symbol: String = row.get(1).map_err(sql)?;
            if product.is_none_or(|(venue, name, _)| {
                exchange == venue
                    && axile_accounting::futures::contract_prefix(&symbol) == Some(name)
            }) {
                data.push(json!({"exchange":exchange,"symbol":symbol}));
                if data.len() == 8 {
                    break;
                }
            }
        }
        let download = product
            .filter(|_| data.is_empty())
            .map(|_| json!({"code":prefix,"name":product_name(&prefix)}));
        Ok(json!({"data":data,"download_product":download}))
    })
}

pub fn load<T>(
    path: &str,
    today: &str,
    keys: &[String],
    read: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>, AnalysisError> {
    crate::with_read_snapshot(Path::new(path), |connection| {
        let mut statement = connection
            .prepare(
                "SELECT exchange,symbol,kind,multiplier,tick,expiry,coalesce(underlying_instr_id,''),coalesce(product_id,''),strike,
                    coalesce(option_type,''),min_limit,max_limit,min_market,max_market,coalesce(limits_day,''),open_min_limit,open_max_limit,open_min_market,open_max_market
             FROM instrument_catalog WHERE (expiry='' OR expiry>=?1)
             AND (symbol IN (SELECT value FROM json_each(?2))
                  OR exchange||'.'||symbol IN (SELECT value FROM json_each(?2)))",
            )
            .map_err(sql)?;
        let rows = statement
            .query_map(params![today, json!(keys).to_string()], read)
            .map_err(sql)?;
        rows.collect::<Result<_, _>>().map_err(sql)
    })
}

pub fn save<'a, T: 'a>(
    path: &str,
    rows: impl Iterator<Item = &'a T>,
    key: impl Fn(&T) -> (&str, &str),
    write: impl Fn(&mut rusqlite::Statement<'_>, &T) -> rusqlite::Result<usize>,
) -> Result<HashSet<String>, AnalysisError> {
    let connection = writer_scope::open_writer(Path::new(path))?;
    writer_scope::immediate(&connection, || {
        let mut statement = connection
            .prepare_cached(
                "INSERT INTO instrument_catalog (
                    exchange,symbol,kind,expiry,multiplier,tick,underlying_instr_id,product_id,source,updated_at_us,strike,option_type,min_limit,max_limit,min_market,max_market,limits_day,open_min_limit,open_max_limit,open_min_market,open_max_market
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)
                 ON CONFLICT(exchange,symbol) DO UPDATE SET
                    kind=excluded.kind,expiry=excluded.expiry,multiplier=excluded.multiplier,tick=excluded.tick,
                    underlying_instr_id=excluded.underlying_instr_id,product_id=excluded.product_id,
                    strike=excluded.strike,
                    option_type=excluded.option_type,
                    min_limit=excluded.min_limit,
                    max_limit=excluded.max_limit,
                    min_market=excluded.min_market,
                    max_market=excluded.max_market,
                    limits_day=excluded.limits_day,open_min_limit=excluded.open_min_limit,open_max_limit=excluded.open_max_limit,open_min_market=excluded.open_min_market,open_max_market=excluded.open_max_market,
                    source=excluded.source,updated_at_us=excluded.updated_at_us
                 WHERE instrument_catalog.source<>'ctp' OR excluded.source='ctp'",
            )
            .map_err(sql)?;
        let mut kept = HashSet::new();
        for row in rows {
            if write(&mut statement, row).map_err(sql)? == 0 {
                let (exchange, symbol) = key(row);
                kept.insert(format!("{exchange}.{symbol}"));
            }
        }
        Ok(kept)
    })
}

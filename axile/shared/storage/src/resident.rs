//! 仅持久化常驻实例的授权、检查点和发送身份。持仓、成交和可用资金只取自账本。
use crate::{error::AnalysisError, storage_connection::open_reader, writer_scope};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::path::Path;

pub(crate) const SCHEMA: &str = "
CREATE TABLE resident_state (
 account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
 symbol TEXT NOT NULL, owner TEXT NOT NULL UNIQUE, assignment TEXT NOT NULL, checkpoint TEXT,
 PRIMARY KEY(account_id,symbol)
);
CREATE TABLE resident_order (
 account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
 symbol TEXT NOT NULL, owner TEXT NOT NULL, intent TEXT NOT NULL,
 day TEXT NOT NULL, created_us INTEGER NOT NULL, request TEXT NOT NULL,
 order_id TEXT, state TEXT NOT NULL, reason TEXT,
 PRIMARY KEY(account_id,owner,intent)
);
CREATE INDEX ix_resident_order_recent ON resident_order(account_id,created_us DESC);
CREATE INDEX ix_resident_order_live ON resident_order(account_id,symbol)
 WHERE state IN ('sending','working','unknown');";

fn sql(e: rusqlite::Error) -> AnalysisError {
    AnalysisError::caused_by("RESIDENT_STORAGE", e)
}

fn conflict() -> AnalysisError {
    AnalysisError::new("ACCOUNT_CONFLICT", "常驻实例已切换或请求编号已使用")
}

pub(crate) fn require_inactive(c: &Connection, account: i64) -> Result<(), AnalysisError> {
    require_inactive_for(c, account, None)
}

pub(crate) fn require_inactive_for(
    c: &Connection,
    account: i64,
    symbol: Option<&str>,
) -> Result<(), AnalysisError> {
    if c.query_row(
        "SELECT EXISTS(SELECT 1 FROM resident_order WHERE account_id=?1 AND (?2 IS NULL OR symbol=?2)
        AND state IN ('sending','working','unknown'))",
        params![account,symbol],
        |row| row.get::<_, bool>(0),
    )
    .map_err(sql)?
    {
        return Err(AnalysisError::new(
            "ACCOUNT_CONFLICT",
            "常驻委托尚未核清，无法交接",
        ));
    }
    Ok(())
}

fn query(path: &str, args: impl rusqlite::Params, stmt: &str) -> Result<Vec<Value>, AnalysisError> {
    let c = open_reader(Path::new(path))?;
    let mut s = c.prepare(stmt).map_err(sql)?;
    let rows = s
        .query_map(args, |row| row.get::<_, String>(0))
        .map_err(sql)?;
    rows.map(|r| {
        serde_json::from_str(&r.map_err(sql)?)
            .map_err(|e| AnalysisError::caused_by("RESIDENT_STORAGE", e))
    })
    .collect()
}

pub fn states(path: &str, account: i64) -> Result<Vec<Value>, AnalysisError> {
    query(
        path,
        [account],
        "SELECT json_object('assignment',json(assignment),'checkpoint',json(checkpoint))
        FROM resident_state WHERE account_id=?1 ORDER BY symbol",
    )
}

/// 账户页面显示最近 100 笔。插件只能按自己的原始业务编号查看该请求的所有子单。
pub fn history(
    path: &str,
    account: i64,
    request: Option<(&str, &str)>,
) -> Result<Vec<Value>, AnalysisError> {
    let (owner, intent) = request.unzip();
    // 成交量价只从账户成交表汇总。先截取委托，再按精确归属关联，避免部分成交挤掉其他委托。
    query(path,params![account, owner, intent],"WITH recent AS (
            SELECT * FROM resident_order WHERE account_id=?1 AND json_extract(request,'$.conditional_group') IS NULL AND
                (?2 IS NULL OR (owner=?2 AND json_extract(request,'$.intent')=?3))
            ORDER BY created_us DESC, intent LIMIT CASE WHEN ?2 IS NULL THEN 100 ELSE -1 END
        )
        SELECT json_object('symbol',o.symbol,'owner',o.owner,'intent',o.intent,'day',o.day,
            'time_us',o.created_us,'request',json(o.request),'order_id',o.order_id,'state',o.state,
            'reason',o.reason,'filled',sum(t.trade_volume),
            'avg_price',sum(t.trade_volume*t.trade_price)/nullif(sum(t.trade_volume),0))
        FROM recent o LEFT JOIN account_trade t ON t.account_id=o.account_id AND t.symbol=o.symbol
            AND o.state!='rejected' AND t.execution_id=o.owner AND t.order_id=json_quote(o.order_id) AND o.order_id IS NOT NULL
            AND (o.day='' OR coalesce(json_extract(t.extra,'$.trading_day'),'') IN ('',o.day))
        GROUP BY o.owner,o.intent ORDER BY o.created_us DESC,o.intent")
}

pub fn live_orders(path: &str, account: i64) -> Result<Vec<Value>, AnalysisError> {
    query(path,[account],"SELECT json_object('symbol',symbol,'owner',owner,'intent',intent,
        'day',day,'time_us',created_us,'request',json(request),'order_id',order_id,'state',state,'reason',reason)
        FROM resident_order WHERE account_id=?1 AND state IN ('sending','working','unknown') ORDER BY created_us")
}

pub fn assign(
    path: &str,
    account: i64,
    symbol: &str,
    owner: &str,
    value: &Value,
) -> Result<(), AnalysisError> {
    writer_scope::open_writer(Path::new(path))?
        .execute(
            "INSERT INTO resident_state(account_id,symbol,owner,assignment) VALUES(?1,?2,?3,?4)
         ON CONFLICT(account_id,symbol) DO UPDATE SET owner=excluded.owner,
         assignment=excluded.assignment,checkpoint=NULL",
            params![account, symbol, owner, value.to_string()],
        )
        .map_err(sql)?;
    Ok(())
}

// 与清仓受理同一事务。策略和增强都保留原归属用于核单，旧回调和检查点一并失效。
pub(crate) fn stop_for_clear(db: &Connection, account: i64) -> Result<(), AnalysisError> {
    db.execute(
        "UPDATE resident_state SET assignment=json_set(assignment,'$.retiring',json('true')),checkpoint=NULL
         WHERE account_id=?1",
        [account],
    ).map_err(sql)?;
    Ok(())
}

// 配置交接已先移除换绑的归属。显式重启只恢复同一独立策略，增强必须由组合重新发布。
pub(crate) fn resume_strategies(db: &Connection, account: i64) -> Result<(), AnalysisError> {
    db.execute(
        "UPDATE resident_state SET assignment=json_set(assignment,'$.retiring',json('false')),checkpoint=NULL
         WHERE account_id=?1 AND json_extract(assignment,'$.retiring')=1
           AND json_type(assignment,'$.base') IS NOT 'object'",
        [account],
    ).map_err(sql)?;
    Ok(())
}

pub fn retire(path: &str, account: i64, owner: &str) -> Result<(), AnalysisError> {
    writer_scope::open_writer(Path::new(path))?
        .execute(
            "DELETE FROM resident_state WHERE account_id=?1 AND owner=?2",
            params![account, owner],
        )
        .map_err(sql)?;
    Ok(())
}

pub fn checkpoint(
    path: &str,
    account: i64,
    owner: &str,
    payload: &str,
) -> Result<(), AnalysisError> {
    let changed = writer_scope::open_writer(Path::new(path))?
        .execute(
            "UPDATE resident_state SET checkpoint=?3 WHERE account_id=?1 AND owner=?2
             AND coalesce(json_extract(assignment,'$.retiring'),0)=0",
            params![account, owner, payload],
        )
        .map_err(sql)?;
    if changed != 1 {
        return Err(conflict());
    }
    Ok(())
}

// 请求键跨重启有效。先记录意图，再允许柜台取号。未取得明确回执时禁止自动重报。
pub struct Intent<'a> {
    pub account: i64,
    pub owner: &'a str,
    pub symbol: &'a str,
    pub key: &'a str,
    pub day: &'a str,
    pub time_us: i64,
    pub request: &'a Value,
}

impl Intent<'_> {
    pub fn reserve(&self, path: &str) -> Result<(), AnalysisError> {
        let changed = writer_scope::open_writer(Path::new(path))?.execute(
            "INSERT OR IGNORE INTO resident_order(account_id,symbol,owner,intent,day,created_us,request,state)
             SELECT ?1,?7,?2,?3,?4,?5,?6,'sending' WHERE
             CASE WHEN json_extract(?6,'$.conditional_group') IS NOT NULL THEN EXISTS(
                 SELECT 1 FROM conditional_group WHERE account_id=?1 AND symbol=?7
                 AND group_id=json_extract(?6,'$.conditional_group') AND ?2='exit:'||group_id
                 AND json_extract(document,'$.winner') IS NOT NULL AND json_extract(document,'$.clear_id')='')
             ELSE EXISTS(SELECT 1 FROM resident_state WHERE account_id=?1 AND owner=?2
                 AND coalesce(json_extract(assignment,'$.retiring'),0)=0) END",
            params![self.account,self.owner,self.key,self.day,self.time_us,self.request.to_string(),self.symbol]).map_err(sql)?;
        if changed != 1 {
            return Err(conflict());
        }
        Ok(())
    }
}

// 热路径直接返回账户写入的事实。仅重启或交接中断时按原请求键读取。
const RECEIPT: &str = "json_object('id',intent,'order_id',order_id,
    'quantity',json_extract(request,'$.quantity'),'price',json_extract(request,'$.price'),
    'offset',json_extract(request,'$.offset'),'created_ms',created_us/1000,'state',state,'reason',reason)";

pub fn order(
    path: &str,
    account: i64,
    owner: &str,
    key: &str,
) -> Result<Option<Value>, AnalysisError> {
    Ok(query(
        path,
        params![account, owner, key],
        &format!(
            "SELECT {RECEIPT} FROM resident_order WHERE account_id=?1 AND owner=?2 AND intent=?3"
        ),
    )?
    .pop())
}

// 详情和归档共享按发送顺序排列的委托证据，不在保护组里维护另一份订单。
pub(crate) fn exits(
    c: &Connection,
    account: i64,
    group: &str,
    count: i64,
) -> Result<String, AnalysisError> {
    // 活动详情只读该版本已经接收的回执。归档时所有份额均已核清，账户可能尚未刷新展示状态。
    c.query_row(&format!("SELECT json_group_array(json(row)) FROM (
        SELECT json_set(json_remove({RECEIPT},'$.state','$.reason'),
          '$.not_sent',json(iif(state IN ('rejected','blocked'),'true','false')),
          '$.terminal',json(iif(?3<0 OR state IN ('terminal','rejected','blocked'),'true','false'))) AS row
        FROM resident_order WHERE account_id=?1 AND owner='exit:'||?2 ORDER BY rowid LIMIT ?3)"),
        params![account,group,count], |r| r.get(0)).map_err(sql)
}

pub fn receipt(
    path: &str,
    account: i64,
    owner: &str,
    key: &str,
    id: Option<&str>,
    state: &str,
    reason: Option<&str>,
) -> Result<Value, AnalysisError> {
    let row: String = writer_scope::open_writer(Path::new(path))?.query_row(
        &format!("UPDATE resident_order SET order_id=coalesce(?4,order_id),state=?5,reason=?6
         WHERE account_id=?1 AND owner=?2 AND intent=?3 AND (order_id IS NULL OR ?4 IS NULL OR order_id=?4)
         AND state IN ('sending','working','unknown') RETURNING {RECEIPT}"),
        params![account,owner,key,id.filter(|id| !id.is_empty()),state,reason], |r| r.get(0))
        .optional().map_err(sql)?.ok_or_else(conflict)?;
    serde_json::from_str(&row).map_err(|e| AnalysisError::caused_by("RESIDENT_STORAGE", e))
}

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Portfolio,
    Strategy,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub mode: Mode,
    #[serde(default)]
    pub instances: BTreeMap<String, Binding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy: Option<Binding>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub plugin: String,
    #[serde(default)]
    pub params: serde_json::Map<String, Value>,
    pub max_order: f64,
    #[serde(default)]
    pub max_position: f64,
    #[serde(default)]
    pub max_add: f64,
    #[serde(default)]
    pub max_reduce: f64,
    #[serde(default)]
    pub paused: bool,
}

impl Decision {
    // 空键只用于账户级实例身份，永远不能作为委托或行情合约。
    pub fn bindings(&self) -> impl Iterator<Item = (&str, &Binding)> {
        self.instances
            .iter()
            .map(|(k, b)| (k.as_str(), b))
            .chain(self.strategy.iter().map(|b| ("", b)))
    }

    pub fn parse(value: &Value) -> Result<Self, AnalysisError> {
        let error = |msg: String| AnalysisError::new("ACCOUNT_INPUT", msg);
        let decision: Self = serde_json::from_value(value.clone())
            .map_err(|e| error(format!("账户决策配置无效，{e}")))?;
        if decision.instances.len() > 128 {
            return Err(error("单账户最多绑定 128 个常驻合约".into()));
        }
        if (decision.mode == Mode::Strategy && !decision.instances.is_empty())
            || (decision.mode == Mode::Portfolio && decision.strategy.is_some())
        {
            return Err(error(
                "独立策略只允许一个账户插件，组合增强按合约配置".into(),
            ));
        }
        for (symbol, b) in decision.bindings() {
            if (decision.mode == Mode::Portfolio && symbol.is_empty())
                || symbol.len() > 128
                || symbol.contains([':', '\0'])
                || symbol.contains(char::is_whitespace)
                || b.plugin.trim().is_empty()
                || b.plugin.len() > 128
                || b.max_order <= 0.
                || [b.max_order, b.max_position, b.max_add, b.max_reduce]
                    .iter()
                    .any(|v| !v.is_finite() || *v < 0.)
                || match decision.mode {
                    Mode::Strategy => b.max_position <= 0. || b.max_add != 0. || b.max_reduce != 0.,
                    Mode::Portfolio => {
                        b.max_position != 0. || (b.max_add == 0. && b.max_reduce == 0.)
                    }
                }
            {
                return Err(error(format!("{symbol} 常驻插件、周期或交易上限无效")));
            }
        }
        Ok(decision)
    }

    pub fn validate(&self, portfolio: &Value, started: bool) -> Result<(), AnalysisError> {
        if self.mode == Mode::Strategy && !portfolio.is_null() {
            return Err(AnalysisError::new(
                "ACCOUNT_INPUT",
                "独立策略账户不能同时绑定组合",
            ));
        }
        if self.mode == Mode::Strategy && started && self.strategy.is_none() {
            return Err(AnalysisError::new(
                "ACCOUNT_INPUT",
                "启动独立策略前需要选择账户插件",
            ));
        }
        Ok(())
    }

    /// 切换模式、关联账户或组合需要整户交接。仅暂停不更换插件身份。
    pub fn handoff(&self, next: &Self, current: &Value, patch: &Value) -> Handoff {
        let changed = ["broker_type", "market", "account_config", "portfolio_id"]
            .iter()
            .any(|&key| patch.get(key).is_some_and(|value| value != &current[key]));
        if self.mode != next.mode || changed {
            return Handoff::Account;
        }
        if self.mode == Mode::Strategy {
            let mut old = self.strategy.clone();
            if let (Some(a), Some(b)) = (&mut old, &next.strategy) {
                a.paused = b.paused;
            }
            if old != next.strategy {
                return Handoff::Account;
            }
        }
        let mut affected = BTreeSet::new();
        for (symbol, binding) in &self.instances {
            let keep = next.instances.get(symbol).is_some_and(|new| {
                let mut old = binding.clone();
                old.paused = new.paused;
                &old == new
            });
            if !keep {
                affected.insert(symbol.clone());
            }
        }
        Handoff::Contracts(affected)
    }
}

pub enum Handoff {
    Account,
    Contracts(BTreeSet<String>),
}

impl Handoff {
    pub fn includes(&self, symbol: &str) -> bool {
        match self {
            Self::Account => true,
            Self::Contracts(symbols) => symbols.contains(symbol),
        }
    }

    pub(crate) fn retire(
        &self,
        connection: &Connection,
        account: i64,
    ) -> Result<(), AnalysisError> {
        let release =
            |symbol: Option<&str>| -> Result<(), AnalysisError> {
                require_inactive_for(connection, account, symbol)?;
                connection.execute(
                "DELETE FROM resident_state WHERE account_id=?1 AND (?2 IS NULL OR symbol=?2)",
                params![account,symbol],
            ).map_err(sql)?;
                Ok(())
            };
        match self {
            Self::Account => {
                crate::conditional::require_inactive(connection, account)?;
                release(None)
            }
            Self::Contracts(symbols) => symbols.iter().try_for_each(|s| release(Some(s))),
        }
    }
}

//! 柜台原始估值与扩展字段只对应安装时的版本。回报后数量从实时账本投影。
use crate::resident::{runtime, LedgerResult, Resident};
use std::collections::HashMap;

// 原始时区格式用于输出，毫秒值是同一次观测不可变的行情时间索引。
// 指数、报价和采样时点属于同一次观测；规划与成交共用这份依据。
pub type Index = (
    String,
    f64,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    String,
    String,
    Option<f64>,
);
pub type Conversion = (String, String, f64, Option<(Index, Index, Option<u64>)>);
pub type FeeRow = (
    (String, String, Option<f64>),
    (Option<String>, Option<String>, Option<String>),
    (Option<f64>, Option<f64>, Option<f64>, Option<f64>),
    (Option<f64>, Option<f64>, Option<f64>, Option<f64>),
);
pub type CashUpdate<R = crate::RawPayload> = (
    (String, f64),
    R,
    String,
    Option<f64>,
    Option<String>,
    Option<(Option<f64>, Option<f64>)>,
);
pub type Funds<R = crate::RawPayload> = (
    R,
    String,
    String,
    Option<f64>,
    Option<String>,
    Vec<FeeRow>,
    Option<(Option<f64>, Option<f64>)>,
    HashMap<String, Index>,
    Option<u64>,
    bool,
);
pub type Header<R = crate::RawPayload> = (
    f64,
    f64,
    Option<f64>,
    String,
    (String, f64),
    String,
    Funds<R>,
);
pub type Observation = (
    Option<String>,
    Option<String>,
    Option<String>,
    bool,
    Option<String>,
    Option<i64>,
    Option<String>,
);
pub type PositionFacts = (
    crate::resident::SnapshotRow,
    String,
    String,
    String,
    Option<f64>,
    Vec<FeeRow>,
    Observation,
);
pub type Detail<R = crate::RawPayload> = (
    String,
    bool,
    f64,
    f64,
    Option<f64>,
    Option<f64>,
    R,
    Option<f64>,
    Option<String>,
    PositionFacts,
);
pub type BasisRow<R = crate::RawPayload> = (Header<R>, Vec<Detail<R>>);

/// Keep display-only broker payloads opaque at serialization boundaries.
pub fn map_payload<R, S>(basis: BasisRow<R>, convert: impl Fn(R) -> S) -> BasisRow<S> {
    let ((a, b, c, d, e, f, (raw, g, h, i, j, k, l, m, n, o)), positions) = basis;
    (
        (a, b, c, d, e, f, (convert(raw), g, h, i, j, k, l, m, n, o)),
        positions
            .into_iter()
            .map(|(a, b, c, d, e, f, raw, g, h, i)| (a, b, c, d, e, f, convert(raw), g, h, i))
            .collect(),
    )
}

pub const DEGRADED_SOURCES: &[&str] = &["assumed", "error", "unavailable"];

pub fn total_position_value<'a>(positions: impl Iterator<Item = &'a Detail>) -> Option<f64> {
    positions
        .map(|row| row.4)
        .sum::<Option<f64>>()
        .filter(|v| v.is_finite())
}

pub fn validate_balance(header: &Header) -> bool {
    let (total, available, market_value, _, _, _, funds) = header;
    let value = match funds.6 {
        Some((frozen, market)) => frozen.zip(market).map(|(f, m)| f + m),
        None => *market_value,
    };
    value.is_some_and(|v| (total - (available + v)).abs() <= 0.01)
}

pub enum Settlement {
    Confirmed,
    Unconfirmed,
    InvalidVolume,
}

pub fn settlement<'a>(
    header: &Header,
    mut positions: impl Iterator<Item = &'a Detail>,
) -> Settlement {
    let (_, _, _, _, _, source, funds) = header;
    if positions.any(|row| !row.2.is_finite()) {
        Settlement::InvalidVolume
    } else if !funds.9 || DEGRADED_SOURCES.contains(&source.as_str()) {
        Settlement::Unconfirmed
    } else {
        Settlement::Confirmed
    }
}

pub struct Basis {
    pub revision: u64,
    pub degraded: bool,
    header: Header,
    // 资金可单独刷新，但持仓估值仍从原快照时点起算。
    cash_stamp: Option<(String, f64)>,
    rows: Vec<Detail>,
    symbols: HashMap<String, Vec<usize>>,
}

impl Basis {
    pub fn new(revision: u64, (header, rows): BasisRow) -> Self {
        let mut symbols = HashMap::<String, Vec<usize>>::new();
        for (i, row) in rows.iter().enumerate() {
            symbols.entry(row.0.clone()).or_default().push(i);
        }
        Self {
            revision,
            degraded: DEGRADED_SOURCES.contains(&header.5.as_str()),
            header,
            cash_stamp: None,
            rows,
            symbols,
        }
    }

    pub fn observation(&self) -> (f64, &str) {
        (self.header.0, &self.header.4 .0)
    }

    pub(crate) fn update_cash(
        &mut self,
        (stamp, raw, day, commission, currency, balance): CashUpdate,
    ) {
        self.cash_stamp = Some(stamp);
        let funds = &mut self.header.6;
        funds.0.refresh(raw);
        funds.2 = day;
        funds.3 = commission;
        funds.4 = currency;
        funds.5.clear();
        funds.6 = balance;
    }

    pub fn header(&self) -> Header {
        let mut header = self.header.clone();
        if let Some(stamp) = &self.cash_stamp {
            header.4.clone_from(stamp);
        }
        header
    }

    pub fn snapshot_price(&self, symbol: &str) -> Option<f64> {
        self.rows[*self.symbols.get(symbol)?.first()?].7
    }

    pub fn observed_ms(&self) -> f64 {
        self.header.4 .1
    }

    pub fn matches_day(&self, day: &str) -> bool {
        self.header.6 .2.is_empty() || self.header.6 .2 == day
    }

    pub fn details(&self, symbol: Option<&str>) -> Vec<Detail> {
        match symbol {
            None => self.rows.clone(),
            Some(s) => self
                .symbols
                .get(s)
                .into_iter()
                .flatten()
                .map(|&i| self.rows[i].clone())
                .collect(),
        }
    }
}

impl Resident {
    pub fn require_run(&self, execution: Option<&str>) -> LedgerResult<()> {
        if execution.is_some() && self.execution() != execution {
            return Err(runtime("账户执行已切换，禁止继续使用旧会话"));
        }
        if let Some(reason) = self.interruption() {
            return Err(runtime(reason.to_owned()));
        }
        Ok(())
    }
}

impl Basis {
    pub fn net(&self, symbol: &str) -> f64 {
        self.symbols
            .get(symbol)
            .into_iter()
            .flatten()
            .map(|&i| {
                let row = &self.rows[i];
                if row.1 {
                    row.2
                } else {
                    -row.2
                }
            })
            .sum()
    }
}

impl Resident {
    pub fn clear_targets(
        &self,
        include_frozen: bool,
    ) -> LedgerResult<(crate::execution::Positions, crate::execution::Positions)> {
        let mut targets = HashMap::new();
        let mut previous = HashMap::new();
        let view = self.read_assets(None, self.execution())?;
        let total = total_position_value(view.1.iter());
        for (symbol, long, qty, free, value, ..) in view.1 {
            if qty > 0. && (include_frozen || free > 0.) {
                targets.insert(symbol.clone(), 0.);
            }
            if let (Some(total), Some(value)) = (
                total.filter(|n| *n > 0.),
                value.filter(|n| *n > 0. && qty > 0.),
            ) {
                *previous.entry(symbol).or_default() +=
                    if long { value / total } else { -value / total };
            }
        }
        for (symbol, _, qty, .., available, _, _) in view.2 {
            if qty > 0. && (include_frozen || available > 0.) {
                targets.insert(symbol.into(), 0.);
            }
        }
        Ok((targets, previous))
    }
}

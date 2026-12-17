//! 持仓、资金、费用原样保留账本的结构化观测。展示原文不参与计算。
use super::facts::{observed, snapshot};
use axile_accounting::{
    assets::{BasisRow, Detail, FeeRow, Header, Index},
    channels::TotalsInput,
    resident::{AssetView, PositionRow},
    valuation,
};
use pyo3::{exceptions::PyValueError, prelude::*, types::PyDict};
use std::collections::HashMap;

const MODEL: &str = "axile.executor.models.unified_account_assets";
const CODEC: &str = "axile.executor.ledger_codec";

#[pyclass(frozen, name = "PositionFee", module = "axile.server._native._trading")]
pub(super) struct PyFee {
    row: FeeRow,
}

snapshot! { PyFee {
    symbol: str = (0,0),
    direction: str = (0,1),
    volume_multiple: Option<f64> = (0,2),
    trading_day: Option<String> = (1,0),
    exchange_id: Option<String> = (1,1),
    hedge_flag: Option<String> = (1,2),
    volume: Option<f64> = (2,0),
    position_cost: Option<f64> = (2,1),
    position_profit: Option<f64> = (2,2),
    commission: Option<f64> = (2,3),
    open_volume: Option<f64> = (3,0),
    open_amount: Option<f64> = (3,1),
    close_volume: Option<f64> = (3,2),
    close_amount: Option<f64> = (3,3),
} []
    #[new]
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature=(symbol, direction, volume_multiple, trading_day=None, exchange_id=None, hedge_flag=None,
        volume=None, position_cost=None, position_profit=None, commission=None, open_volume=None,
        open_amount=None, close_volume=None, close_amount=None))]
    fn new(
        symbol: String,
        direction: String,
        volume_multiple: Option<f64>,
        trading_day: Option<String>,
        exchange_id: Option<String>,
        hedge_flag: Option<String>,
        volume: Option<f64>,
        position_cost: Option<f64>,
        position_profit: Option<f64>,
        commission: Option<f64>,
        open_volume: Option<f64>,
        open_amount: Option<f64>,
        close_volume: Option<f64>,
        close_amount: Option<f64>,
    ) -> Self {
        Self {
            row: (
                (symbol, direction, volume_multiple),
                (trading_day, exchange_id, hedge_flag),
                (volume, position_cost, position_profit, commission),
                (open_volume, open_amount, close_volume, close_amount),
            ),
        }
    }
}

fn fees(rows: Option<Vec<Py<PyFee>>>) -> Vec<FeeRow> {
    rows.unwrap_or_default()
        .into_iter()
        .map(|f| f.get().row.clone())
        .collect()
}

fn fee_views(rows: &[FeeRow]) -> Vec<PyFee> {
    rows.iter().cloned().map(|row| PyFee { row }).collect()
}

fn copied(d: &Bound<'_, PyDict>) -> PyResult<Py<PyDict>> {
    d.py()
        .import("copy")?
        .call_method1("deepcopy", (d,))?
        .extract()
}

// 原文只保留一份。未入账的用户自定义字段仅跟随当前快照，不能修改账本中的事实。
fn split_extra(extra: Option<&Bound<'_, PyDict>>) -> PyResult<(String, Option<Py<PyDict>>)> {
    let Some(extra) = extra.filter(|d| !d.is_empty()) else {
        return Ok((String::new(), None));
    };
    let raw = extra.get_item("raw")?;
    if let Some(value) = &raw {
        if extra.len() == 1 {
            return Ok((value.extract()?, None));
        }
    }
    let rest = extra.copy()?;
    if raw.is_some() {
        rest.del_item("raw")?;
    }
    Ok((
        raw.map(|v| v.extract()).transpose()?.unwrap_or_default(),
        Some(copied(&rest)?),
    ))
}

fn extra_fields(py: Python<'_>, raw: &str, other: &Option<Py<PyDict>>) -> PyResult<Py<PyDict>> {
    let d = match other {
        Some(d) => copied(d.bind(py))?,
        None => PyDict::new(py).unbind(),
    };
    if !raw.is_empty() {
        d.bind(py).set_item("raw", raw)?;
    }
    Ok(d)
}

#[pyclass(frozen, name = "Position", module = "axile.server._native._trading")]
pub(super) struct PyPosition {
    row: Detail,
    net: bool,
    #[pyo3(get)]
    isolated: Option<f64>,
    other: Option<Py<PyDict>>,
}

impl PyPosition {
    fn with_detail(&self, py: Python<'_>, row: Detail) -> PyResult<Py<Self>> {
        Py::new(
            py,
            Self {
                row,
                net: self.net,
                isolated: self.isolated,
                other: self.other.as_ref().map(|d| d.clone_ref(py)),
            },
        )
    }

    fn detail(row: Detail) -> Self {
        Self {
            row,
            net: false,
            isolated: None,
            other: None,
        }
    }
    pub(super) fn live(
        (symbol, long, qty, today, cost, frozen, _, free, avg): PositionRow<'_>,
    ) -> Self {
        let snapshot = (today, cost, None, None, None, false);
        let facts = (
            snapshot,
            String::new(),
            String::new(),
            String::new(),
            Some(frozen),
            Vec::new(),
            Default::default(),
        );
        Self::detail((
            symbol.into(),
            long,
            qty,
            free,
            None,
            avg,
            String::new(),
            None,
            None,
            facts,
        ))
    }
}

snapshot! { PyPosition {
    symbol: str = (0),
    volume: f64 = (2),
    available_volume: f64 = (3),
    market_value: Option<f64> = (4),
    avg_price: Option<f64> = (5),
    last_price: Option<f64> = (7),
    quote_asset: Option<String> = (8),
    today_volume: Option<f64> = (9,0,0),
    position_cost: Option<f64> = (9,0,1),
    previous_settlement_price: Option<f64> = (9,0,2),
    position_profit: Option<f64> = (9,0,3),
    volume_multiple: Option<f64> = (9,0,4),
    trading_day: str = (9,1),
    exchange_id: str = (9,2),
    native_symbol: str = (9,3),
    frozen: Option<f64> = (9,4),
    combination_origin: Option<String> = (9,6,0),
    valuation_reason: Option<String> = (9,6,1),
    valuation_source: Option<String> = (9,6,2),
    valuation_reference: bool = (9,6,3),
    quote_trading_day: Option<String> = (9,6,4),
    quote_timestamp: Option<i64> = (9,6,5),
    quote_update_time: Option<String> = (9,6,6),
} [direction, isolated, fee_rows, extra]
    #[classattr]
    const LONG: &'static str = "多头";
    #[classattr]
    const SHORT: &'static str = "空头";
    #[classattr]
    const NET: &'static str = "净";

    #[new]
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature=(*, symbol, volume, available_volume, direction, market_value, avg_price=None,
        isolated=None, today_volume=None, frozen=None, position_cost=None, previous_settlement_price=None,
        position_profit=None, volume_multiple=None, last_price=None, trading_day="", exchange_id="",
        native_symbol="", quote_asset=None, fee_rows=None, combination_origin=None, valuation_reason=None,
        valuation_source=None, valuation_reference=false, quote_trading_day=None, quote_timestamp=None,
        quote_update_time=None, extra=None))]
    fn new(
        symbol: String,
        volume: f64,
        available_volume: f64,
        direction: &str,
        market_value: Option<f64>,
        avg_price: Option<f64>,
        isolated: Option<f64>,
        today_volume: Option<f64>,
        frozen: Option<f64>,
        position_cost: Option<f64>,
        previous_settlement_price: Option<f64>,
        position_profit: Option<f64>,
        volume_multiple: Option<f64>,
        last_price: Option<f64>,
        trading_day: &str,
        exchange_id: &str,
        native_symbol: &str,
        quote_asset: Option<String>,
        fee_rows: Option<Vec<Py<PyFee>>>,
        combination_origin: Option<String>,
        valuation_reason: Option<String>,
        valuation_source: Option<String>,
        valuation_reference: bool,
        quote_trading_day: Option<String>,
        quote_timestamp: Option<i64>,
        quote_update_time: Option<String>,
        extra: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        let long = match direction {
            Self::LONG => true,
            Self::SHORT | Self::NET => false,
            _ => return Err(PyValueError::new_err("持仓方向无效")),
        };
        let (raw, other) = split_extra(extra)?;
        let snapshot = (
            today_volume,
            position_cost,
            previous_settlement_price,
            position_profit,
            volume_multiple,
            false,
        );
        let observation = (
            combination_origin,
            valuation_reason,
            valuation_source,
            valuation_reference,
            quote_trading_day,
            quote_timestamp,
            quote_update_time,
        );
        let facts = (
            snapshot,
            trading_day.into(),
            exchange_id.into(),
            native_symbol.into(),
            frozen,
            fees(fee_rows),
            observation,
        );
        Ok(Self {
            row: (
                symbol,
                long,
                volume,
                available_volume,
                market_value,
                avg_price,
                raw,
                last_price,
                quote_asset,
                facts,
            ),
            net: direction == Self::NET,
            isolated,
            other,
        })
    }
    #[getter]
    fn direction<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let value = if self.net {
            Self::NET
        } else if self.row.1 {
            Self::LONG
        } else {
            Self::SHORT
        };
        py.import(MODEL)?
            .getattr("PositionDirection")?
            .call1((value,))
    }
    #[getter]
    fn fee_rows(&self) -> Vec<PyFee> {
        fee_views(&self.row.9 .5)
    }
    #[getter]
    fn extra(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        extra_fields(py, &self.row.6, &self.other)
    }
}

#[pyclass(
    frozen,
    name = "AccountAssets",
    module = "axile.server._native._trading"
)]
pub(super) struct PyAssets {
    row: Header,
    positions: Vec<Py<PyPosition>>,
    contract: Option<Py<PyDict>>,
    other: Option<Py<PyDict>>,
}

impl PyAssets {
    fn with_positions(&self, py: Python<'_>, positions: Vec<Py<PyPosition>>) -> Self {
        let mut next = Self {
            row: self.row.clone(),
            positions,
            contract: self.contract.as_ref().map(|d| d.clone_ref(py)),
            other: self.other.as_ref().map(|d| d.clone_ref(py)),
        };
        next.row.2 = next.get_total_position_value();
        next
    }

    pub(super) fn view(py: Python<'_>, (row, details, live): AssetView<'_>) -> PyResult<Self> {
        let positions = details
            .into_iter()
            .map(PyPosition::detail)
            .chain(live.into_iter().map(PyPosition::live))
            .map(|p| Py::new(py, p))
            .collect::<PyResult<_>>()?;
        Ok(Self {
            row,
            positions,
            contract: None,
            other: None,
        })
    }

    pub(super) fn basis(&self, py: Python<'_>, day: Option<&str>) -> PyResult<BasisRow> {
        let mut header = self.row.clone();
        header.4 .1 = py
            .import("datetime")?
            .getattr("datetime")?
            .call_method1("fromisoformat", (&header.4 .0,))?
            .call_method0("timestamp")?
            .extract::<f64>()?
            * 1000.;
        let details = self
            .positions
            .iter()
            .map(|position| {
                let mut row = position.get().row.clone();
                let (snapshot, observed, ..) = &mut row.9;
                snapshot.2 = snapshot.2.filter(|v| *v != 0.);
                snapshot.5 = day.is_some_and(|expected| {
                    !expected.is_empty() && !observed.is_empty() && expected != observed
                });
                row
            })
            .collect();
        Ok((header, details))
    }

    pub(super) fn turnover(&self) -> Vec<TotalsInput> {
        self.positions
            .iter()
            .flat_map(|p| p.get().row.9 .5.iter())
            .chain(self.row.6 .5.iter())
            .map(
                |((symbol, direction, unit), _, _, (open, amount, close, proceeds))| {
                    (
                        symbol.clone(),
                        direction == PyPosition::LONG,
                        *unit,
                        *open,
                        *amount,
                        *close,
                        *proceeds,
                    )
                },
            )
            .collect()
    }
}

type CtpQuote = (
    f64,
    Option<f64>,
    Option<String>,
    Option<String>,
    bool,
    Option<String>,
    Option<i64>,
    Option<String>,
);

snapshot! { PyAssets {
    total_asset: f64 = (0),
    available_cash: f64 = (1),
    market_value: Option<f64> = (2),
    currency: str = (3),
    update_time: str = (4,0),
    source: str = (5),
    channel_type: str = (6,1),
    trading_day: str = (6,2),
    commission: Option<f64> = (6,3),
    commission_currency: Option<String> = (6,4),
    cash_balance: Option<(Option<f64>, Option<f64>)> = (6,6),
    index_generation: Option<u64> = (6,8),
    positions_known: bool = (6,9),
} [positions, closed_position_fees, asset_indices, contract_state, extra]
    #[new]
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature=(*, available_cash, total_asset, market_value, positions=None, currency="CNY",
        update_time=None, source="real", channel_type="", trading_day="", commission=None, commission_currency=None,
        closed_position_fees=None, cash_balance=None, asset_indices=None, index_generation=None,
        contract_state=None, positions_known=true, extra=None))]
    fn new(
        py: Python<'_>,
        available_cash: f64,
        total_asset: f64,
        market_value: Option<f64>,
        positions: Option<Vec<Py<PyPosition>>>,
        currency: &str,
        update_time: Option<String>,
        source: &str,
        channel_type: &str,
        trading_day: &str,
        commission: Option<f64>,
        commission_currency: Option<String>,
        closed_position_fees: Option<Vec<Py<PyFee>>>,
        cash_balance: Option<(Option<f64>, Option<f64>)>,
        asset_indices: Option<&Bound<'_, PyDict>>,
        index_generation: Option<u64>,
        contract_state: Option<&Bound<'_, PyDict>>,
        positions_known: bool,
        extra: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        let (raw, other) = split_extra(extra)?;
        let mut indices = HashMap::<String, Index>::new();
        if let Some(values) = asset_indices.filter(|d| !d.is_empty()) {
            let index = py.import(CODEC)?.getattr("index_row")?;
            for (key, value) in values.iter() {
                indices.insert(key.extract()?, index.call1((value,))?.extract()?);
            }
        }
        let funds = (
            raw,
            channel_type.into(),
            trading_day.into(),
            commission,
            commission_currency,
            fees(closed_position_fees),
            cash_balance,
            indices,
            index_generation,
            positions_known,
        );
        Ok(Self {
            row: (
                total_asset,
                available_cash,
                market_value,
                currency.into(),
                (observed(py, update_time)?, 0.),
                source.into(),
                funds,
            ),
            positions: positions.unwrap_or_default(),
            contract: contract_state.map(copied).transpose()?,
            other,
        })
    }
    #[staticmethod]
    #[pyo3(signature = (available_cash, total_asset, positions_data, channel_type="unknown", currency="CNY"))]
    fn create<'py>(
        py: Python<'py>,
        available_cash: f64,
        total_asset: f64,
        positions_data: Vec<Bound<'py, PyAny>>,
        channel_type: &str,
        currency: &str,
    ) -> PyResult<Self> {
        let mut positions = Vec::with_capacity(positions_data.len());
        for item in positions_data {
            let position = if let Ok(fields) = item.cast::<PyDict>() {
                let fields = fields.copy()?;
                if !fields.contains("market_value")? {
                    fields.set_item("market_value", py.None())?;
                }
                py.get_type::<PyPosition>()
                    .call((), Some(&fields))?
                    .extract()?
            } else {
                item.extract::<Py<PyPosition>>()?
            };
            positions.push(position);
        }
        let mut funds: axile_accounting::assets::Funds = Default::default();
        funds.1 = channel_type.into();
        funds.9 = true;
        let mut result = Self {
            row: (
                total_asset,
                available_cash,
                None,
                currency.into(),
                (observed(py, None)?, 0.),
                "real".into(),
                funds,
            ),
            positions,
            contract: None,
            other: None,
        };
        result.row.2 = result.get_total_position_value();
        Ok(result)
    }
    #[staticmethod]
    fn unavailable(py: Python<'_>) -> PyResult<Self> {
        let mut assets = Self::create(py, 0., 0., Vec::new(), "", "CNY")?;
        assets.row.5 = "unavailable".into();
        Ok(assets)
    }
    #[getter]
    fn positions(&self, py: Python<'_>) -> Vec<Py<PyPosition>> {
        self.positions.iter().map(|p| p.clone_ref(py)).collect()
    }
    #[getter]
    fn closed_position_fees(&self) -> Vec<PyFee> {
        fee_views(&self.row.6 .5)
    }
    #[getter]
    fn extra(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        extra_fields(py, &self.row.6 .0, &self.other)
    }
    #[getter]
    fn contract_state(&self, py: Python<'_>) -> PyResult<Option<Py<PyDict>>> {
        self.contract
            .as_ref()
            .map(|d| copied(d.bind(py)))
            .transpose()
    }
    #[getter]
    fn asset_indices<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let values = PyDict::new(py);
        if !self.row.6 .7.is_empty() {
            let decode = py.import(CODEC)?.getattr("decode_index")?;
            for (key, row) in &self.row.6 .7 {
                values.set_item(key, decode.call1((row,))?)?;
            }
        }
        Ok(values)
    }
    #[pyo3(signature=(quotes, local=None))]
    fn valued_ctp(
        &self,
        py: Python<'_>,
        quotes: HashMap<String, CtpQuote>,
        local: Option<(String, Option<String>)>,
    ) -> PyResult<Self> {
        let mut positions = Vec::with_capacity(self.positions.len());
        for pos in &self.positions {
            let pos = pos.get();
            let mut row = pos.row.clone();
            let (multiple, price, reason, source, reference, day, timestamp, time) = quotes
                .get(&row.0)
                .ok_or_else(|| PyValueError::new_err(format!("{} 缺少估值观测", row.0)))?;
            let (snapshot, _, _, _, _, _, observation) = &mut row.9;
            snapshot.4 = (*multiple > 0.).then_some(*multiple);
            row.7 = *price;
            (row.4, row.5) = valuation::value(row.2, *multiple, snapshot.1, *price);
            *observation = (
                observation.0.take(),
                reason.clone(),
                source.clone(),
                *reference,
                day.clone(),
                *timestamp,
                time.clone(),
            );
            positions.push(pos.with_detail(py, row)?);
        }
        let mut next = self.with_positions(py, positions);
        if let Some((day, stamp)) = local {
            next.row.5 = "ctp_local_positions".into();
            if let Some(stamp) = stamp {
                // 本地成交后未刷新资金，原快照的费用已不再对应这些仓位。
                next.row.4 = (stamp, 0.);
                let funds = &mut next.row.6;
                funds.2 = day;
                funds.3 = None;
                funds.4 = None;
                funds.5.clear();
            }
        }
        Ok(next)
    }
    fn with_unit_values(
        slf: Py<Self>,
        py: Python<'_>,
        values: HashMap<String, f64>,
    ) -> PyResult<Py<Self>> {
        let mut positions = slf.get().positions(py);
        let mut changed = false;
        for position in &mut positions {
            let pos = position.get();
            if let Some(unit) = values.get(&pos.row.0).filter(|_| pos.row.4.is_none()) {
                let mut row = pos.row.clone();
                row.4 = Some(row.2 * unit);
                *position = pos.with_detail(py, row)?;
                changed = true;
            }
        }
        if !changed {
            return Ok(slf);
        }
        Py::new(py, slf.get().with_positions(py, positions))
    }
    fn get_total_position_value(&self) -> Option<f64> {
        self.positions.iter().map(|p| p.get().row.4).sum()
    }
    fn validate_balance(&self) -> bool {
        let value = if self.row.6 .1 == "gm" {
            self.row
                .6
                 .6
                .and_then(|(frozen, market)| Some(frozen? + market?))
        } else {
            self.row.2
        };
        value.is_some_and(|v| (self.row.0 - (self.row.1 + v)).abs() <= 0.01)
    }
    #[pyo3(signature=(curr_target, forbidden_symbols=None, risk_symbols=None))]
    fn update_curr_target<'py>(
        &self,
        py: Python<'py>,
        curr_target: Option<&Bound<'py, PyDict>>,
        forbidden_symbols: Option<Vec<String>>,
        risk_symbols: Option<Vec<String>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let held: std::collections::HashSet<_> = self
            .positions
            .iter()
            .map(|p| p.get().row.0.as_str())
            .filter(|s| !s.is_empty())
            .collect();
        py.import(MODEL)?.call_method1(
            "position_targets",
            (
                curr_target.cloned().unwrap_or_else(|| PyDict::new(py)),
                held,
                forbidden_symbols.unwrap_or_default(),
                risk_symbols.unwrap_or_default(),
            ),
        )
    }
    fn __repr__(&self) -> String {
        format!(
            "AccountAssets(cash={:.2}, total={:.2}, positions={})",
            self.row.1,
            self.row.0,
            self.positions.len()
        )
    }
}

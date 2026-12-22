//! 持仓、资金、费用原样保留账本的结构化观测。展示原文不参与计算。
use super::facts::snapshot;
use crate::runtime::codec::{copy_dict, index_dict, index_row, observed};
use axile_accounting::{
    assets::{self, BasisRow, Detail, FeeRow, Header, Index, Settlement},
    resident::PositionRow,
    valuation::{self, FuturesQuote},
    TotalsInput,
};
use pyo3::{exceptions::PyValueError, prelude::*, types::PyDict};
use serde_json::Value;
use std::collections::HashMap;

#[pyclass(frozen, name = "PositionFee", module = "axile.shared._native._trading")]
pub(crate) struct PyFee {
    row: FeeRow,
}

impl PyFee {
    pub(crate) fn payload(&self) -> Value {
        super::snapshot::fee_fields(&self.row)
    }
}

fee_fields! { snapshot PyFee [] |_fee, _py| {}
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

#[pyclass(frozen, name = "Position", module = "axile.shared._native._trading")]
pub(crate) struct PyPosition {
    row: Detail,
    net: bool,
    #[pyo3(get)]
    isolated: Option<f64>,
}

impl PyPosition {
    pub(crate) fn payload(&self) -> Value {
        super::snapshot::position(&self.row, self.net, self.isolated)
    }

    fn with_detail(&self, py: Python<'_>, row: Detail) -> PyResult<Py<Self>> {
        Py::new(
            py,
            Self {
                row,
                net: self.net,
                isolated: self.isolated,
            },
        )
    }

    fn detail(row: Detail) -> Self {
        Self {
            row,
            net: false,
            isolated: None,
        }
    }
    pub(crate) fn live(row: PositionRow<'_>) -> Self {
        Self::detail(super::snapshot::live_position(row))
    }
}

position_fields! { snapshot PyPosition [] |position, py| {
    direction: position.direction(py)?,
    isolated: position.isolated,
    fee_rows: position.fee_rows().iter().map(|f| f._snapshot(py)).collect::<PyResult<Vec<_>>>()?,
    raw: position.raw(),
}
    #[classattr]
    const LONG: &'static str = "多头";
    #[classattr]
    const SHORT: &'static str = "空头";
    #[classattr]
    const NET: &'static str = "净";

    #[staticmethod]
    fn notional(volume: f64, price: Option<f64>, multiplier: Option<f64>) -> Option<f64> {
        let value = axile_accounting::notional(volume, price?, multiplier?);
        value.is_finite().then_some(value)
    }

    #[new]
    #[pyo3(signature=(**kwargs), text_signature="(*, symbol, volume, available_volume, direction, market_value, avg_price=None, \
        isolated=None, today_volume=None, frozen=None, position_cost=None, previous_settlement_price=None, \
        position_profit=None, volume_multiple=None, last_price=None, trading_day='', exchange_id='', \
        native_symbol='', quote_asset=None, fee_rows=None, combination_origin=None, valuation_reason=None, \
        valuation_source=None, valuation_reference=False, quote_trading_day=None, quote_timestamp=None, \
        quote_update_time=None, raw='')")]
    fn new(kwargs: Option<&Bound<'_, PyDict>>) -> PyResult<Self> {
        Self::from_fields(kwargs.ok_or_else(|| pyo3::exceptions::PyTypeError::new_err("缺少持仓字段 symbol"))?, true)
    }
    #[getter]
    fn direction<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let value = if self.net { Self::NET } else if self.row.1 { Self::LONG } else { Self::SHORT };
        crate::runtime::codec::member(py, "PositionDirection", value)
    }
    #[getter]
    fn fee_rows(&self) -> Vec<PyFee> { fee_views(&self.row.9 .5) }
    #[getter]
    fn raw(&self) -> &str { self.row.6.for_display() }
}

impl PyPosition {
    fn from_fields(fields: &Bound<'_, PyDict>, require_value: bool) -> PyResult<Self> {
        use pyo3::exceptions::PyTypeError;
        macro_rules! required {
            ($key:literal) => {
                fields
                    .get_item($key)?
                    .ok_or_else(|| PyTypeError::new_err(concat!("缺少持仓字段 ", $key)))?
                    .extract()?
            };
        }
        macro_rules! field {
            ($key:literal) => {
                fields
                    .get_item($key)?
                    .map(|v| v.extract())
                    .transpose()?
                    .unwrap_or_default()
            };
        }
        let direction: String = required!("direction");
        let market_value = if require_value {
            required!("market_value")
        } else {
            field!("market_value")
        };
        let long = match direction.as_str() {
            Self::LONG => true,
            Self::SHORT | Self::NET => false,
            _ => return Err(PyValueError::new_err("持仓方向无效")),
        };
        let snapshot = (
            field!("today_volume"),
            field!("position_cost"),
            field!("previous_settlement_price"),
            field!("position_profit"),
            field!("volume_multiple"),
        );
        let observation = (
            field!("combination_origin"),
            field!("valuation_reason"),
            field!("valuation_source"),
            field!("valuation_reference"),
            field!("quote_trading_day"),
            field!("quote_timestamp"),
            field!("quote_update_time"),
        );
        let facts = (
            snapshot,
            field!("trading_day"),
            field!("exchange_id"),
            field!("native_symbol"),
            field!("frozen"),
            fees(field!("fee_rows")),
            observation,
        );
        Ok(Self {
            row: (
                required!("symbol"),
                long,
                required!("volume"),
                required!("available_volume"),
                market_value,
                field!("avg_price"),
                fields
                    .get_item("raw")?
                    .map(|v| v.extract::<String>())
                    .transpose()?
                    .unwrap_or_default()
                    .as_str()
                    .into(),
                field!("last_price"),
                field!("quote_asset"),
                facts,
            ),
            net: direction == Self::NET,
            isolated: field!("isolated"),
        })
    }
}

#[pyclass(
    frozen,
    name = "AccountAssets",
    module = "axile.shared._native._trading"
)]
pub(crate) struct PyAssets {
    pub(in crate::runtime) row: Header,
    positions: Vec<Py<PyPosition>>,
    contract: Option<Py<PyDict>>,
}

impl PyAssets {
    pub(crate) fn payload(&self, py: Python<'_>) -> PyResult<Value> {
        let positions = self.positions.iter().map(|p| p.get().payload());
        let mut value = super::snapshot::assets(&self.row, positions);
        if let Some(contract) = &self.contract {
            value["contract_state"] = crate::runtime::codec::payload(contract.bind(py))?;
        }
        Ok(value)
    }

    pub(crate) fn empty(&self) -> bool {
        self.positions.is_empty()
    }
    fn details(&self) -> impl Iterator<Item = &Detail> {
        self.positions.iter().map(|p| &p.get().row)
    }

    fn with_positions(&self, py: Python<'_>, positions: Vec<Py<PyPosition>>) -> Self {
        let mut next = Self {
            row: self.row.clone(),
            positions,
            contract: self.contract.as_ref().map(|d| d.clone_ref(py)),
        };
        next.row.2 = next.get_total_position_value();
        next
    }

    pub(crate) fn view(py: Python<'_>, (row, details): BasisRow) -> PyResult<Self> {
        let positions = details
            .into_iter()
            .map(PyPosition::detail)
            .map(|p| Py::new(py, p))
            .collect::<PyResult<_>>()?;
        Ok(Self {
            row,
            positions,
            contract: None,
        })
    }

    pub(crate) fn basis(&self) -> PyResult<BasisRow> {
        let mut header = self.row.clone();
        let micros = axile_storage::parse_time_us(&header.4 .0).map_err(PyValueError::new_err)?;
        header.4 .1 = micros as f64 / 1_000_000. * 1000.;
        Ok((header, self.details().cloned().collect()))
    }

    pub(crate) fn turnover(&self) -> Vec<TotalsInput> {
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

assets_fields! { snapshot PyAssets [] |assets, py| {
    positions: assets.positions.iter().map(|p| p.get()._snapshot(py)).collect::<PyResult<Vec<_>>>()?,
    closed_position_fees: assets.closed_position_fees().iter().map(|f| f._snapshot(py)).collect::<PyResult<Vec<_>>>()?,
    asset_indices: assets.asset_indices(py)?,
    contract_state: assets.contract_state(py)?,
    raw: assets.raw(),
}
    #[new]
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature=(*, available_cash, total_asset, market_value, positions=None, currency="CNY",
        update_time=None, source="real", broker_type="", trading_day="", commission=None, commission_currency=None,
        closed_position_fees=None, cash_balance=None, asset_indices=None, index_generation=None,
        contract_state=None, positions_known=true, raw=""))]
    fn new(
        py: Python<'_>,
        available_cash: f64,
        total_asset: f64,
        market_value: Option<f64>,
        positions: Option<Vec<Py<PyPosition>>>,
        currency: &str,
        update_time: Option<String>,
        source: &str,
        broker_type: &str,
        trading_day: &str,
        commission: Option<f64>,
        commission_currency: Option<String>,
        closed_position_fees: Option<Vec<Py<PyFee>>>,
        cash_balance: Option<(Option<f64>, Option<f64>)>,
        asset_indices: Option<&Bound<'_, PyDict>>,
        index_generation: Option<u64>,
        contract_state: Option<&Bound<'_, PyDict>>,
        positions_known: bool,
        raw: &str,
    ) -> PyResult<Self> {
        let mut indices = HashMap::<String, Index>::new();
        if let Some(values) = asset_indices.filter(|d| !d.is_empty()) {
            for (key, value) in values.iter() {
                indices.insert(key.extract()?, index_row(&value)?);
            }
        }
        let funds = (
            raw.into(),
            broker_type.into(),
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
            contract: contract_state.map(copy_dict).transpose()?,
        })
    }
    #[staticmethod]
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (available_cash, total_asset, positions_data, broker_type="unknown", currency="CNY", *, cash_balance=None, raw=""))]
    fn create<'py>(
        py: Python<'py>,
        available_cash: f64,
        total_asset: f64,
        positions_data: Vec<Bound<'py, PyAny>>,
        broker_type: &str,
        currency: &str,
        cash_balance: Option<(Option<f64>, Option<f64>)>,
        raw: &str,
    ) -> PyResult<Self> {
        let positions = positions_data.into_iter().map(|item| {
            if let Ok(fields) = item.cast::<PyDict>() {
                Py::new(py, PyPosition::from_fields(fields, false)?)
            } else {
                Ok(item.extract()?)
            }
        }).collect::<PyResult<_>>()?;
        let mut result = Self::new(
            py, available_cash, total_asset, None, Some(positions), currency, None, "real",
            broker_type, "", None, None, None, cash_balance, None, None, None, true, raw,
        )?;
        result.row.2 = result.get_total_position_value();
        Ok(result)
    }
    pub(crate) fn settlement_snapshot(slf: Py<Self>, py: Python<'_>) -> PyResult<(Py<Self>, Option<&'static str>)> {
        let assets = slf.get();
        let status = assets::settlement(&assets.row, assets.details());
        let issue = Some("最终持仓尚未确认");
        match status {
            Settlement::Confirmed => Ok((slf, None)),
            Settlement::Unconfirmed => Ok((slf, issue)),
            Settlement::InvalidVolume => Ok((Py::new(py, Self::unavailable(py)?)?, issue)),
        }
    }
    #[staticmethod]
    pub(crate) fn unavailable(py: Python<'_>) -> PyResult<Self> {
        let row = super::snapshot::unavailable(observed(py, None)?);
        Self::view(py, (row, Vec::new()))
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
    fn raw(&self) -> &str {
        self.row.6 .0.for_display()
    }
    #[getter]
    fn contract_state(&self, py: Python<'_>) -> PyResult<Option<Py<PyDict>>> {
        self.contract
            .as_ref()
            .map(|d| copy_dict(d.bind(py)))
            .transpose()
    }
    #[getter]
    fn asset_indices<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let values = PyDict::new(py);
        for (key, row) in &self.row.6 .7 {
            values.set_item(key, index_dict(py, row)?)?;
        }
        Ok(values)
    }
    #[pyo3(signature=(quotes, local=None))]
    fn valued_futures(
        &self,
        py: Python<'_>,
        quotes: HashMap<String, FuturesQuote>,
        local: Option<(String, String, Option<String>)>,
    ) -> PyResult<Self> {
        let positions = self.positions.iter().map(|position| {
            let pos = position.get();
            let row = valuation::futures_position(&pos.row, &quotes).map_err(super::error)?;
            pos.with_detail(py, row)
        }).collect::<PyResult<_>>()?;
        let mut next = self.with_positions(py, positions);
        if let Some((source, day, stamp)) = local {
            valuation::local_positions(&mut next.row, source, day, stamp);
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
            if let Some(row) = valuation::with_unit_value(&pos.row, &values) {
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
        assets::total_position_value(self.details())
    }
    fn validate_balance(&self) -> bool {
        assets::validate_balance(&self.row)
    }
    #[pyo3(signature=(curr_target, forbidden_symbols=None, risk_symbols=None))]
    fn update_curr_target<'py>(
        &self,
        py: Python<'py>,
        curr_target: Option<&Bound<'py, PyDict>>,
        forbidden_symbols: Option<Vec<String>>,
        risk_symbols: Option<Vec<String>>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let held=self.positions.iter().map(|p| &p.get().row.0).filter(|s|!s.is_empty()).cloned().collect();
        crate::runtime::execution::planning::position_targets(py,curr_target,held,forbidden_symbols.unwrap_or_default(),risk_symbols.unwrap_or_default(),&self.row.6.1)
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

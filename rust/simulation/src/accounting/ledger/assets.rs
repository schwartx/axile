//! 柜台原始估值与扩展字段只对应安装时的版本。回报后数量从实时账本投影。
use super::PyLedger;
use pyo3::{exceptions::PyRuntimeError, prelude::*, types::PyDict};
use std::collections::HashMap;

pub(super) type Header = (f64, f64, Option<f64>, String, String, String, Py<PyDict>);
pub(super) type Detail = (String, bool, f64, f64, Option<f64>, Option<f64>, Py<PyDict>);
pub(super) type Prices = (f64, String, HashMap<String, Option<f64>>);
pub(super) type BasisRow = (Header, Vec<Detail>);

pub(super) struct Basis {
    pub revision: u64,
    pub degraded: bool,
    header: Header,
    rows: Vec<Detail>,
    symbols: HashMap<String, Vec<usize>>,
}

impl Basis {
    pub fn new(revision: u64, degraded: bool, (header, rows): BasisRow) -> Self {
        let mut symbols = HashMap::<String, Vec<usize>>::new();
        for (i, row) in rows.iter().enumerate() {
            symbols.entry(row.0.clone()).or_default().push(i);
        }
        Self {
            revision,
            degraded,
            header,
            rows,
            symbols,
        }
    }

    pub fn prices(&self, py: Python<'_>, stock: bool) -> PyResult<Prices> {
        let mut prices = HashMap::new();
        for row in &self.rows {
            let price = if stock {
                row.4.filter(|v| *v != 0. && row.2 != 0.).map(|v| v / row.2)
            } else {
                row.6
                    .bind(py)
                    .as_any()
                    .get_item("market_value_provenance")?
                    .get_item("price")?
                    .extract()?
            };
            prices.insert(row.0.clone(), price);
        }
        Ok((self.header.0, self.header.4.clone(), prices))
    }

    pub fn header(&self, py: Python<'_>) -> Header {
        let h = &self.header;
        (
            h.0,
            h.1,
            h.2,
            h.3.clone(),
            h.4.clone(),
            h.5.clone(),
            h.6.clone_ref(py),
        )
    }

    pub fn details(&self, py: Python<'_>, symbol: Option<&str>) -> Vec<Detail> {
        let copy = |r: &Detail| (r.0.clone(), r.1, r.2, r.3, r.4, r.5, r.6.clone_ref(py));
        match symbol {
            None => self.rows.iter().map(copy).collect(),
            Some(s) => self
                .symbols
                .get(s)
                .into_iter()
                .flatten()
                .map(|&i| copy(&self.rows[i]))
                .collect(),
        }
    }
}

impl PyLedger {
    pub(super) fn require_run(&self, execution: Option<&str>) -> PyResult<()> {
        if execution.is_some() && self.execution() != execution {
            return Err(PyRuntimeError::new_err(
                "账户执行已切换，禁止继续使用旧会话",
            ));
        }
        if let Some(reason) = self.interruption() {
            return Err(PyRuntimeError::new_err(reason.to_owned()));
        }
        Ok(())
    }
}

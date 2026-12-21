//! 保存、删除及内存更新共用写锁，不把手工下载的信号规格写回交易目录。
use super::*;
use axile_storage::error::AnalysisError;
use axile_storage::instrument_catalog::{self, Specs};
use axile_storage::python::raise;

#[derive(Default)]
pub(super) struct Saved {
    write: Mutex<()>,
    rows: Mutex<BTreeMap<String, Specs>>,
}

impl Saved {
    pub fn close(&self) {
        drop(self.write.lock().unwrap());
    }
}

fn key(row: &Specs) -> String {
    format!("{}.{}", row.exchange, row.symbol).to_ascii_uppercase()
}

pub(super) fn specs(rows: &[Instrument]) -> Result<Vec<Specs>> {
    rows.iter()
        .map(|row| {
            let extra: Value = serde_json::from_slice(&row.extra_json)
                .map_err(|_| Failure::new(UNAVAILABLE, "合约扩展字段无效"))?;
            let field = |key: &str| {
                extra[key]
                    .as_str()
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned)
            };
            Ok(Specs {
                exchange: row.exchange.clone(),
                symbol: row.symbol.clone(),
                kind: row.kind.clone(),
                expiry: row.expiry.clone(),
                multiplier: row.multiplier.unwrap(),
                tick: row.tick.unwrap(),
                extra: (field("UnderlyingInstrID"), field("ProductID")),
            })
        })
        .collect()
}

impl Catalog {
    pub fn restore(&self, date: &str) -> std::result::Result<(), AnalysisError> {
        let rows = instrument_catalog::load(&self.path, date)?;
        *self.saved.rows.lock().unwrap() = rows.into_iter().map(|row| (key(&row), row)).collect();
        Ok(())
    }

    pub(super) fn save(
        &self,
        rows: Vec<Specs>,
        source: &str,
    ) -> std::result::Result<Value, AnalysisError> {
        let _guard = self.saved.write.lock().unwrap();
        if self.state.lock().unwrap().closed {
            return Err(AnalysisError::new("INSTRUMENT_CATALOG", "合约目录已关闭"));
        }
        let receipt = instrument_catalog::save(&self.path, &rows, source, now_us())?;
        let kept = receipt["kept"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect::<HashSet<_>>();
        let mut saved = self.saved.rows.lock().unwrap();
        for row in rows {
            if !kept.contains(format!("{}.{}", row.exchange, row.symbol).as_str()) {
                saved.insert(key(&row), row);
            }
        }
        Ok(receipt)
    }
}

#[pyclass(frozen, name = "InstrumentCatalog")]
pub(in crate::supervisor) struct CatalogView(pub Arc<Catalog>);

#[pymethods]
impl CatalogView {
    #[new]
    fn new(path: String, ensure: f64, demand: f64, source: f64, refresh: f64) -> PyResult<Self> {
        let duration = |seconds| {
            Duration::try_from_secs_f64(seconds)
                .map_err(|_| pyo3::exceptions::PyValueError::new_err("无效合约目录预算"))
        };
        Ok(Self(Arc::new(Catalog {
            path,
            ensure: duration(ensure)?,
            demand: duration(demand)?,
            source: duration(source)?,
            refresh: duration(refresh)?,
            state: Mutex::default(),
            saved: Saved::default(),
        })))
    }

    fn save_signal_specs(
        &self,
        py: Python<'_>,
        rows: Vec<Specs>,
        source: &str,
    ) -> PyResult<Py<PyAny>> {
        if rows
            .iter()
            .any(|r| !r.multiplier.is_finite() || !r.tick.is_finite())
        {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "合约规格须为有限数",
            ));
        }
        let receipt = py.detach(|| self.0.save(rows, source)).map_err(raise)?;
        json_to_py(py, &receipt)
    }

    fn delete_signal_spec(&self, py: Python<'_>, exchange: &str, symbol: &str) -> PyResult<bool> {
        py.detach(|| {
            let _guard = self.0.saved.write.lock().unwrap();
            let result = instrument_catalog::delete(
                &self.0.path,
                &json!({"exchange":exchange,"symbol":symbol}),
            )?;
            self.0
                .saved
                .rows
                .lock()
                .unwrap()
                .remove(&format!("{exchange}.{symbol}").to_ascii_uppercase());
            Ok(result == true)
        })
        .map_err(raise)
    }

    fn cached_signal_specs(&self, symbol: &str, date: &str) -> Option<(f64, f64)> {
        self.0
            .saved
            .rows
            .lock()
            .unwrap()
            .get(&symbol.to_ascii_uppercase())
            .filter(|row| row.expiry.is_empty() || row.expiry.as_str() >= date)
            .map(|row| (row.multiplier, row.tick))
    }

    fn search_saved_futures(&self, prefix: &str, date: &str) -> Vec<(String, String)> {
        let prefix = prefix.to_ascii_lowercase();
        self.0
            .saved
            .rows
            .lock()
            .unwrap()
            .values()
            .filter(|r| {
                r.kind == "FUTURE"
                    && r.symbol.to_ascii_lowercase().starts_with(&prefix)
                    && (r.expiry.is_empty() || r.expiry.as_str() >= date)
            })
            .map(|r| (r.symbol.clone(), r.exchange.clone()))
            .collect()
    }

    fn cached(&self, symbol: &str, date: &str) -> PyResult<Option<(f64, f64)>> {
        let state = self.0.state.lock().unwrap();
        Ok(lookup(&state.rows, symbol, date)
            .map_err(Failure::python)?
            .and_then(|row| Some((row.multiplier?, row.tick?))))
    }

    fn refresh(&self, py: Python<'_>, date: String) -> PyResult<Py<PyAny>> {
        json_to_py(py, &self.0.refresh(None, date))
    }

    fn task(&self, py: Python<'_>, id: &str) -> PyResult<Option<Py<PyAny>>> {
        let state = self.0.state.lock().unwrap();
        state
            .tasks
            .iter()
            .find(|task| task["task_id"] == id)
            .map(|task| json_to_py(py, task))
            .transpose()
    }

    fn status(&self, py: Python<'_>, date: &str) -> PyResult<Py<PyAny>> {
        let state = self.0.state.lock().unwrap();
        json_to_py(
            py,
            &json!({"records":state.rows.values().filter(|r|r.current(date)).count(),
            "last_success_at":state.success,"last_error":state.error,
            "sources":state.sources.values().filter(|(s,_)|s.enabled).count(),"current_task":state.active()}),
        )
    }
}

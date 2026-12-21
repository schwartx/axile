//! 组合和策略回调共享账户提供的同一份终止条件。执行推进和结果提交由 Rust 持有。
use super::{Broker, Risk};
use crate::{
    accounting::{self, payload, PyLedger},
    runtime::{Control, Error, Result},
};
use axile_storage::python::json_to_py;
use pyo3::prelude::*;
use serde_json::Value;
use std::sync::Arc;

#[pyclass(frozen)]
struct Controller(Arc<Control>);

#[pymethods]
impl Controller {
    #[getter]
    fn deadline(&self) -> Option<f64> {
        self.0.deadline()
    }
    fn active(&self, ledger: &PyLedger) -> Option<(String, String, Option<String>)> {
        let data = self.0.active(ledger.0.interruption())?;
        Some((
            data["trigger"].as_str()?.into(),
            data["mode"].as_str()?.into(),
            data["reason"].as_str().map(String::from),
        ))
    }
    fn checkpoint(&self, ledger: &PyLedger) -> PyResult<()> {
        Ok(self.0.checkpoint(ledger.0.interruption())?)
    }
}

pub(crate) struct Algorithm {
    sdk: Py<PyAny>,
    pump: Py<PyAny>,
}

pub(crate) struct Plan {
    pub closed: bool,
    pub closed_symbols: Vec<String>,
    pub assets: Value,
}

impl Drop for Algorithm {
    fn drop(&mut self) {
        Python::attach(|py| {
            let _ = self.sdk.setattr(py, "executor", py.None());
        });
    }
}

impl Broker {
    pub fn portfolio(&self, code: &str, key: &str, settings: &Value) -> Result<Value> {
        self.call(|sdk| {
            payload(&sdk.call_method1("portfolio", (code, key, json_to_py(sdk.py(), settings)?))?)
        })
    }
    pub fn preview(&self, code: &str, settings: &Value) -> Result<Value> {
        self.call(|sdk| {
            payload(&sdk.call_method1(
                "portfolio",
                (code, sdk.py().None(), json_to_py(sdk.py(), settings)?),
            )?)
        })
    }
    pub fn algorithm(&self, key: &str, clear: bool, control: Arc<Control>) -> Result<Algorithm> {
        self.call(|sdk| {
            let pump = sdk.call_method1("algorithm", (key, clear, Controller(control)))?;
            sdk.setattr("executor", &pump)?;
            Ok(Algorithm {
                sdk: sdk.clone().unbind(),
                pump: pump.unbind(),
            })
        })
    }
    pub fn wake_algorithm(&self) {
        let _ = self.call(|sdk| {
            let pump = sdk.getattr("executor")?;
            if !pump.is_none() && pump.hasattr("_loop")? {
                pump.call_method0("signal")?;
            }
            Ok(())
        });
    }
}

impl Algorithm {
    pub fn context(&self, trigger: &str, label: Option<&str>) -> Result<()> {
        Python::attach(|py| {
            self.pump
                .call_method1(py, "set_context", (trigger, label))?;
            Ok(())
        })
    }
    pub fn read_assets(&self, positions: bool, quantity: bool) -> Result<()> {
        Python::attach(|py| {
            let assets = self
                .sdk
                .call_method1(py, "initial_assets", (positions, quantity))?;
            self.pump.setattr(py, "snapshot", assets)?;
            Ok(())
        })
    }
    pub fn prepare(
        &self,
        facts: &Value,
        window: (String, bool, i64, u16, Option<i64>),
    ) -> Result<Plan> {
        Python::attach(|py| {
            let pump = self.pump.bind(py);
            for (field, name) in [
                ("algorithm", "algorithm"),
                ("product_algorithms", "product_algorithms"),
                ("gm_session", "gm_session"),
                ("trade_rules", "trade_rules"),
                ("forbidden_symbols", "forbidden_symbols"),
                ("risk_symbols", "risk_symbols"),
                ("last_target", "last_target"),
            ] {
                pump.setattr(name, json_to_py(py, &facts[field])?)?;
            }
            let prepared = accounting::prepare_execution(pump, window)?;
            let plan = Plan {
                closed: prepared.all_closed,
                closed_symbols: prepared.closed_symbols(),
                assets: payload(&pump.getattr("snapshot")?)?,
            };
            pump.setattr("prepared", prepared)?;
            Ok(plan)
        })
    }
    pub fn drive(&self, risk: &Risk, deadline: Option<f64>) -> Result<Value> {
        Python::attach(|py| {
            let pump = self.pump.bind(py);
            let sdk = self.sdk.bind(py);
            let guard = risk
                .primary(py)
                .ok_or_else(|| Error::internal("缺少账户额度"))?;
            let calls = sdk.call_method0("strategy_calls")?;
            let parallel = pump
                .call_method0("_max_parallel_symbol_workers")?
                .extract()?;
            accounting::drive(
                pump,
                guard.bind(py),
                &calls.get_item(0)?,
                &calls.get_item(1)?,
                &sdk.getattr("logger")?,
                deadline,
                true,
                parallel,
            )?;
            Ok(payload(&calls.get_item(2)?.call1((pump,))?)?)
        })
    }
}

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

use pyo3::types::PyDict;

pub(crate) struct Algorithm {
    sdk: Py<PyAny>,
    key: String,
    clear: bool,
    control: Arc<Control>,
    inputs: Py<PyDict>,
}

pub(crate) struct Plan {
    pub closed: bool,
    pub closed_symbols: Vec<String>,
    pub assets: Value,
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
            Ok(Algorithm {
                sdk: sdk.clone().unbind(),
                key: key.into(),
                clear,
                control,
                inputs: PyDict::new(sdk.py()).unbind(),
            })
        })
    }
    pub fn wake_algorithm(&self) {
        let _ = self.call(|sdk| {
            let wake = sdk.getattr("ledger")?.getattr("on_change")?;
            if !wake.is_none() {
                wake.call1((true,))?;
            }
            Ok(())
        });
    }
}

impl Algorithm {
    pub fn context(&self, trigger: &str, label: Option<&str>) -> Result<()> {
        Python::attach(|py| {
            let context = PyDict::new(py);
            context.set_item("trigger_source", trigger)?;
            context.set_item("algorithm", label)?;
            context.set_item("execution_id", &self.key)?;
            context.set_item("account_id", self.sdk.getattr(py, "account_id")?)?;
            self.inputs.bind(py).set_item("context", context)?;
            Ok(())
        })
    }
    pub fn read_assets(&self, positions: bool, quantity: bool) -> Result<()> {
        Python::attach(|py| {
            let assets =
                self.sdk
                    .call_method1(py, "initial_assets", (&self.key, positions, quantity))?;
            self.inputs.bind(py).set_item("snapshot", assets)?;
            Ok(())
        })
    }
    pub fn prepare(
        &self,
        facts: &Value,
        window: (String, bool, i64, u16, Option<i64>),
    ) -> Result<Plan> {
        Python::attach(|py| {
            let inputs = self.inputs.bind(py);
            let book = self.sdk.bind(py).getattr("ledger")?;
            let prepared = accounting::prepare_plan(
                &*book.extract::<PyRef<PyLedger>>().map_err(PyErr::from)?,
                facts,
                self.clear,
                window,
            )?;
            let plan = Plan {
                closed: prepared.all_closed,
                closed_symbols: prepared.closed_symbols(),
                assets: payload(&inputs.get_item("snapshot")?.unwrap())?,
            };
            let fields = PyDict::new(py);
            for name in [
                "algorithm",
                "product_algorithms",
                "gm_session",
                "target_mode",
                "trade_rules",
            ] {
                fields.set_item(name, json_to_py(py, &facts[name])?)?;
            }
            inputs.set_item("facts", fields)?;
            inputs.set_item("prepared", prepared)?;
            Ok(plan)
        })
    }
    pub fn drive(&self, risk: &Risk, deadline: Option<f64>) -> Result<Value> {
        Python::attach(|py| {
            let guard = risk
                .primary(py)
                .ok_or_else(|| Error::internal("缺少账户额度"))?;
            let result = accounting::drive(
                self.sdk.bind(py),
                &self.key,
                self.inputs.bind(py),
                guard.bind(py),
                self.control.clone(),
                deadline,
            )?;
            Ok(payload(&result)?)
        })
    }
}

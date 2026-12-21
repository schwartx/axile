//! 策略配置的原生快照仅用于配置输入和展示，不重建 Python 业务模型。

use axile_accounting::control::{Policy, Rules};
use std::collections::{BTreeMap, BTreeSet};

use pyo3::prelude::*;
use pyo3::types::{
    PyBool, PyDict, PyFloat, PyFrozenSet, PyInt, PyList, PySet, PyString, PyTuple, PyType,
};
use serde_json::Value;

use crate::control_policy::*;
use crate::python::json_to_py;

impl From<ConfigError> for PyErr {
    fn from(error: ConfigError) -> Self {
        Python::attach(|py| {
            let result = py
                .import("axile.server.db.models.account")?
                .getattr("AccountControlConfigError")?
                .call1((error.code, error.path, error.message))?;
            Ok::<_, PyErr>(PyErr::from_value(result))
        })
        .unwrap_or_else(|error| error)
    }
}

pub(crate) fn input(value: &Bound<'_, PyAny>) -> PyResult<Value> {
    input_at(value, &mut Vec::new())
}

fn input_error(path: &[String], code: &'static str, message: &str) -> PyErr {
    let mut error = ConfigError::new(code, message);
    error.path = path.to_vec();
    error.into()
}

fn input_string(value: &Bound<'_, PyString>, path: &[String]) -> PyResult<String> {
    value.to_str().map(str::to_owned).map_err(|_| {
        input_error(
            path,
            "CONTROL_CONFIG_INVALID_TYPE",
            "配置字符串必须是有效的 Unicode",
        )
    })
}

fn input_at(value: &Bound<'_, PyAny>, path: &mut Vec<String>) -> PyResult<Value> {
    if path.len() > 32 {
        return Err(input_error(
            path,
            "CONTROL_CONFIG_NESTING_LIMIT",
            "配置嵌套过深或存在循环引用",
        ));
    }
    if value.is_none() {
        return Ok(Value::Null);
    }
    if let Ok(fields) = value.cast::<PyDict>() {
        let mut result = serde_json::Map::new();
        for (key, value) in fields.iter() {
            let key = input_string(
                key.cast::<PyString>().map_err(|_| {
                    input_error(
                        path,
                        "CONTROL_CONFIG_INVALID_TYPE",
                        "配置对象的 key 必须是字符串",
                    )
                })?,
                path,
            )?;
            path.push(key.clone());
            let converted = input_at(&value, path);
            path.pop();
            result.insert(key, converted?);
        }
        return Ok(Value::Object(result));
    }
    if value.is_instance_of::<PyBool>() {
        return value.extract().map(Value::Bool);
    }
    if value.is_instance_of::<PyInt>() {
        return value
            .extract::<i64>()
            .map(|n| Value::Number(n.into()))
            .map_err(|_| {
                input_error(
                    path,
                    "CONTROL_CONFIG_OUT_OF_RANGE",
                    "整数超出 64 位有符号范围",
                )
            });
    }
    if value.is_instance_of::<PyFloat>() {
        return serde_json::Number::from_f64(value.extract()?)
            .map(Value::Number)
            .ok_or_else(|| {
                input_error(
                    path,
                    "CONTROL_CONFIG_INVALID_TYPE",
                    "配置不接受 NaN 或 Infinity",
                )
            });
    }
    if let Ok(value) = value.cast::<PyString>() {
        return input_string(value, path).map(Value::String);
    }
    if value.is_instance_of::<PyList>()
        || value.is_instance_of::<PyTuple>()
        || value.is_instance_of::<PySet>()
        || value.is_instance_of::<PyFrozenSet>()
    {
        let mut result = Vec::new();
        for (index, item) in value.try_iter()?.enumerate() {
            path.push(index.to_string());
            let converted = input_at(&item?, path);
            path.pop();
            result.push(converted?);
        }
        return Ok(Value::Array(result));
    }
    macro_rules! native_value {
        ($($name:ty),+) => {$(
            if let Ok(value) = value.extract::<PyRef<'_, $name>>() {
                return Ok(serde_json::to_value(&*value).expect("control policy serializes to JSON"));
            }
        )+};
    }
    native_value!(
        AccountControlTriggerBehavior,
        AccountControlRuleOverride,
        AccountControlRule,
        AccountControlScopeOverride,
        AccountControlScopePolicy,
        AccountControlOperationOverride,
        AccountControlOperationPolicy,
        AccountControlOverride,
        AccountControlPolicy,
        EffectiveAccountControlPolicy
    );
    Err(input_error(
        path,
        "CONTROL_CONFIG_INVALID_TYPE",
        "配置只接受 JSON 值或原生策略对象",
    ))
}

macro_rules! model {
    ($name:ident, {$($methods:tt)*}) => {
        #[pymethods]
        impl $name {
            #[new]
            #[pyo3(signature = (**kwargs))]
            fn new(_py: Python<'_>, kwargs: Option<&Bound<'_, PyDict>>) -> PyResult<Self> {
                let value = kwargs.map_or_else(|| Ok(serde_json::json!({})), |value| input(value.as_any()))?;
                parse(value).map_err(PyErr::from)
            }

            #[classmethod]
            fn model_validate(_class: &Bound<'_, PyType>, value: &Bound<'_, PyAny>) -> PyResult<Self> {
                if let Ok(value) = value.extract::<PyRef<'_, Self>>() { return Ok(value.clone()); }
                parse(input(value)?).map_err(PyErr::from)
            }

            #[pyo3(signature = (*, mode = "python", exclude = None))]
            fn model_dump(&self, py: Python<'_>, mode: &str, exclude: Option<BTreeSet<String>>) -> PyResult<Py<PyAny>> {
                let _ = mode;
                let mut value = serde_json::to_value(self).expect("control policy serializes to JSON");
                if let Some(exclude) = exclude { for key in exclude { value.as_object_mut().unwrap().remove(&key); } }
                json_to_py(py, &value)
            }

            #[pyo3(signature = (*, deep = false, update = None))]
            fn model_copy(&self, deep: bool, update: Option<&Bound<'_, PyDict>>) -> PyResult<Self> {
                let _ = deep;
                let Some(update) = update else { return Ok(self.clone()); };
                let mut value = serde_json::to_value(self).unwrap();
                value.as_object_mut().unwrap().extend(input(update.as_any())?.as_object().unwrap().clone());
                parse(value).map_err(PyErr::from)
            }

            fn __deepcopy__(&self, _memo: &Bound<'_, PyAny>) -> Self { self.clone() }
            $($methods)*
        }
    };
}

model!(AccountControlRuleOverride, {});
model!(AccountControlRule, {});
model!(AccountControlScopeOverride, {});
model!(AccountControlScopePolicy, {});
model!(AccountControlOperationOverride, {});
model!(AccountControlOperationPolicy, {});
model!(AccountControlOverride, {});
fn control_rules(scope: &AccountControlScopePolicy) -> Rules {
    [&scope.per_day, &scope.per_minute, &scope.min_interval_ms].map(|rule| {
        rule.as_ref().map(|r| {
            (
                r.limit,
                r.on_trigger == AccountControlTriggerBehavior::BLOCK,
            )
        })
    })
}
fn control_input(
    zone: &str,
    ops: &BTreeMap<String, AccountControlOperationPolicy>,
    groups: &BTreeMap<String, AccountControlScopePolicy>,
) -> Policy {
    (
        zone.into(),
        ops.iter()
            .map(|(key, v)| {
                (
                    key.clone(),
                    (
                        v.priority,
                        control_rules(&v.account),
                        v.symbol.as_ref().map(control_rules),
                        v.daily_warning_percent,
                        Vec::new(),
                    ),
                )
            })
            .collect(),
        groups
            .iter()
            .map(|(k, v)| (k.clone(), control_rules(v)))
            .collect(),
    )
}
model!(AccountControlPolicy, {
    fn flow_input(&self) -> Policy {
        control_input(&self.timezone, &self.operations, &self.groups)
    }
    fn operation(&self, key: &str) -> Option<AccountControlOperationPolicy> {
        self.operations.get(key).cloned()
    }
    fn group(&self, key: &str) -> Option<AccountControlScopePolicy> {
        self.groups.get(key).cloned()
    }
    fn groups_for(&self, _operation: &str) -> Vec<String> {
        Vec::new()
    }
    fn operations_in(&self, _group: &str) -> Vec<String> {
        Vec::new()
    }
});
model!(EffectiveAccountControlPolicy, {
    pub(crate) fn flow_input(&self) -> Policy {
        let mut policy = control_input(&self.timezone, &self.operations, &self.groups);
        for op in self.operation_groups.keys() {
            policy
                .1
                .entry(op.clone())
                .or_insert_with(|| (100, [None; 3], None, None, Vec::new()))
                .4 = self.groups_for(op);
        }
        policy
    }
    fn operation(&self, key: &str) -> Option<AccountControlOperationPolicy> {
        self.operations.get(key).cloned()
    }
    fn group(&self, key: &str) -> Option<AccountControlScopePolicy> {
        self.groups.get(key).cloned()
    }
    fn groups_for(&self, operation: &str) -> Vec<String> {
        self.operation_groups
            .get(operation)
            .map(|groups| groups.iter().cloned().collect())
            .unwrap_or_default()
    }
    fn operations_in(&self, group: &str) -> Vec<String> {
        self.operation_groups
            .iter()
            .filter(|(_, groups)| groups.contains(group))
            .map(|(key, _)| key.clone())
            .collect()
    }
});

#[pymethods]
impl AccountControlTriggerBehavior {
    #[getter]
    fn value(&self) -> &'static str {
        match self {
            Self::WAIT => "wait",
            Self::BLOCK => "block",
        }
    }

    fn __str__(&self) -> &'static str {
        self.value()
    }
}

fn override_input(value: &Bound<'_, PyAny>) -> PyResult<Option<AccountControlOverride>> {
    if value.is_none() {
        return Ok(None);
    }
    if let Ok(value) = value.extract::<PyRef<'_, AccountControlOverride>>() {
        return Ok(Some(value.clone()));
    }
    parse_override(input(value)?).map_err(PyErr::from)
}

#[pyfunction]
fn ensure_account_control_preset_compatible(key: &str, broker_type: &str) -> PyResult<()> {
    ensure_compatible(key, broker_type).map_err(PyErr::from)
}

#[pyfunction]
#[pyo3(signature = (preset_key, override_=None))]
fn resolve_control_policy(
    preset_key: String,
    override_: Option<&Bound<'_, PyAny>>,
) -> PyResult<EffectiveAccountControlPolicy> {
    let config = override_.map(override_input).transpose()?.flatten();
    resolve(preset_key, config.as_ref()).map_err(PyErr::from)
}

pub fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<AccountControlTriggerBehavior>()?;
    module.add_class::<AccountControlRuleOverride>()?;
    module.add_class::<AccountControlRule>()?;
    module.add_class::<AccountControlScopeOverride>()?;
    module.add_class::<AccountControlScopePolicy>()?;
    module.add_class::<AccountControlOperationOverride>()?;
    module.add_class::<AccountControlOperationPolicy>()?;
    module.add_class::<AccountControlOverride>()?;
    module.add_class::<AccountControlPolicy>()?;
    module.add_class::<EffectiveAccountControlPolicy>()?;
    module.add_function(wrap_pyfunction!(
        ensure_account_control_preset_compatible,
        module
    )?)?;
    module.add_function(wrap_pyfunction!(resolve_control_policy, module)?)?;
    Ok(())
}

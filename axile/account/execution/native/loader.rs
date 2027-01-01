//! Metadata-only discovery. Only the selected trusted binary is opened.
use super::abi::*;
use crate::runtime::{Error, Result};
use libloading::Library;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

const ADAPTER: &str = "axile.algorithm.python";
static ADAPTER_PATH: RwLock<Option<PathBuf>> = RwLock::new(None);
pub fn set_adapter(path: PathBuf) {
    *ADAPTER_PATH.write().unwrap() = Some(path);
}
const BUILTIN: &str = "axile.single-maker.native";
const TWAP: &str = "axile.twap.native";
static PATHS: RwLock<Vec<PathBuf>> = RwLock::new(Vec::new());
pub fn set_paths(paths: Vec<PathBuf>) {
    *PATHS.write().unwrap() = paths;
}

#[derive(Deserialize)]
struct Manifest {
    id: String,
    version: String,
    #[serde(default)]
    method: String,
    kind: String,
    language: String,
    lifecycle: String,
    library: String,
    entry: String,
    abi_min: u32,
    abi_max: u32,
    #[serde(default)]
    brokers: Vec<String>,
    #[serde(default)]
    models: Vec<String>,
    required: Vec<String>,
    #[serde(default)]
    optional: Vec<String>,
    schema: String,
}
fn read(path: &Path) -> Result<Value> {
    let data = fs::read(path).map_err(|e| Error::invalid(format!("{}: {e}", path.display())))?;
    serde_json::from_slice(&data).map_err(|e| Error::invalid(format!("{}: {e}", path.display())))
}
fn discover() -> Result<BTreeMap<String, (PathBuf, Manifest)>> {
    let mut found = BTreeMap::new();
    for (index, root) in PATHS.read().unwrap().iter().enumerate() {
        if !root.exists() {
            continue;
        }
        for dir in fs::read_dir(root)? {
            let path = dir?.path().join("plugin.json");
            if !path.is_file() {
                continue;
            }
            let doc = read(&path)?;
            if doc["enabled"] == false {
                continue;
            }
            let m: Manifest = serde_json::from_value(doc)
                .map_err(|e| Error::invalid(format!("{}: {e}", path.display())))?;
            let id = m.id.clone();
            if id.is_empty()
                || m.lifecycle == "task" && m.method.is_empty()
                || m.language.is_empty()
                || m.version.is_empty()
                || matches!(id.as_str(), ADAPTER | "native" | "python")
                || (index != 0 && matches!(id.as_str(), BUILTIN | TWAP))
            {
                return Err(Error::invalid(format!(
                    "{}: 无效或保留的插件标识 {id}",
                    path.display()
                )));
            }
            if let Some((other, _)) = found.insert(id.clone(), (path.clone(), m)) {
                return Err(Error::invalid(format!(
                    "重复插件 {id}: {} / {}",
                    other.display(),
                    path.display()
                )));
            }
        }
    }
    Ok(found)
}
fn local(path: &Path, name: &str) -> Result<PathBuf> {
    if Path::new(name).file_name() != Some(std::ffi::OsStr::new(name)) {
        return Err(Error::invalid(format!("插件文件名无效 {name}")));
    }
    Ok(path.with_file_name(name))
}
fn compatible(m: &Manifest, method: &str, broker: &str, model: &str) -> Result<()> {
    if m.method != method
        || m.kind != "algorithm"
        || m.lifecycle != "task"
        || m.abi_min > ABI
        || m.abi_max < ABI
        || m.entry != "axile_plugin_init"
    {
        return Err(Error::invalid("任务类型、入口、算法或 ABI 不兼容"));
    }
    if (!m.brokers.is_empty() && !m.brokers.iter().any(|b| b == broker))
        || (!model.is_empty() && !m.models.is_empty() && !m.models.iter().any(|s| s == model))
    {
        return Err(Error::invalid(format!("不兼容交易接口 {broker}/{model}")));
    }
    for cap in &m.required {
        if !matches!(
            cap.as_str(),
            "quote"
                | "limit"
                | "market"
                | "order"
                | "position"
                | "cancel"
                | "replace"
                | "timer"
                | "concurrent"
                | "trade"
                | "trace"
                | "depth"
                | "quote_stream"
                | "volume"
                | "market_trade"
                | "retain"
                | "memory"
        ) || broker == "sim" && matches!(cap.as_str(), "market" | "market_trade")
        {
            return Err(Error::invalid(format!("不支持插件能力 {cap}")));
        }
    }
    Ok(())
}
pub fn catalog(filter: Option<(&str, &str)>) -> Result<Vec<Value>> {
    discover()?
        .into_values()
        .filter(|(_, m)| {
            m.lifecycle == "task"
                && m.kind == "algorithm"
                && filter
                    .is_none_or(|(broker, model)| compatible(m, &m.method, broker, model).is_ok())
        })
        .map(|(path, m)| {
            let mut doc = read(&path)?;
            doc["params_schema"] = read(&local(&path, &m.schema)?)?;
            Ok(doc)
        })
        .collect()
}
fn resident_compatible(m: &Manifest, kind: &str, broker: &str, model: &str) -> Result<()> {
    let python = m.language == "python";
    if m.kind != kind
        || m.lifecycle != "resident"
        || m.abi_min > ABI
        || m.abi_max < ABI
        || m.entry
            != if python {
                "create"
            } else {
                "axile_plugin_init"
            }
        || (!m.brokers.is_empty() && !m.brokers.iter().any(|b| b == broker))
        || (!model.is_empty() && !m.models.is_empty() && !m.models.iter().any(|s| s == model))
    {
        return Err(Error::invalid(format!(
            "常驻插件 {} 不兼容 {kind}/{broker}/{model} 或 ABI",
            m.id
        )));
    }
    for cap in &m.required {
        if !matches!(
            cap.as_str(),
            "quote"
                | "order"
                | "trade"
                | "position"
                | "limit"
                | "market"
                | "cancel"
                | "depth"
                | "timer"
                | "trace"
                | "checkpoint"
                | "conditional"
                | "direct"
                | "target"
        ) || kind == "strategy" && cap == "target"
            || kind != "strategy" && cap == "conditional"
            || broker == "sim" && cap == "market"
        {
            return Err(Error::invalid(format!(
                "常驻插件 {} 要求不支持的能力 {cap}",
                m.id
            )));
        }
    }
    Ok(())
}

/// 目录和参数校验不执行用户代码。路径仅取自受信目录中的清单。
pub fn resident_catalog(broker: &str, model: &str) -> Result<Vec<Value>> {
    discover()?
        .into_values()
        .filter(|(_, m)| {
            matches!(m.kind.as_str(), "algorithm" | "strategy")
                && resident_compatible(m, &m.kind, broker, model).is_ok()
        })
        .map(|(path, m)| {
            Ok(
                json!({"id":m.id,"version":m.version,"kind":m.kind,"language":m.language,
                "required":m.required,"params_schema":read(&local(&path,&m.schema)?)?}),
            )
        })
        .collect()
}

fn resident_manifest(
    binding: &axile_storage::resident::Binding,
    kind: &str,
    broker: &str,
    model: &str,
) -> Result<(PathBuf, Manifest, Value)> {
    let (path, m) = discover()?
        .remove(&binding.plugin)
        .ok_or_else(|| Error::invalid(format!("未安装或已禁用常驻插件 {}", binding.plugin)))?;
    resident_compatible(&m, kind, broker, model)?;
    let params = serde_json::from_slice(&params(
        &json!({"params":binding.params}),
        &read(&local(&path, &m.schema)?)?,
    )?)?;
    Ok((path, m, params))
}

pub fn validate_resident(
    binding: &axile_storage::resident::Binding,
    kind: &str,
    broker: &str,
    model: &str,
) -> Result<()> {
    resident_manifest(binding, kind, broker, model).map(drop)
}

fn check(key: &str, v: &Value, s: &Value) -> Result<()> {
    let valid = match s["type"].as_str() {
        Some("boolean") => v.is_boolean(),
        Some("number") => v.is_number(),
        Some("integer") => v.is_i64() || v.is_u64(),
        Some("string") => v.is_string(),
        Some("array") => {
            if let Some(items) = v.as_array() {
                for item in items {
                    check(key, item, &s["items"])?;
                }
                true
            } else {
                false
            }
        }
        None => s["enum"].is_array(),
        _ => false,
    };
    if !valid
        || s["enum"].as_array().is_some_and(|a| !a.contains(v))
        || v.as_f64().is_some_and(|n| {
            s["minimum"].as_f64().is_some_and(|x| n < x)
                || s["maximum"].as_f64().is_some_and(|x| n > x)
        })
    {
        return Err(Error::invalid(format!("插件参数 {key} 不符合 Schema")));
    }
    Ok(())
}
fn params(config: &Value, schema: &Value) -> Result<Vec<u8>> {
    let properties = schema["properties"]
        .as_object()
        .ok_or_else(|| Error::invalid("插件参数缺少 properties"))?;
    let mut data = config["params"].clone();
    if data.is_null() {
        data = json!({})
    }
    let obj = data
        .as_object_mut()
        .ok_or_else(|| Error::invalid("插件参数必须是对象"))?;
    if schema["additionalProperties"] == false {
        if let Some(k) = obj.keys().find(|k| !properties.contains_key(*k)) {
            return Err(Error::invalid(format!("未知插件参数 {k}")));
        }
    }
    for (k, s) in properties {
        if let Some(default) = s.get("default") {
            obj.entry(k).or_insert_with(|| default.clone());
        }
        if let Some(v) = obj.get(k) {
            check(k, v, s)?;
        }
    }
    if let Some(keys) = schema["required"].as_array() {
        for key in keys {
            if !obj.contains_key(key.as_str().unwrap_or("")) {
                return Err(Error::invalid(format!("缺少插件参数 {key}")));
            }
        }
    }
    Ok(serde_json::to_vec(&data)?)
}

pub struct Plan {
    pub(super) api: Plugin,
    pub params: Vec<u8>,
    pub market_trades: bool,
    pub exercise: bool,
    pub adapter: bool,
    pub volume: bool,
    pub identity: Value,
    _library: Arc<Library>,
}
// Only immutable strings and code addresses from the pinned library are shared.
// Mutable plugin data is owned by a single Instance and never shared.
unsafe impl Send for Plan {}
unsafe impl Sync for Plan {}
impl Plan {
    pub fn resident(
        binding: &axile_storage::resident::Binding,
        kind: &str,
        broker: &str,
        model: &str,
    ) -> Result<Arc<Self>> {
        let (path, m, params) = resident_manifest(binding, kind, broker, model)?;
        if m.language != "python" {
            return Self::open(&path, m, &json!({"params":params}), broker).map(Arc::new);
        }
        let source = local(&path, &m.library)?.canonicalize()?;
        if source.extension().is_none_or(|e| e != "py")
            || source.parent() != path.canonicalize()?.parent()
        {
            return Err(Error::invalid("Python 常驻插件必须是清单同目录的 .py 文件"));
        }
        let adapter = ADAPTER_PATH
            .read()
            .unwrap()
            .clone()
            .ok_or_else(|| Error::invalid("未安装 Python 适配器"))?
            .join("plugin.json");
        let doc = read(&adapter)?;
        if doc["enabled"] == false || doc["id"] != ADAPTER {
            return Err(Error::invalid("Python 适配器已停用或损坏"));
        }
        let config = json!({"params":{"method":m.id,"params":params,"broker":broker,"model":model,
            "resident":{"source":source,"version":m.version}}});
        let mut plan = Self::load(
            &adapter,
            serde_json::from_value(doc)?,
            "*",
            &config,
            broker,
            model,
        )?;
        plan.identity = json!({"id":m.id,"version":m.version,"abi":ABI,"implementation":"python"});
        Ok(Arc::new(plan))
    }
    /// Both account and replay must resolve an actual plugin before launching a leg.
    pub fn execution(config: &Value, broker: &str, model: &str) -> Result<Arc<Self>> {
        if let Some(plan) = Self::resolve(config, broker, model)? {
            return Ok(plan);
        }
        let path = ADAPTER_PATH
            .read()
            .unwrap()
            .clone()
            .ok_or_else(|| Error::invalid("Python 算法适配器尚未安装"))?
            .join("plugin.json");
        let doc = read(&path)?;
        if doc["enabled"] == false || doc["id"] != ADAPTER || doc["method"] != "*" {
            return Err(Error::invalid("无效或停用的 Python 算法适配器"));
        }
        let m = serde_json::from_value(doc)?;
        let input = json!({"params":{"method":config["method"],"params":config["params"],"broker":broker,"model":model}});
        Self::load(&path, m, "*", &input, broker, model)
            .map(Arc::new)
            .map_err(|e| Error::invalid(format!("{ADAPTER} ({}): {}", path.display(), e.message)))
    }

    pub fn resolve(config: &Value, broker: &str, model: &str) -> Result<Option<Arc<Self>>> {
        let method = config["method"]
            .as_str()
            .ok_or_else(|| Error::invalid("缺少算法名称"))?;
        let implementation = match config.get("implementation") {
            None if matches!(method, "SINGLE-MAKER" | "TWAP") => "native",
            None => return Ok(None),
            Some(v) => v
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| Error::invalid("无效算法实现"))?,
        };
        if implementation == "python" {
            if matches!(method, "SINGLE-MAKER" | "TWAP") {
                return Err(Error::invalid(format!(
                    "{method} 仅提供原生实现，请移除 implementation: python"
                )));
            }
            return Ok(None);
        }
        let mut found = discover()?;
        let id = match implementation {
            "native" if method == "SINGLE-MAKER" => BUILTIN.to_owned(),
            "native" if method == "TWAP" => TWAP.to_owned(),
            "native" => {
                let matches = found
                    .iter()
                    .filter(|(_, (_, m))| compatible(m, method, broker, model).is_ok())
                    .map(|(id, _)| id.clone())
                    .collect::<Vec<_>>();
                if matches.len() != 1 {
                    return Err(Error::invalid(format!(
                        "{method} 需要唯一的原生实现，请指定插件 ID"
                    )));
                }
                matches[0].clone()
            }
            id => id.to_owned(),
        };
        let (path, m) = found
            .remove(&id)
            .ok_or_else(|| Error::invalid(format!("{method}: 找不到原生插件 {id}")))?;
        Self::load(&path, m, method, config, broker, model)
            .map(|p| Some(Arc::new(p)))
            .map_err(|e| Error::invalid(format!("{id} ({}): {}", path.display(), e.message)))
    }
    fn load(
        path: &Path,
        m: Manifest,
        method: &str,
        config: &Value,
        broker: &str,
        model: &str,
    ) -> Result<Self> {
        compatible(&m, method, broker, model)?;
        Self::open(path, m, config, broker)
    }
    fn open(path: &Path, m: Manifest, config: &Value, broker: &str) -> Result<Self> {
        if broker == "sim"
            && config["volume_available"] == false
            && m.required.iter().any(|c| c == "volume")
        {
            return Err(Error::invalid("回放行情缺少 volume"));
        }
        let mut schema = read(&local(path, &m.schema)?)?;
        if m.id == BUILTIN {
            schema["additionalProperties"] = json!(false);
        }
        let params = params(config, &schema)?;
        if m.id == BUILTIN && broker == "sim" {
            let p: Value = serde_json::from_slice(&params)?;
            let key = if config["side"] == "sell" {
                "close_order_type"
            } else {
                "open_order_type"
            };
            if p[key] == "MARKET"
                || p["on_missing_book"] == "market"
                || p["chase_enabled"] == true && p["market_fallback_enabled"] == true
            {
                return Err(Error::invalid(format!("现金仿真只支持限价单，请检查 {key}、on_missing_book 和 market_fallback_enabled")));
            }
        }
        let file = local(
            path,
            &format!(
                "{}{}{}",
                std::env::consts::DLL_PREFIX,
                m.library,
                std::env::consts::DLL_SUFFIX
            ),
        )?
        .canonicalize()
        .map_err(|e| Error::invalid(format!("无法定位动态库 {}: {e}", m.library)))?;
        let mut api = Plugin {
            abi: ABI,
            size: std::mem::size_of::<Plugin>() as u32,
            ..Default::default()
        };
        let loader = |e: libloading::Error| Error::invalid(e.to_string());
        // Only explicitly selected, trusted libraries may execute code in this process.
        // PyO3 registers a Python type for wake notifications. Its code must
        // remain mapped through interpreter shutdown, even after the last leg.
        static PYTHON: std::sync::OnceLock<(PathBuf, Arc<Library>)> = std::sync::OnceLock::new();
        let open = || unsafe { Library::new(&file) }.map(Arc::new).map_err(loader);
        let library = if m.id == ADAPTER {
            if PYTHON.get().is_none() {
                let _ = PYTHON.set((file.clone(), open()?));
            }
            let (installed, lib) = PYTHON.get().unwrap();
            if installed != &file {
                return Err(Error::invalid("切换 Python 适配器需重启进程"));
            }
            lib.clone()
        } else {
            open()?
        };
        unsafe {
            let init = library
                .get::<Init>(m.entry.as_bytes())
                .map_err(loader)?
                .lift_option()
                .ok_or_else(|| Error::invalid("插件入口为空"))?;
            if init(&mut api) != 0
                || api.abi != ABI
                || api.size < std::mem::size_of::<Plugin>() as u32
                || api.create.is_none()
                || api.on_event.is_none()
                || api.stop.is_none()
                || api.destroy.is_none()
                || api.validate.is_none()
            {
                return Err(Error::invalid("ABI 或插件函数表不兼容"));
            }
            if api.id.len != m.id.len()
                || api.version.len != m.version.len()
                || api.id.data.is_null()
                || api.version.data.is_null()
                || api.id.read() != m.id.as_bytes()
                || api.version.read() != m.version.as_bytes()
            {
                return Err(Error::invalid("插件 ID 或版本与清单不一致"));
            }
            let mut error = [0; 512];
            if api.validate.unwrap()(Bytes::new(&params), error.as_mut_ptr(), error.len()) != 0 {
                return Err(Error::invalid(format!(
                    "插件参数组合不合法 {}",
                    text(&error)
                )));
            }
        }
        let exercise = unsafe {
            library
                .get::<AxileFeaturesV1>(b"axile_algorithm_features\0")
                .ok()
                .and_then(|f| *f)
                .map_or(0, |f| f(Bytes::new(&params)))
        };
        let exercise = match exercise {
            0 => false,
            1 => true,
            _ => return Err(Error::invalid("无效算法能力")),
        };
        let adapter = m.id == ADAPTER;
        let implementation = if adapter { "python" } else { "native" };
        let identity = json!({"id":m.id,"version":m.version,"abi":ABI,"implementation":implementation,"required":m.required,"optional":m.optional});
        Ok(Self {
            api,
            params,
            identity,
            adapter,
            exercise,
            volume: m.required.iter().any(|c| c == "volume"),
            market_trades: m.required.iter().any(|c| c == "market_trade"),
            _library: library,
        })
    }
}

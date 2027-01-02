//! Metadata-only discovery. Only the selected trusted binary is opened.
use super::abi::*;
use crate::runtime::{Error, Result};
use axile_storage::resident::{Binding, Decision, Mode};
use libloading::Library;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, RwLock},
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
    #[serde(skip)]
    path: PathBuf,
    #[serde(skip)]
    schema_doc: OnceLock<Result<Value>>,
    #[serde(skip)]
    doc: Value,
}
fn read(path: &Path) -> Result<Value> {
    let data = fs::read(path).map_err(|e| Error::invalid(format!("{}: {e}", path.display())))?;
    serde_json::from_slice(&data).map_err(|e| Error::invalid(format!("{}: {e}", path.display())))
}
type Catalog = BTreeMap<String, Manifest>;
fn discover() -> Result<Catalog> {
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
            let Some(m) = Manifest::read(&path)? else {
                continue;
            };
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
            if let Some(other) = found.insert(id.clone(), m) {
                return Err(Error::invalid(format!(
                    "重复插件 {id}: {} / {}",
                    other.path.display(),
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
impl Manifest {
    fn read(path: &Path) -> Result<Option<Self>> {
        let doc = read(path)?;
        if doc["enabled"] == false {
            return Ok(None);
        }
        let mut m = Self::deserialize(&doc)
            .map_err(|e| Error::invalid(format!("{}: {e}", path.display())))?;
        m.path = path.to_owned();
        m.doc = doc;
        Ok(Some(m))
    }

    fn schema(&self) -> Result<&Value> {
        self.schema_doc
            .get_or_init(|| read(&local(&self.path, &self.schema)?))
            .as_ref()
            .map_err(Clone::clone)
    }

    // method 只由调仓任务提供。常驻算法和独立策略按清单 ID 选择。
    fn compatible(
        &self,
        kind: &str,
        method: Option<&str>,
        broker: &str,
        model: &str,
    ) -> Result<()> {
        let task = method.is_some();
        let entry = match (task, self.language.as_str()) {
            (false, "python") => "create",
            _ => "axile_plugin_init",
        };
        if self.kind != kind
            || method.is_some_and(|v| v != self.method)
            || self.lifecycle != if task { "task" } else { "resident" }
            || self.entry != entry
            || !(self.abi_min..=self.abi_max).contains(&ABI)
            || (!self.brokers.is_empty() && !self.brokers.iter().any(|b| b == broker))
            || (!model.is_empty()
                && !self.models.is_empty()
                && !self.models.iter().any(|s| s == model))
        {
            return Err(Error::invalid(format!(
                "插件 {} 不兼容 {kind}/{broker}/{model}、入口或 ABI",
                self.id
            )));
        }
        for cap in &self.required {
            let supported = match cap.as_str() {
                "quote" | "limit" | "order" | "position" | "cancel" | "timer" | "trade"
                | "trace" | "depth" => true,
                "market" => broker != "sim",
                "market_trade" => task && broker != "sim",
                "replace" | "concurrent" | "quote_stream" | "volume" | "retain" | "memory" => task,
                "checkpoint" | "direct" => !task,
                "conditional" => !task && kind == "strategy",
                "target" => !task && kind == "algorithm",
                _ => false,
            };
            if !supported {
                return Err(Error::invalid(format!("{} 不支持插件能力 {cap}", self.id)));
            }
        }
        Ok(())
    }
}

// 目录预览只读取清单，普通算法保留原始扩展字段，常驻面板只公开展示字段。
fn list(resident: bool, filter: Option<(&str, &str)>) -> Result<Vec<Value>> {
    let mut docs = Vec::new();
    for m in discover()?.into_values() {
        if !(m.kind == "algorithm" || resident && m.kind == "strategy")
            || m.lifecycle != if resident { "resident" } else { "task" }
            || filter.is_some_and(|(b, model)| {
                m.compatible(&m.kind, (!resident).then_some(&m.method), b, model)
                    .is_err()
            })
        {
            continue;
        }
        let schema = m.schema()?.clone();
        let mut doc = if resident {
            json!({"id":m.id,"version":m.version,"kind":m.kind,"language":m.language,"required":m.required})
        } else {
            m.doc
        };
        doc["params_schema"] = schema;
        docs.push(doc);
    }
    Ok(docs)
}
pub fn catalog(filter: Option<(&str, &str)>) -> Result<Vec<Value>> {
    list(false, filter)
}
pub fn resident_catalog(broker: &str, model: &str) -> Result<Vec<Value>> {
    list(true, Some((broker, model)))
}

fn resident<'a>(
    catalog: &'a Catalog,
    b: &Binding,
    mode: Mode,
    broker: &str,
    model: &str,
) -> Result<(&'a Manifest, Value)> {
    let m = catalog
        .get(&b.plugin)
        .ok_or_else(|| Error::invalid(format!("未安装或已禁用常驻插件 {}", b.plugin)))?;
    let kind = if mode == Mode::Strategy {
        "strategy"
    } else {
        "algorithm"
    };
    m.compatible(kind, None, broker, model)?;
    Ok((m, params(Value::Object(b.params.clone()), m.schema()?)?))
}

pub fn validate_resident(decision: &Decision, broker: &str, model: &str) -> Result<()> {
    let catalog = discover()?;
    let mut seen = HashSet::new();
    for (_, b) in decision.bindings() {
        if seen.insert((&b.plugin, Value::Object(b.params.clone()))) {
            resident(&catalog, b, decision.mode, broker, model)?;
        }
    }
    Ok(())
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
fn params(mut data: Value, schema: &Value) -> Result<Value> {
    let properties = schema["properties"]
        .as_object()
        .ok_or_else(|| Error::invalid("插件参数缺少 properties"))?;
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
    Ok(data)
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
// 仅在一次调仓或一次账户配置内共享。每种参数单独初始化，不持有目录锁执行插件代码。
type PlanCell = Arc<OnceLock<Result<Arc<Plan>>>>;
#[derive(Default)]
pub struct Batch {
    catalog: OnceLock<Result<Catalog>>,
    adapter: OnceLock<Result<Manifest>>,
    plans: Mutex<HashMap<(Value, String, String), PlanCell>>,
}
impl Batch {
    fn catalog(&self) -> Result<&Catalog> {
        self.catalog
            .get_or_init(discover)
            .as_ref()
            .map_err(Clone::clone)
    }

    fn cached(
        &self,
        key: Value,
        broker: &str,
        model: &str,
        load: impl FnOnce() -> Result<Arc<Plan>>,
    ) -> Result<Arc<Plan>> {
        let cell = self
            .plans
            .lock()
            .unwrap()
            .entry((key, broker.into(), model.into()))
            .or_default()
            .clone();
        cell.get_or_init(load).clone()
    }

    pub fn resident(
        &self,
        b: &Binding,
        mode: Mode,
        broker: &str,
        model: &str,
    ) -> Result<Arc<Plan>> {
        let key = json!([mode, b.plugin, b.params]);
        self.cached(key, broker, model, || {
            let (m, values) = resident(self.catalog()?, b, mode, broker, model)?;
            if m.language != "python" {
                return Plan::open(m, values).map(Arc::new);
            }
            let source = local(&m.path, &m.library)?.canonicalize()?;
            if source.extension().is_none_or(|e| e != "py")
                || source.parent() != m.path.canonicalize()?.parent()
            {
                return Err(Error::invalid("Python 常驻插件必须是清单同目录的 .py 文件"));
            }
            let input = json!({
                "method":m.id, "params":values, "resident":{"source":source,"version":m.version}
            });
            let mut plan = self.python(input, broker, model)?;
            plan.identity = json!({
                "id":m.id, "version":m.version, "abi":ABI, "implementation":"python"
            });
            Ok(Arc::new(plan))
        })
    }

    pub fn execution(&self, config: &Value, broker: &str, model: &str) -> Result<Arc<Plan>> {
        self.cached(config.clone(), broker, model, || {
            if let Some(plan) = self.resolve(config, broker, model)? {
                return Ok(plan);
            }
            let input = json!({"method":config["method"],"params":config["params"]});
            self.python(input, broker, model).map(Arc::new)
        })
    }

    pub fn resolve(&self, config: &Value, broker: &str, model: &str) -> Result<Option<Arc<Plan>>> {
        let method = config["method"]
            .as_str()
            .ok_or_else(|| Error::invalid("缺少算法名称"))?;
        let builtin = match method {
            "SINGLE-MAKER" => Some(BUILTIN),
            "TWAP" => Some(TWAP),
            _ => None,
        };
        let implementation = match config.get("implementation") {
            None => builtin.unwrap_or("python"),
            Some(v) if v == "native" => builtin.unwrap_or("native"),
            Some(v) => v
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| Error::invalid("无效算法实现"))?,
        };
        if implementation == "python" {
            if builtin.is_some() {
                return Err(Error::invalid(format!(
                    "{method} 仅提供原生实现，请移除 implementation: python"
                )));
            }
            return Ok(None);
        }
        let found = self.catalog()?;
        let compatible = |m: &Manifest| m.compatible("algorithm", Some(method), broker, model);
        let m = if implementation == "native" {
            let mut options = found.values().filter(|m| compatible(m).is_ok());
            match (options.next(), options.next()) {
                (Some(m), None) => m,
                _ => {
                    return Err(Error::invalid(format!(
                        "{method} 需要唯一的原生实现，请指定插件 ID"
                    )))
                }
            }
        } else {
            let id = implementation;
            let m = found
                .get(id)
                .ok_or_else(|| Error::invalid(format!("{method}: 找不到原生插件 {id}")))?;
            compatible(m)?;
            m
        };
        Plan::task(m, config, broker)
            .map(|p| Some(Arc::new(p)))
            .map_err(|e| Error::invalid(format!("{} ({}): {}", m.id, m.path.display(), e.message)))
    }

    fn python(&self, mut input: Value, broker: &str, model: &str) -> Result<Plan> {
        let m = self
            .adapter
            .get_or_init(|| {
                let path = ADAPTER_PATH
                    .read()
                    .unwrap()
                    .as_ref()
                    .ok_or_else(|| Error::invalid("Python 算法适配器尚未安装"))?
                    .join("plugin.json");
                Manifest::read(&path)?
                    .filter(|m| m.id == ADAPTER)
                    .ok_or_else(|| Error::invalid("无效或停用的 Python 算法适配器"))
            })
            .as_ref()
            .map_err(Clone::clone)?;
        m.compatible("algorithm", Some("*"), broker, model)?;
        input["broker"] = json!(broker);
        input["model"] = json!(model);
        Plan::open(m, params(input, m.schema()?)?)
    }
}

impl Plan {
    fn task(m: &Manifest, config: &Value, broker: &str) -> Result<Self> {
        if broker == "sim"
            && config["volume_available"] == false
            && m.required.iter().any(|c| c == "volume")
        {
            return Err(Error::invalid("回放行情缺少 volume"));
        }
        let mut schema = m.schema()?.clone();
        if m.id == BUILTIN {
            schema["additionalProperties"] = json!(false);
        }
        let p = params(config["params"].clone(), &schema)?;
        if m.id == BUILTIN && broker == "sim" {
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
        Self::open(m, p)
    }
    fn open(m: &Manifest, values: Value) -> Result<Self> {
        let params = serde_json::to_vec(&values)?;
        let file = local(
            &m.path,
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

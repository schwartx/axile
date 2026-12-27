//! Discover installed plugins without importing a Python distribution.
//! Account data selects an id, never a filename or search directory.
use crate::runtime::{Error, Result};
use axile_broker_abi::{
    json_reply, AxBrokerApi, AxBrokerInit, AxCancelRequest, AxHost, AxIdentity, AxIdentityField,
    AxMark, AxMarketTrade, AxOrder, AxStr, AxTrade, AxWalletBalance, AxWalletPosition,
    AxWalletUpdate, AX_BROKER_ABI,
};
use libloading::Library;
use serde_json::{json, Value};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
};

#[path = "config.rs"]
mod config;
#[path = "local/config.rs"]
mod local;
pub use config::{
    account_fields, algorithm_context, ctp_market_config, profile_manifest, validate_config,
    validate_schedule,
};
pub use local::quote_source;

type Catalog = BTreeMap<String, Installation>;

// 同一个适配器可以提供多种交易接口。解析后始终把清单和对应的库一起传递。
pub struct Plugin {
    pub(crate) installation: &'static Installation,
    pub manifest: Cow<'static, Value>,
}

impl Plugin {
    pub fn descriptor(&self) -> &Value {
        &self.manifest["descriptor"]
    }

    pub fn reference_quotes(&self) -> bool {
        self.manifest["reference_quotes"] == true
    }

    pub fn adapter(&self) -> Option<&str> {
        self.installation.metadata["adapter"].as_str()
    }

    pub fn id(&self) -> &str {
        self.descriptor()["broker_type"].as_str().unwrap()
    }
}

// 清单与动态库归同一条安装记录。插件回调类型可能比账户活得久，进程退出前不卸载库。
pub(crate) struct Installation {
    library: PathBuf,
    metadata: Value,
    loaded: Mutex<Option<(Library, AxBrokerApi, bool)>>,
}

impl Installation {
    pub(crate) fn clock_advance(&self) -> axile_broker_abi::AxClockAdvanceV1 {
        let loaded = self.loaded.lock().unwrap();
        let (lib, _, _) = loaded.as_ref()?;
        unsafe {
            *lib.get::<axile_broker_abi::AxClockAdvanceV1>(b"axile_broker_clock_advance_v1\0")
                .ok()?
        }
    }

    pub(crate) fn trade_maker(&self) -> axile_broker_abi::AxTradeMakerV1 {
        let loaded = self.loaded.lock().unwrap();
        let (lib, _, _) = loaded.as_ref()?;
        // 已验证版本和布局的插件在进程内常驻。旧插件没有这个可选入口。
        unsafe {
            *lib.get::<axile_broker_abi::AxTradeMakerV1>(b"axile_broker_trade_maker_v1\0")
                .ok()?
        }
    }

    fn request(&self, name: &str, args: &Value) -> Result<Value> {
        let (api, linked) = self.load()?;
        crate::runtime::trace::Operation::check_broker(linked);
        let input = args.to_string();
        let (rc, reply) = json_reply(|call| unsafe {
            api.request.unwrap()(
                std::ptr::null_mut(),
                AxStr::borrow(name),
                AxStr::borrow(&input),
                call,
            )
        });
        let value: Value = serde_json::from_str(&reply)?;
        if rc == 0 {
            return Ok(value);
        }
        let message = value["message"].as_str().unwrap_or("读取交易接口配置失败");
        Err(if name == "manifest" {
            Error::unavailable(message)
        } else {
            Error::invalid(message)
        })
    }

    pub(crate) fn load(&self) -> Result<(AxBrokerApi, bool)> {
        let mut loaded = self.loaded.lock().unwrap();
        if let Some((_, api, linked)) = &*loaded {
            return Ok((*api, *linked));
        }
        let path = &self.library;
        let fail = |e: libloading::Error| {
            Error::unavailable(format!("无法加载交易接口 {}: {e}", path.display()))
        };
        #[cfg(windows)]
        let lib: Library = {
            use libloading::os::windows::{
                self, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
            };
            // The vendor DLLs are installed beside the plugin.
            unsafe {
                windows::Library::load_with_flags(
                    path,
                    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
                )
            }
            .map_err(fail)?
            .into()
        };
        #[cfg(unix)]
        let lib: Library = {
            use libloading::os::unix::{self, RTLD_LOCAL, RTLD_NOW};
            unsafe { unix::Library::open(Some(path), RTLD_NOW | RTLD_LOCAL) }
                .map_err(fail)?
                .into()
        };
        let init = unsafe {
            *lib.get::<AxBrokerInit>(b"axile_broker_init\0")
                .map_err(fail)?
        }
        .ok_or_else(|| Error::invalid("交易接口入口为空"))?;
        let api = unsafe {
            let p = init();
            if p.is_null()
                || (*p).abi_version != AX_BROKER_ABI
                || ((*p).struct_size as usize) < size_of::<AxBrokerApi>()
            {
                return Err(Error::invalid("交易接口 ABI 版本或函数表长度不匹配"));
            }
            if (*p).host_size as usize != size_of::<AxHost>()
                || (*p).mark_size as usize != size_of::<AxMark>()
                || (*p).market_trade_size as usize != size_of::<AxMarketTrade>()
                || (*p).wallet_update_size as usize != size_of::<AxWalletUpdate>()
                || (*p).wallet_balance_size as usize != size_of::<AxWalletBalance>()
                || (*p).wallet_position_size as usize != size_of::<AxWalletPosition>()
                || (*p).order_size as usize != size_of::<AxOrder>()
                || (*p).trade_size as usize != size_of::<AxTrade>()
                || (*p).cancel_size as usize != size_of::<AxCancelRequest>()
                || (*p).identity_size as usize != size_of::<AxIdentity>()
                || (*p).identity_field_size as usize != size_of::<AxIdentityField>()
            {
                return Err(Error::invalid("交易接口 ABI 结构体大小不匹配"));
            }
            *p
        };
        if api.create.is_none()
            || api.destroy.is_none()
            || api.request.is_none()
            || api.send_order.is_none()
            || api.send_cancel.is_none()
        {
            return Err(Error::invalid("交易接口函数表不完整"));
        }
        // Loading the trading ABI does not depend on optional diagnostic metadata.
        // Python adapters already call the host writer directly.
        let linked = self.metadata["adapter"] == "python"
            || unsafe { crate::runtime::trace::install(&lib).is_some() };
        *loaded = Some((lib, api, linked));
        Ok((api, linked))
    }
}

fn roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(paths) = env::var_os("AXILE_BROKER_PATH") {
        roots.extend(env::split_paths(&paths).filter(|p| p.is_absolute()));
    }
    if let Some(home) = env::home_dir() {
        roots.push(home.join(".axile/brokers"));
    }
    if let Some(prefix) = env::var_os("VIRTUAL_ENV") {
        roots.push(PathBuf::from(prefix).join("share/axile/brokers"));
    }
    if let Ok(exe) = env::current_exe() {
        // A venv may invoke the interpreter through an absolute symlink.
        // current_exe() resolves that link on Linux.
        let invoked = env::args_os()
            .next()
            .map(PathBuf::from)
            .filter(|p| p.is_absolute() && p.canonicalize().ok().as_ref() == Some(&exe));
        for path in invoked.iter().chain(std::iter::once(&exe)) {
            if let Some(prefix) = path.parent().and_then(Path::parent) {
                roots.push(prefix.join("share/axile/brokers"));
            }
        }
    }
    roots
}

fn validate_id(id: &str) -> Result<()> {
    if !id.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        || !id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
    {
        return Err(Error::invalid(format!("交易接口标识无效: {id}")));
    }
    Ok(())
}

fn validate_profile(id: &str, metadata: &mut Value) -> Result<()> {
    validate_id(id)?;
    if let Some(fields) = metadata["descriptor"]["account_form"]["fields"].as_array() {
        for field in fields {
            config::validate_field_definition(field)?;
        }
    }
    if !matches!(
        metadata["instrument_kind"].as_str(),
        Some("stock" | "integer_futures" | "futures" | "spot" | "linear")
    ) {
        return Err(Error::invalid(format!("交易接口 {id} 的合约类型无效")));
    }
    if metadata["descriptor"]["futures_close"] == true {
        metadata["descriptor"]["futures_close"] = crate::futures_close::capability();
    }
    match metadata.get("max_parallel_symbols") {
        None => metadata["max_parallel_symbols"] = json!(1),
        Some(Value::Null) => (),
        Some(n) if n.as_u64().is_some_and(|v| v > 0) => (),
        _ => return Err(Error::invalid(format!("交易接口 {id} 的并发标的数无效"))),
    }
    Ok(())
}

fn install(path: &Path, mut metadata: Value, plugins: &mut Catalog) -> Result<()> {
    let adapter = !metadata["adapter"].is_null();
    let id = if adapter {
        &metadata["adapter"]
    } else {
        &metadata["descriptor"]["broker_type"]
    }
    .as_str()
    .unwrap_or_default();
    let id = id.to_owned();
    if adapter {
        validate_id(&id)?;
    } else {
        validate_profile(&id, &mut metadata)?;
    }
    let library = path.join(format!(
        "{}axile_{id}{}",
        env::consts::DLL_PREFIX,
        env::consts::DLL_SUFFIX
    ));
    if plugins.contains_key(&id) {
        return Err(Error::invalid(format!("交易接口重复安装 {id}")));
    }
    plugins.insert(
        id,
        Installation {
            library,
            metadata,
            loaded: Mutex::default(),
        },
    );
    Ok(())
}

fn discover() -> Result<Catalog> {
    let mut plugins = BTreeMap::new();
    let mut seen = HashSet::new();
    for root in roots() {
        if !root.is_dir() || !seen.insert(root.canonicalize()?) {
            continue;
        }
        for entry in fs::read_dir(root)? {
            let path = entry?.path();
            let manifest = path.join("broker.json");
            if !manifest.is_file() {
                continue;
            }
            let bytes = fs::read(&manifest)?;
            let data = serde_json::from_slice(&bytes)
                .map_err(|e| Error::invalid(format!("无法读取 {}: {e}", manifest.display())))?;
            install(&path, data, &mut plugins)?;
        }
    }
    Ok(plugins)
}

fn catalog() -> Result<&'static Catalog> {
    static PLUGINS: LazyLock<Result<Catalog>> = LazyLock::new(discover);
    PLUGINS.as_ref().map_err(Clone::clone)
}

/// Match maps to the same trusted installation roots used to load adapters.
pub fn trace_directories() -> Vec<PathBuf> {
    catalog()
        .into_iter()
        .flat_map(|catalog| catalog.values())
        .filter_map(|item| item.library.parent().map(|parent| parent.join("trace")))
        .collect()
}

pub fn find(target: &str) -> Result<Option<Plugin>> {
    let plugins = catalog()?;
    if let Some(plugin) = plugins.get(target) {
        return Ok(plugin.metadata["adapter"].is_null().then_some(Plugin {
            installation: plugin,
            manifest: Cow::Borrowed(&plugin.metadata),
        }));
    }

    for adapter in plugins
        .values()
        .filter(|p| p.metadata["adapter"].is_string())
    {
        let mut metadata = adapter.request("manifest", &json!(target))?;
        if !metadata.is_null() {
            if metadata["descriptor"]["broker_type"] != target {
                return Err(Error::invalid("适配器返回的交易接口标识不匹配"));
            }
            validate_profile(target, &mut metadata)?;
            return Ok(Some(Plugin {
                installation: adapter,
                manifest: Cow::Owned(metadata),
            }));
        }
    }
    Ok(None)
}

pub fn resolve(target: &str) -> Result<Plugin> {
    find(target)?.ok_or_else(|| Error::invalid(format!("未安装交易接口 {target}")))
}

fn ctp_profile() -> Result<Value> {
    let mut info = serde_json::from_str(include_str!("ctp/broker.json"))?;
    validate_profile("ctp", &mut info)?;
    Ok(info)
}

// 独立组合没有账户实例，可以在安装柜台 SDK 前预览内置接口的品种限制。
pub fn product_controls(target: &str) -> Result<bool> {
    let info = match target {
        "" => return Ok(false),
        "ctp" => Cow::Owned(ctp_profile()?),
        _ => match find(target)? {
            Some(plugin) => plugin.manifest,
            None => return Ok(false),
        },
    };
    Ok(crate::instrument::is_domestic_future(
        info["instrument_kind"].as_str().unwrap(),
    ))
}

pub fn market_schedule(id: &str) -> Result<Option<&'static str>> {
    Ok(catalog()?.values().find_map(|p| {
        let market = &p.metadata["descriptor"]["market"];
        (market["id"] == id)
            .then(|| market["schedule"].as_str())
            .flatten()
    }))
}

pub(crate) fn form_fields(descriptor: &Value, include_secrets: bool) -> Vec<Value> {
    descriptor["account_form"]["fields"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|field| include_secrets || field["kind"] != "secret")
        .map(|field| field["name"].clone())
        .collect()
}

pub fn is_native(id: &str) -> Result<bool> {
    Ok(id == "ctp"
        || catalog()?
            .get(id)
            .is_some_and(|p| p.metadata["adapter"].is_null()))
}

fn native_manifest(id: &str) -> Result<Option<Value>> {
    let (mut info, installed) = match catalog()?.get(id) {
        Some(p) if p.metadata["adapter"].is_null() => (p.metadata.clone(), p.library.is_file()),
        None if id == "ctp" => (ctp_profile()?, false),
        _ => return Ok(None),
    };
    info["installed"] = json!(installed);
    Ok(Some(info))
}

fn check_market(items: &[Value], market: &Value) -> Result<()> {
    if let Some(id) = market["id"].as_str() {
        for item in items {
            let peer = &item["descriptor"]["market"];
            if peer["id"] == id && peer != market {
                return Err(Error::invalid(format!(
                    "市场 {id} 的名称或交易时段规则不一致"
                )));
            }
        }
    }
    Ok(())
}

pub fn manifests(include_adapters: bool) -> Result<Vec<Value>> {
    let plugins = catalog()?;
    let mut ids = plugins
        .keys()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    // 安装 SDK 前仍展示 CTP 表单，不进入核心加载路径。
    ids.insert("ctp".into());
    let mut items = Vec::new();
    for id in &ids {
        if let Some(info) = native_manifest(id)? {
            check_market(&items, &info["descriptor"]["market"])?;
            items.push(info);
        }
    }
    if include_adapters {
        for adapter in plugins
            .values()
            .filter(|p| p.metadata["adapter"].is_string())
        {
            let entries: Vec<Value> =
                serde_json::from_value(adapter.request("manifest", &Value::Null)?)?;
            for mut info in entries {
                let id = info["descriptor"]["broker_type"]
                    .as_str()
                    .ok_or_else(|| Error::invalid("适配器未提供交易接口标识"))?
                    .to_owned();
                if !ids.insert(id.clone()) {
                    return Err(Error::invalid(format!("交易接口重复安装 {id}")));
                }
                validate_profile(&id, &mut info)?;
                check_market(&items, &info["descriptor"]["market"])?;
                info["adapter"] = adapter.metadata["adapter"].clone();
                items.push(info);
            }
        }
    }
    Ok(items)
}

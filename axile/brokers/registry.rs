//! Discover installed plugins without importing a Python distribution.
//! Account data selects an id, never a filename or search directory.
use crate::runtime::{Error, Result};
use axile_broker_abi::AxBrokerApi;
use libloading::Library;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
};

type Init = unsafe extern "C" fn() -> *const AxBrokerApi;

// Linked and installed plugins expose exactly the same C entry point.
pub(crate) enum Entry {
    Library(PathBuf),
    #[cfg(feature = "python")]
    Linked(Init),
}

impl Entry {
    pub(crate) fn load(&self) -> Result<(Init, Option<Library>)> {
        match self {
            Self::Library(path) => {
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
                #[cfg(not(windows))]
                let lib = unsafe { Library::new(path) }.map_err(fail)?;
                let init = unsafe { *lib.get::<Init>(b"axile_broker_init\0").map_err(fail)? };
                Ok((init, Some(lib)))
            }
            #[cfg(feature = "python")]
            Self::Linked(init) => Ok((*init, None)),
        }
    }
}

struct Installation {
    library: PathBuf,
    metadata: Value,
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

fn install(
    path: &Path,
    metadata: Value,
    plugins: &mut BTreeMap<String, Installation>,
) -> Result<()> {
    let id = metadata["descriptor"]["broker_type"].as_str().unwrap_or("");
    if !id.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        || !id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
    {
        return Err(Error::invalid(format!(
            "交易接口标识无效 {}",
            path.display()
        )));
    }
    if !matches!(
        metadata["instrument_kind"].as_str(),
        Some("stock" | "integer_futures" | "futures" | "spot" | "linear")
    ) {
        return Err(Error::invalid(format!("交易接口 {id} 的合约类型无效")));
    }
    let library = path.join(format!(
        "{}axile_{id}{}",
        env::consts::DLL_PREFIX,
        env::consts::DLL_SUFFIX
    ));
    let id = id.to_owned();
    if plugins.contains_key(&id) {
        return Err(Error::invalid(format!("交易接口重复安装 {id}")));
    }
    plugins.insert(id, Installation { library, metadata });
    Ok(())
}

fn discover() -> Result<BTreeMap<String, Installation>> {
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
    // Expose the built-in account form even when the optional vendor SDK is absent.
    if !plugins.contains_key("ctp") {
        if let Some(home) = env::home_dir() {
            install(
                &home.join(".axile/brokers/ctp"),
                serde_json::from_str(include_str!("ctp/broker.json"))?,
                &mut plugins,
            )?;
        }
    }
    Ok(plugins)
}

/// Resolve one registered entry point before creating any account resources.
pub(crate) fn resolve(target: &str) -> Result<(Entry, Value)> {
    let (entry, mut info) = match discover()?.remove(target) {
        Some(plugin) => (Entry::Library(plugin.library), plugin.metadata),
        #[cfg(feature = "python")]
        None => crate::python_broker::registration(target)?,
        #[cfg(not(feature = "python"))]
        None => return Err(Error::invalid(format!("未安装交易接口 {target}"))),
    };
    let mut descriptor = info["descriptor"].take();
    if let (Some(market), Some(schedule)) = (
        descriptor["market"]["id"].as_str(),
        descriptor["market"]["schedule"].as_str(),
    ) {
        info["markets"][market] = json!(schedule);
    }
    info["public_fields"] = Value::Array(
        descriptor["account_form"]["fields"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|f| f["kind"] != "secret")
            .map(|f| f["name"].clone())
            .collect(),
    );
    for key in [
        "valuation",
        "units",
        "defaults",
        "currency",
        "cash_flow_sync",
        "connection_steps",
        "connection_validation",
    ] {
        info[key] = descriptor[key].take();
    }
    info.as_object_mut().unwrap().remove("descriptor");
    Ok((entry, info))
}

#[cfg(feature = "python")]
pub(crate) fn manifests() -> Result<String> {
    let items = discover()?
        .into_values()
        .map(|mut plugin| {
            plugin.metadata["installed"] = json!(plugin.library.is_file());
            plugin.metadata
        })
        .collect::<Vec<_>>();
    Ok(serde_json::to_string(&items).unwrap())
}

fn main() {
    #[cfg(feature = "runtime")]
    {
        build_presets();
        let proto = "axile/shared/protocol/account.proto";
        println!("cargo:rerun-if-changed={proto}");
        let mut compiler = protox::Compiler::new(["."]).unwrap();
        compiler.include_imports(true).open_file(proto).unwrap();
        let pool = compiler.descriptor_pool();
        let service = pool
            .get_service_by_name("axile.account.v1.AccountService")
            .unwrap();
        let option = pool
            .get_extension_by_name("axile.account.v1.runtime_access")
            .unwrap();
        let mut web = Vec::new();
        let mut access = String::from("match method {");
        for method in service.methods() {
            let value = method
                .options()
                .get_extension(&option)
                .as_enum_number()
                .unwrap();
            if value != 0 {
                web.push(method.name().to_owned());
                access.push_str(&format!("{:?} => {value},", method.name()));
            }
        }
        access.push_str("_ => 0 }");
        let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
        std::fs::write(out.join("web.rs"), format!("&{web:?}")).unwrap();
        std::fs::write(out.join("runtime_access.rs"), access).unwrap();
        let mut config = prost_build::Config::new();
        config.extern_path(".axile.quota.v1", "::axile_storage::quota");
        config.type_attribute(
            ".axile.account.v1.Income",
            "#[derive(serde::Serialize, serde::Deserialize)]",
        );
        config.type_attribute(
            ".axile.account.v1.Instrument",
            "#[derive(serde::Serialize,serde::Deserialize)]",
        );
        #[cfg(feature = "python")]
        {
            config.type_attribute(
                ".axile.account.v1.Instrument",
                r#"#[pyo3::pyclass(frozen, eq, from_py_object, module = "axile.shared._native")]"#,
            );
            for field in [
                "exchange",
                "symbol",
                "kind",
                "multiplier",
                "tick",
                "product",
                "underlying",
                "strike",
                "option_type",
            ] {
                config.field_attribute(
                    format!(".axile.account.v1.Instrument.{field}"),
                    "#[pyo3(get)]",
                );
            }
        }
        config.type_attribute(
            ".axile.account.v1.AccountList",
            "#[derive(serde::Deserialize)]",
        );
        config.type_attribute(
            ".axile.account.v1.ArchivedAccount",
            "#[derive(serde::Deserialize)]",
        );
        config.compile_fds(compiler.file_descriptor_set()).unwrap();
    }
    // macOS 扩展模块:Py* 符号由宿主 Python 在加载时解析。
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-cdylib-link-arg=-undefined");
        println!("cargo:rustc-cdylib-link-arg=dynamic_lookup");
    }
}

#[cfg(feature = "runtime")]
#[path = "axile/shared/trading/product_index.rs"]
mod product_index;

#[cfg(feature = "runtime")]
fn build_presets() {
    use std::{fs, path::PathBuf};
    const SOURCE: &str = "axile/shared/futures_close_presets.json";
    println!("cargo:rerun-if-changed={SOURCE}");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let mut data: serde_json::Value = serde_json::from_slice(&fs::read(SOURCE).unwrap()).unwrap();
    let mut index = [0u8; 26 + 26 * 26];
    let mut choices = Vec::new();
    for (name, exchange) in data["exchanges"].as_object().unwrap() {
        if exchange["can_choose"].as_bool().unwrap() {
            choices.push(name.as_str());
        }
        for (product, row) in exchange["products"].as_object().unwrap() {
            let slot = product_index::product_index(product).expect("invalid futures product");
            assert_eq!(index[slot], 0, "duplicate product {product}");
            index[slot] = match row[0].as_str() {
                Some("Y") => b'Y',
                Some("T") => b'T',
                _ => panic!("invalid close priority for {product}"),
            };
        }
    }
    fs::write(out.join("priorities.bin"), index).unwrap();
    fs::write(out.join("exchanges.txt"), choices.join(",")).unwrap();
    fs::write(out.join("version.txt"), data["version"].as_str().unwrap()).unwrap();
    fs::write(out.join("notice.txt"), data["notice"].as_str().unwrap()).unwrap();
    // 交易接口描述已包含说明，来源路径仅用于维护预设。
    let object = data.as_object_mut().unwrap();
    object.remove("notice");
    object.remove("source");
    let json = serde_json::to_vec(&data).unwrap();
    fs::write(
        out.join("presets.json.zst"),
        zstd::bulk::compress(&json, 19).unwrap(),
    )
    .unwrap();
    fs::write(out.join("presets.json"), json).unwrap();
}

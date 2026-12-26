fn main() {
    use sha2::{Digest, Sha256};
    let mut module = Sha256::new();
    for relative in [
        "account/execution/commands.rs",
        "account/broker/events.rs",
        "account/trace.rs",
        "account/trace_pool.rs",
        "account/execution/planning.rs",
        "account/execution/driver.rs",
        "account/quota/charge.rs",
        "account/execution/executor.rs",
        "shared/accounting/src/engine/mod.rs",
        "shared/accounting/src/decision.rs",
        "shared/accounting/src/control.rs",
        "shared/accounting/src/control/flow.rs",
        "shared/accounting/src/engine/flow.rs",
        "shared/accounting/src/engine/orders.rs",
        "shared/accounting/src/engine/progress.rs",
    ] {
        let source = format!("../axile/{relative}");
        println!("cargo:rerun-if-changed={source}");
        module.update(std::fs::read(source).unwrap());
    }
    let digest = module.finalize();
    println!(
        "cargo:rustc-env=TRACE_COMMANDS_BUILD={:032x}",
        u128::from_be_bytes(digest[..16].try_into().unwrap())
    );
    {
        build_presets();
        let proto = "../axile_protocol/account.proto";
        println!("cargo:rerun-if-changed={proto}");
        println!("cargo:rerun-if-changed=../axile_protocol/quota.proto");
        let mut compiler = protox::Compiler::new([".."]).unwrap();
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
        config.bytes([".axile.account.v1.RuntimeFrame.payload"]);
        config.extern_path(".axile.quota.v1", "::axile_storage::quota");
        config.type_attribute(
            ".axile.account.v1.Income",
            "#[derive(serde::Serialize, serde::Deserialize)]",
        );
        config.type_attribute(
            ".axile.account.v1.Instrument",
            "#[derive(serde::Serialize,serde::Deserialize)]",
        );
        config.type_attribute(
            ".axile.account.v1.AccountList",
            "#[derive(serde::Deserialize)]",
        );
        config.type_attribute(
            ".axile.account.v1.ArchivedAccount",
            "#[derive(serde::Deserialize)]",
        );
        for name in [
            "Corrections",
            "QuoteEdit",
            "AssetEdit",
            "FeeEdit",
            "CorrectionResult",
            "ReferenceQuote",
            "Rates",
            "RepairTrade",
            "SettlementDocument",
            "ConnectionCell",
            "ConnectionTable",
            "TableRow",
            "TableColumn",
            "ConnectionFact",
            "StepDetails",
            "ConnectionRun",
            "ConnectionIssue",
            "ConnectionStage",
            "Presentation",
            "Section",
            "PresentationField",
            "PresentationAction",
            "LastExecution",
            "Observation",
            "LiveOrder",
            "Position",
            "PositionFee",
            "AssetIndex",
            "AccountReturns",
            "DailyPnl",
            "SignalDailyPnl",
            "Performance",
            "PerformancePoint",
            "TargetSnapshot",
            "SymbolValues",
            "TargetSizing",
            "SizingRow",
            "ValueConversion",
            "ConversionReference",
            "Settlement",
        ] {
            let path = format!(".axile.account.v1.{name}");
            config.message_attribute(&path, "#[derive(serde::Serialize, serde::Deserialize)]");
            if matches!(name, "SymbolValues" | "ConnectionCell" | "TableRow") {
                config.message_attribute(&path, "#[serde(transparent)]");
            } else {
                config.message_attribute(&path, "#[serde(default)]");
            }
        }
        // 通知样例将账户资产写入脚本上下文。
        for name in ["AccountAssets", "CashBalance"] {
            config.message_attribute(name, "#[derive(serde::Serialize)]");
        }
        // 持仓观测只含摘要，账本订阅自行筛选扩展字段。
        config.field_attribute("Position.raw", "#[serde(skip_deserializing)]");
        config.enum_attribute(
            ".axile.account.v1.ConnectionCell.value",
            "#[derive(serde::Serialize, serde::Deserialize)] #[serde(untagged)]",
        );
        // 数值映射和柜台标识按键序编码。
        config.btree_map([
            "TargetSnapshot",
            "TargetSizing",
            "SymbolValues",
            ".axile.account.v1.LiveOrder.native_identity",
            ".axile.account.v1.AccountAssets.asset_indices",
        ]);
        config.compile_fds(compiler.file_descriptor_set()).unwrap();
    }
}

#[path = "../axile/shared/trading/product_index.rs"]
mod product_index;

fn build_presets() {
    use std::{fs, path::PathBuf};
    const SOURCE: &str = "../axile/shared/futures_close_presets.json";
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

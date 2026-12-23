fn main() {
    println!("cargo:rerun-if-changed=axile_broker.h");
    bindgen::Builder::default()
        .header("axile_broker.h")
        .allowlist_type("Ax.*")
        .allowlist_var("AX_BROKER_ABI|AX_WALLET_.*|AX_RAW_.*")
        .derive_default(true)
        .layout_tests(false)
        .generate()
        .expect("generate axile_broker.h bindings")
        .write_to_file(
            std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("abi.rs"),
        )
        .unwrap();
}

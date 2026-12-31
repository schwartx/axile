fn main() {
    const HEADER: &str = "../include/axile_plugin.h";
    println!("cargo:rerun-if-changed={HEADER}");
    bindgen::Builder::default()
        .header(HEADER)
        .allowlist_type("Axile.*")
        .allowlist_var("AXILE_ABI|AX_.*")
        .prepend_enum_name(false)
        .derive_default(true)
        .no_default("Axile(Request|Event)V1")
        .layout_tests(false)
        .generate()
        .expect("generate axile_plugin.h bindings")
        .write_to_file(
            std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("abi.rs"),
        )
        .unwrap();
}

//! A build id is computed from the explicit module inputs, in manifest order.
//! No directory traversal, source copies or map generation during development.
pub fn emit(root: &str, inputs: &str) {
    use sha2::{Digest, Sha256};
    println!("cargo:rerun-if-changed=trace-inputs.txt");
    let mut module = Sha256::new();
    for relative in inputs.lines() {
        module.update(relative.as_bytes());
        module.update([0]);
        let path = std::path::Path::new(root).join(relative);
        println!("cargo:rerun-if-changed={}", path.display());
        module.update(std::fs::read(path).expect("invalid trace-inputs.txt"));
    }
    let prefix = u128::from_be_bytes(module.finalize()[..16].try_into().unwrap());
    println!("cargo:rustc-env=AXILE_TRACE_BUILD={prefix:032x}");
}

pub fn gm_tick_size(symbol: &str) -> Option<f64> {
    let (code, exchange) = symbol.split_once('.')?;
    if !matches!(exchange, "SH" | "SZ") {
        return None;
    }
    let small = code.starts_with('5')
        || code.starts_with("12")
        || (exchange == "SZ" && (code.starts_with("158") || code.starts_with("159")));
    Some(if small { 0.001 } else { 0.01 })
}

//! 一次性连接验证宿主。凭据仅从父进程的标准输入读取。
fn main() -> std::io::Result<()> {
    axile_core::runtime::broker::run_validation_worker()
}

//! 执行命令只在当前工作线程内有效，发往柜台线程的授权回调直接持有已领取的凭据。
use crate::runtime::execution::executor::Executor;
use axile_accounting::engine::Command;
use std::{cell::RefCell, sync::Arc};

thread_local! {
    static COMMAND: RefCell<Option<(String, Arc<Executor>, Arc<Command>)>> = const { RefCell::new(None) };
}

pub(in crate::runtime) fn with_command<T>(
    instance: &str,
    engine: &Arc<Executor>,
    cmd: &Arc<Command>,
    call: impl FnOnce() -> T,
) -> T {
    let old = COMMAND.replace(Some((instance.to_owned(), engine.clone(), cmd.clone())));
    let result = call();
    COMMAND.set(old);
    result
}

pub(super) fn current_command(id: &str) -> Option<(Arc<Executor>, Arc<Command>)> {
    COMMAND.with_borrow(|scope| {
        scope
            .as_ref()
            .filter(|(session, _, _)| session == id)
            .map(|(_, engine, cmd)| (engine.clone(), cmd.clone()))
    })
}

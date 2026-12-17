"""`AbstractExecutor` 的 execution runtime 账户控制 facade."""

from __future__ import annotations

from axile.executor.abstract_executor.execution_runtime_host import _executor
from axile.executor.quota import Quota, scoped_session


class AbstractExecutorExecutionAccountControlFacadeMixin:
    """绑定执行和临时操作共享的账户账本。"""

    def get_control_session(self) -> Quota | None:
        """局部调用上下文优先于当前执行会话。"""
        executor = _executor(self)
        local = scoped_session(executor)
        if local is not None:
            return local
        runtime = executor.get_active_execution_runtime()
        if runtime is not None:
            return runtime.control_session
        return executor._runtime_bindings.control_session

    def set_control_session(self, guard: Quota | None) -> None:
        """绑定本次执行的额度会话。"""
        if guard is not None:
            guard.bind(_executor(self).account_orders)
            guard.set_termination_checkpoint(_executor(self).handle_termination_checkpoint)
        _executor(self)._update_runtime_binding("control_session", guard)

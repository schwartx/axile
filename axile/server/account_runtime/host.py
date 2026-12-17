"""主服务拥有每账户的进程、共享目录和只读投影。"""

from __future__ import annotations

import asyncio

from axile.server.account_runtime.supervisor import AccountProcess, AccountSupervisor
from axile.server.account_runtime.views import Views
from axile.server.connection_state import connection_config_key
from axile.server.execution.resident_connection import AccountConnectionUnavailable

_host: AccountHost | None = None


def get_host() -> AccountHost:
    """返回当前单进程服务的账户资源。"""
    global _host
    if _host is None:
        _host = AccountHost()
    return _host


def existing(account) -> AccountProcess:
    """读操作只复用当前配置对应的进程。SDK 就绪性由账户在调用前核验。"""
    process = get_host().supervisor.processes.get(account.id)
    key = connection_config_key(account.trade_channel, account.account_config)
    if not process or not process.alive() or process.binding.config_key != key:
        raise AccountConnectionUnavailable("账户尚未连接或会话未就绪，请先连接账户")
    return process


class AccountHost:
    """HTTP 和命令行共用同一套调度、恢复和资源回收。"""

    def __init__(self):
        self.views = Views()
        self.supervisor = AccountSupervisor(self.views.watch, self.views.share)

    async def __aenter__(self):
        """加载共享目录，启动独立于 UI 的预警处理。"""
        global _host
        from axile.server.execution.catalog_preheat import arm_catalog_preheat
        from axile.server.execution.live import live_hub
        from axile.server.instrument_catalog import restore_signal_specs
        from axile.server.native_store import native_call
        from axile.server.quota_stream import monitor

        if _host is not None and _host is not self:
            raise RuntimeError("账户服务已启动")
        _host = self
        live_hub.bind_loop(asyncio.get_running_loop())
        await native_call(restore_signal_specs, self.views.catalog)
        arm_catalog_preheat()
        monitor.start()
        return self

    async def __aexit__(self, *exc):
        """停止派发，回收所有账户及额度，再关闭共享目录。"""
        global _host
        from axile.server.execution.dispatcher import shutdown_dispatchers
        from axile.server.quota_stream import monitor

        await shutdown_dispatchers()
        await self.supervisor.shutdown()
        await monitor.close()
        await asyncio.to_thread(self.views.catalog.close)
        _host = None

    async def wait(self, account_id, execution_id):
        """使用持久化身份观察终态，不依赖 Watch。"""
        from axile.server.execution.dispatcher import wait_for_execution

        return await wait_for_execution(account_id, execution_id)

    async def clear_positions(self, account_id, algorithm=None):
        """停止自动调仓，清仓沿用原准入和补发规则。"""
        from axile.server.core.scheduler import scheduler
        from axile.server.execution import lifecycle
        from axile.server.execution.scheduler import delete_job
        from axile.server.repositories import stop_account_for_clear_positions

        account = await stop_account_for_clear_positions(account_id)
        if handle := self.supervisor.processes.get(account_id):
            self.views.configure(handle, account.is_started, "")
        delete_job(scheduler, account_id)
        return await lifecycle.enqueue_empty_positions(account_id, algorithm=algorithm)

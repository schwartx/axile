"""主服务拥有每账户的进程、共享目录和只读投影。"""

from __future__ import annotations

import asyncio

from loguru import logger

from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import AccountProcess, AccountSupervisor
from axile.server.account_runtime.views import Views
from axile.server.connection_state import connection_config_key
from axile.server.execution import intents
from axile.server.execution.resident_connection import AccountConnectionUnavailable
from axile.server.native_store import native_operation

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
        self._waking = {}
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
        self._background = asyncio.create_task(self._maintain())
        return self

    async def __aexit__(self, *exc):
        """停止唤醒，回收所有账户及额度，再关闭共享目录。"""
        global _host
        from axile.server.quota_stream import monitor

        self._background.cancel()
        await asyncio.gather(self._background, return_exceptions=True)
        await asyncio.gather(*self._waking.values(), return_exceptions=True)
        await self.supervisor.shutdown()
        await monitor.close()
        await asyncio.to_thread(self.views.catalog.close)
        _host = None

    def wake(self, account_id):
        """提交只负责唤醒。调用失败不更改已提交的意图。"""
        if account_id not in self._waking:
            self._waking[account_id] = asyncio.create_task(self._wake(account_id))

    async def _wake(self, account_id):
        from axile.server.db.models import now_str
        from axile.server.repositories import get_account_snapshot

        try:
            handle = await self.supervisor.get(account_id)
            account = await get_account_snapshot(account_id)
            self.views.configure(handle, account.is_started, now_str())
            await handle.stub.Wake(pb.Empty(), timeout=2)
        except Exception:
            logger.exception("账户暂未唤醒，保留已提交意图 account_id={}", account_id)

        finally:
            self._waking.pop(account_id, None)

    async def _maintain(self):
        """补拉缺失的账户进程和未发送通知，不依赖 Watch 或执行回包。"""
        from axile.server.execution import notification_outbox
        from axile.server.execution.live import live_hub

        while True:
            await asyncio.sleep(2)
            if notification_outbox.recovering:
                continue
            try:
                active = {row.account_id for row in await intents.active_intents()}
                for key in active:
                    process = self.supervisor.processes.get(key)
                    if not process or not process.alive():
                        self.wake(key)
                for key in await native_operation("notifications_pending", {}):
                    notification_outbox.wake_notifications(key)
                for frame in live_hub.snapshot():
                    if frame["account_id"] not in active:
                        await intents.sync_account_live(frame["account_id"])
            except Exception:
                logger.exception("账户和通知恢复检查失败，稍后重试")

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

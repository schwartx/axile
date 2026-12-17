"""独立运行入口。现有 HTTP 服务和旧调度器不会自动切换。"""

from __future__ import annotations

import asyncio

import grpc
from loguru import logger

from axile.domain.execution import ExecutionKind, ExecutionTaskStatus
from axile.executor.algorithms.utils.clock import clock_async_sleep
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.execution import ACTIVE, persisted
from axile.server.account_runtime.supervisor import AccountSupervisor
from axile.server.account_runtime.views import Views
from axile.server.core.scheduler import scheduler
from axile.server.db.models import now_str
from axile.server.execution import intents, lifecycle, supplements
from axile.server.execution.catalog_preheat import preheat_window
from axile.server.execution.live import live_hub
from axile.server.execution.records import append_error_execute_record
from axile.server.execution.scheduler import delete_job
from axile.server.instrument_catalog import restore_signal_specs
from axile.server.native_store import native_call
from axile.server.repositories import get_account_snapshot, stop_account_for_clear_positions


class AccountHost:
    """在独立数据库上复用现有准入、排队、清仓、补发和执行终态。"""

    def __init__(self):
        self.views = Views()
        self.supervisor = AccountSupervisor(self.views.watch, self.views.share)
        self._dispatchers = {}
        self._pending = set()
        self._scheduled = False

    async def __aenter__(self):
        """安装当前独立服务范围内的意图路由。"""
        live_hub.bind_loop(asyncio.get_running_loop())
        await native_call(restore_signal_specs, self.views.catalog)
        self.preheat()
        self._monitor = asyncio.create_task(self.views.run())
        self._binding = intents.intent_dispatch.set(self._submitted)
        return self

    async def __aexit__(self, *exc):
        """停止调度并归还业务资源。"""
        if self._scheduled:
            scheduler.shutdown(wait=False)
        intents.intent_dispatch.reset(self._binding)
        tasks = [*self._dispatchers.values(), self._monitor]
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        await self.supervisor.shutdown()
        self.views.catalog.close()

    async def serve(self):
        """以独立主进程恢复所有账户和排程，直至收到进程退出信号。"""
        from axile.server.account_runtime.schedule import start

        await start(self)
        self._scheduled = True
        await asyncio.Event().wait()

    def preheat(self):
        """注册当前有效的盘前窗口，来源登录后由共享目录补齐。"""
        if window := preheat_window():
            self.views.catalog.arm_refresh(*window)

    async def clear_positions(self, account_id, algorithm=None):
        """与原有清仓入口一致，停止自动调仓并取消补发。"""
        account = await stop_account_for_clear_positions(account_id)
        if handle := self.supervisor.processes.get(account_id):
            self.views.configure(handle, account.is_started, "")
        delete_job(scheduler, account_id)
        return await lifecycle.enqueue_empty_positions(account_id, algorithm=algorithm)

    async def recover(self):
        """只认领持久化队列。旧运行槽交给拿到账户独占锁的新实例核清。"""
        active = await intents.list_intents_by_status(*ACTIVE)
        interrupted = await intents.list_interrupted_intents_without_record()
        for account_id in {row.account_id for row in active + interrupted}:
            await self.supervisor.get(account_id)
            self._wake(account_id)
        await supplements.recover_supplements()

    def _submitted(self, result):
        self._wake(result.account_id)

    def _wake(self, account_id):
        self._pending.add(account_id)
        if account_id not in self._dispatchers:
            self._dispatchers[account_id] = asyncio.create_task(self._drain(account_id))

    async def _drain(self, account_id):
        try:
            while True:
                self._pending.discard(account_id)
                running, queued = await intents.load_active_intents(account_id)
                if running:
                    await self.wait(account_id, running.execution_id)
                elif queued:
                    await self._dispatch(queued)
                elif account_id not in self._pending:
                    live_hub.clear_live_account(account_id)
                    return
        except Exception:
            logger.exception("账户派发中断，保留 SQLite 意图 account_id={}", account_id)
        finally:
            del self._dispatchers[account_id]

    async def _dispatch(self, intent):
        account_id = intent.account_id
        handle = await self.supervisor.get(account_id)
        account = await get_account_snapshot(account_id)
        self.views.configure(handle, account.is_started, now_str())
        request = pb.Execution(execution_id=intent.execution_id)
        try:
            await handle.stub.Connect(pb.ConnectRequest())
        except grpc.aio.AioRpcError as exc:
            await append_error_execute_record(
                account_id=account_id,
                msg=exc.details(),
                execution_id=intent.execution_id,
            )
            return
        rpc = handle.stub.ClearPositions if intent.kind == ExecutionKind.CLEAR_POSITIONS else handle.stub.Execute
        try:
            await rpc(request, timeout=5)
        except grpc.aio.AioRpcError as exc:
            if exc.code() in (grpc.StatusCode.INVALID_ARGUMENT, grpc.StatusCode.FAILED_PRECONDITION):
                await append_error_execute_record(
                    account_id=account_id,
                    msg=exc.details(),
                    execution_id=intent.execution_id,
                )
                return
            # 受理回包可能丢失，只能观察原执行。仍排队且对端确认未持有时才重新派发。
        result = await self._observe(handle, intent.execution_id)
        if result.status == ExecutionTaskStatus.QUEUED:
            await clock_async_sleep(0.4)

    async def _observe(self, handle, execution_id):
        account_id = handle.binding.account_id
        request = pb.Execution(execution_id=execution_id)
        while handle.alive():
            try:
                return await handle.stub.WaitExecution(request, timeout=5)
            except grpc.aio.AioRpcError:
                result = await persisted(account_id, execution_id)
                if result.status not in ACTIVE:
                    return result
                await clock_async_sleep(0.2)
        await asyncio.shield(handle.stopped)
        result = await persisted(account_id, execution_id)
        if result.status in ACTIVE:
            await self.supervisor.get(account_id)
            if result.status == ExecutionTaskStatus.QUEUED and handle.process.returncode == 124:
                await append_error_execute_record(
                    account_id=account_id,
                    execution_id=execution_id,
                    msg="组合函数超时，账户进程已退出",
                )
        return await persisted(account_id, execution_id)

    async def wait(self, account_id, execution_id):
        """任意时刻可凭 ID 重新观察，不依赖 Watch，断线时主动查已提交结果。"""
        result = await persisted(account_id, execution_id)
        while result.status in ACTIVE:
            handle = await self.supervisor.get(account_id)
            result = await self._observe(handle, execution_id)
            if result.status in ACTIVE:
                await clock_async_sleep(0.2)
        return result

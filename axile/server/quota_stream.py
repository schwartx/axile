"""账户流控共享缓存与 SSE 广播；运行增量始终由实例快照整体替换。"""

from __future__ import annotations

import asyncio
import contextlib
from collections.abc import AsyncIterator
from typing import Any

import grpc
from loguru import logger

from axile.executor.algorithms.utils.clock import clock_now_iso, clock_now_ms
from axile.server._native import _core
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime import providers
from axile.server.core.db import database_path
from axile.server.execution.notification_outbox import wake_notifications
from axile.server.native_store import native_call, native_operation


async def recover_sessions() -> None:
    """启动时把上个服务进程未提交的会话标记为不完整。"""
    await native_operation("control_monitor_recover", {"now_ms": clock_now_ms()})


class AccountControlMonitor:
    """服务进程单一采样任务；订阅者只读取缓存，不触发柜台访问。"""

    def __init__(self) -> None:
        self.version = 0
        self.changed = asyncio.Event()
        self.snapshot: bytes = b""
        self.subscribers: set[asyncio.Queue[tuple[int, str, bytes]]] = set()
        self.task: asyncio.Task[None] | None = None
        self._local_tasks: dict[int, asyncio.Task[Any]] = {}
        self._monitor = _core.QuotaMonitor()
        self._refresh_lock = asyncio.Lock()

    def start(self) -> None:
        """启动进程唯一采样任务。"""
        if self.task is None or self.task.done():
            self.task = asyncio.create_task(self._run())

    async def close(self) -> None:
        """停止采样，不影响交易运行时。"""
        if self.task is not None:
            self.task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await self.task
            self.task = None

    async def _run(self) -> None:
        while True:
            self.changed.clear()
            try:
                await self.refresh()
            except Exception:
                logger.exception("账户流控监控采样失败，交易执行不受影响")
            await self.changed.wait()

    @contextlib.asynccontextmanager
    async def subscribe(self) -> AsyncIterator[asyncio.Queue[tuple[int, str, bytes]]]:
        """注册有界订阅，在取得首帧之前开始接收变化。"""
        queue: asyncio.Queue[tuple[int, str, bytes]] = asyncio.Queue(maxsize=16)
        self.subscribers.add(queue)
        try:
            yield queue
        finally:
            self.subscribers.discard(queue)

    def _publish(self, update: bytes) -> None:
        for queue in self.subscribers:
            if queue.full():
                while not queue.empty():
                    queue.get_nowait()
                queue.put_nowait((self.version, "snapshot", self.snapshot))
            else:
                queue.put_nowait((self.version, "update", update))

    async def refresh(self, *, requested: bool = False, account_id: int | None = None) -> bytes | None:
        """串行发布 Rust 生成的完整帧与增量，单账户查询使用同次采样。"""
        async with self._refresh_lock:
            return await self._refresh(requested=requested, account_id=account_id)

    async def _refresh(self, *, requested: bool, account_id: int | None) -> bytes | None:
        from axile.server.account_runtime.supervisor import get_supervisor

        display = requested or account_id is not None or bool(self.subscribers)
        processes = get_supervisor().processes
        account_ids = processes.keys() | set(providers.account_ids())
        sources = await asyncio.gather(*(self._read_source(key, display, processes.get(key)) for key in account_ids))
        error, pending, version, snapshot, update, account = await native_call(
            self._monitor.refresh,
            database_path(),
            dict(zip(account_ids, sources, strict=True)),
            clock_now_ms(),
            clock_now_iso(),
            display,
            {key: process.mirror for key, process in processes.items() if process.alive()},
            account_id,
        )
        if error:
            logger.error("运行中额度预警入队失败，等待下次采样: {}", error)
        for key in pending:
            wake_notifications(key)
        if snapshot is not None:
            self.version, self.snapshot = version, snapshot
            if update is not None:
                self._publish(update)
        return account

    async def _read_source(self, account_id: int, display: bool, process) -> list[tuple[Any, int, bool]]:
        sources = []
        if process and process.alive():
            try:
                sample = await process.stub.GetQuota(pb.QuotaRequest(display=display), timeout=0.5)
            except grpc.aio.AioRpcError:
                pass  # 缺样由监控器按陈旧数据处理，不能冒充零用量。
            else:
                data = sample.control_json if sample.control_json else None
                sources.append((data, sample.sampled_at_ms, not process.alive()))
        if account_id in providers.account_ids():
            task = self._local_tasks.get(account_id)
            if task is None:
                task = asyncio.create_task(asyncio.to_thread(providers.snapshot, account_id, display=display))
                self._local_tasks[account_id] = task
            try:
                frame = await asyncio.wait_for(asyncio.shield(task), timeout=0.2)
            except Exception:
                if task.done():
                    self._local_tasks.pop(account_id, None)
            else:
                self._local_tasks.pop(account_id, None)
                sources.insert(0, (frame, clock_now_ms(), False))
        return sources


monitor = AccountControlMonitor()

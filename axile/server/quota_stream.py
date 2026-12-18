"""账户流控共享缓存与 SSE 广播；运行增量始终由实例快照整体替换。"""

from __future__ import annotations

import asyncio
import contextlib
import json
from collections.abc import AsyncIterator
from typing import Any
from uuid import uuid4

import grpc
from loguru import logger

from axile.executor.algorithms.utils.clock import clock_now_iso, clock_now_ms
from axile.server._native import _core, _trading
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
        self.stream_id = uuid4().hex
        self.version = 0
        self._published_at_ms: int | None = None
        self.frames: dict[int, dict[str, Any]] = {}
        self.subscribers: set[asyncio.Queue[dict[str, Any]]] = set()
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
            try:
                await self.refresh()
            except Exception:
                logger.exception("账户流控监控采样失败，交易执行不受影响")
            await asyncio.sleep(1)

    def envelope(self, data: list[dict[str, Any]], *, kind: str = "snapshot") -> dict[str, Any]:
        """用流会话与版本标识一帧。"""
        return {"stream_id": self.stream_id, "version": self.version, "kind": kind, "data": data}

    def snapshot(self) -> dict[str, Any]:
        """返回最近一次完整采样及其版本，不为订阅者单独触发采样。"""
        stale = self._published_at_ms is None or clock_now_ms() - self._published_at_ms > 5000
        data = [{**frame, "stale": True} if stale else frame for frame in self.frames.values()]
        return self.envelope(data)

    @contextlib.asynccontextmanager
    async def subscribe(self) -> AsyncIterator[asyncio.Queue[dict[str, Any]]]:
        """注册有界订阅，在取得首帧之前开始接收变化。"""
        queue: asyncio.Queue[dict[str, Any]] = asyncio.Queue(maxsize=16)
        self.subscribers.add(queue)
        try:
            yield queue
        finally:
            self.subscribers.discard(queue)

    def _publish(self, changed: list[dict[str, Any]], removed: list[int]) -> None:
        self.version += 1
        self._published_at_ms = clock_now_ms()
        frame = self.envelope(changed, kind="update")
        frame["removed"] = removed
        frame["freshness"] = [
            {"account_id": f["account_id"], "sampled_at_ms": f["sampled_at_ms"], "stale": f["stale"]}
            for f in self.frames.values()
        ]
        recovery = None
        for queue in self.subscribers:
            if queue.full():
                while not queue.empty():
                    queue.get_nowait()
                if recovery is None:
                    recovery = self.snapshot()
                queue.put_nowait(recovery)
            else:
                queue.put_nowait(frame)

    async def refresh(self, *, requested: bool = False) -> None:
        """串行发布采样，防止重连和后台刷新竞争。"""
        async with self._refresh_lock:
            await self._refresh(requested=requested)

    async def _refresh(self, *, requested: bool = False) -> None:
        display = requested or bool(self.subscribers)
        from axile.server.account_runtime.supervisor import get_supervisor

        processes = get_supervisor().processes
        account_ids = processes.keys() | set(providers.account_ids())
        sources = await asyncio.gather(*(self._read_source(key, display, processes.get(key)) for key in account_ids))
        sessions = {
            str(account_id): process.mirror.active_sessions()
            for account_id, process in get_supervisor().processes.items()
        }
        receipt = await native_call(
            self._monitor.refresh,
            database_path(),
            dict(zip(account_ids, sources, strict=True)),
            clock_now_ms(),
            clock_now_iso(),
            _trading.AccountLedger.control_history,
            display,
            sessions,
        )
        if receipt["warning_error"]:
            logger.error("运行中额度预警入队失败，等待下次采样: {}", receipt["warning_error"])
        for account_id in receipt["pending_accounts"]:
            wake_notifications(account_id)
        if not display:
            return
        frames = {frame["account_id"]: frame for frame in receipt["frames"]}
        changed = [frames[key] for key in receipt["changed"]]
        removed = [key for key in self.frames if key not in frames]
        self.frames = frames
        self._publish(changed, removed)

    async def _read_source(self, account_id: int, display: bool, process) -> list[tuple[Any, int, bool]]:
        sources = []
        if process and process.alive():
            try:
                sample = await process.stub.GetQuota(pb.Empty(), timeout=0.5)
            except grpc.aio.AioRpcError:
                pass  # 缺样由监控器按陈旧数据处理，不能冒充零用量。
            else:
                data = json.loads(sample.control_json) if sample.control_json else None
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

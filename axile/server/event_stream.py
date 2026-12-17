"""将独立业务订阅汇入有界 SSE 连接，各域分别恢复快照与错误。"""

from __future__ import annotations

import asyncio
import json
from collections.abc import AsyncGenerator, Callable
from contextlib import aclosing
from dataclasses import dataclass
from typing import Literal, cast
from uuid import uuid4

import anyio
from fastapi import Request
from fastapi.responses import StreamingResponse
from loguru import logger

from axile.server.connection_events import connection_frames, connection_hub
from axile.server.execution.live import live_hub
from axile.server.execution.worker_backend.monitor import equity_samples, set_equity_accounts
from axile.server.orders_live import orders_frames, orders_hub
from axile.server.quota_stream import monitor

Topic = Literal["execution", "control", "connection", "orders", "time_check", "equity"]
_QUEUE_SIZE = 32
_CONTROL_TIMEOUT_SECONDS = 5.0


@dataclass(frozen=True)
class StreamEvent:
    """携带业务命名空间的 SSE 帧。"""

    name: str
    data: object


async def execution_events() -> AsyncGenerator[StreamEvent, None]:
    """先注册订阅再读取原子快照，跳过快照水位之前的延迟广播。"""
    async with live_hub.subscribe() as queue:
        snapshot = live_hub.snapshot_envelope()
        version = cast("int", snapshot["version"])
        yield StreamEvent("execution.snapshot", snapshot)
        while True:
            frame = await queue.get()
            incoming = cast("int", frame["version"])
            if incoming <= version:
                continue
            version = incoming
            yield StreamEvent(f"execution.{frame['type']}", frame)


async def control_events() -> AsyncGenerator[StreamEvent, None]:
    """复用共享采样；采样超时只影响流控域，恢复时重新发送全量。"""
    async with monitor.subscribe() as queue:
        monitor.start()
        version = -1
        recovering = True
        if monitor.version > 0:
            snapshot = monitor.snapshot()
            version = snapshot["version"]
            recovering = False
            yield StreamEvent("control.snapshot", snapshot)
        while True:
            try:
                frame = await asyncio.wait_for(queue.get(), timeout=_CONTROL_TIMEOUT_SECONDS)
            except TimeoutError:
                recovering = True
                yield StreamEvent("control.error", {"message": "账户流控监控连续 5 秒未完成采样"})
                continue
            if recovering:
                frame = monitor.snapshot()
                recovering = False
            if frame["version"] <= version:
                continue
            version = frame["version"]
            yield StreamEvent(f"control.{frame['kind']}", frame)


async def connection_events() -> AsyncGenerator[StreamEvent, None]:
    """订阅时读取全量，其后只响应生命周期、历史证据与监控过期通知。"""
    async with connection_hub.subscribe() as queue:
        version = connection_hub.version
        yield StreamEvent(
            "connection.snapshot",
            {
                "stream_id": connection_hub.stream_id,
                "version": version,
                "kind": "snapshot",
                "data": await connection_frames(),
            },
        )
        while True:
            incoming, ids = await queue.get()
            if incoming <= version:
                continue
            frames = await connection_frames(ids)
            version = incoming
            present = {frame["account_id"] for frame in frames}
            kind = "snapshot" if ids is None else "update"
            yield StreamEvent(
                f"connection.{kind}",
                {
                    "stream_id": connection_hub.stream_id,
                    "version": version,
                    "kind": kind,
                    "data": frames,
                    "removed": sorted(ids - present) if ids is not None else [],
                },
            )


async def orders_events() -> AsyncGenerator[StreamEvent, None]:
    """读取共享委托镜像；采样和渠道核对均不由浏览器订阅触发。"""
    async with orders_hub.subscribe() as queue:
        version = orders_hub.version
        yield StreamEvent(
            "orders.snapshot",
            {"stream_id": orders_hub.stream_id, "version": version, "kind": "snapshot", "data": await orders_frames()},
        )
        while True:
            incoming, ids = await queue.get()
            if incoming <= version:
                continue
            frames = await orders_frames(ids)
            version = incoming
            kind = "snapshot" if ids is None else "update"
            yield StreamEvent(
                f"orders.{kind}",
                {
                    "stream_id": orders_hub.stream_id,
                    "version": version,
                    "kind": kind,
                    "data": frames,
                    "removed": sorted(ids - {frame["account_id"] for frame in frames}) if ids is not None else [],
                },
            )


async def time_check_events() -> AsyncGenerator[StreamEvent, None]:
    """时间检查仅推送状态，订阅不触发检查。"""
    from axile.server.time_check.service import service

    first = True
    async with aclosing(service.frames()) as frames:
        async for frame in frames:
            yield StreamEvent("time_check.snapshot" if first else "time_check.update", frame)
            first = False


_equity_subscriptions: dict[str, tuple[int, set[int]]] = {}


def _sync_equity_accounts() -> None:
    set_equity_accounts({key for _, ids in _equity_subscriptions.values() for key in ids})


def subscribe_equity(stream_id: str, version: int, account_ids: set[int]) -> None:
    """只接受当前连接较新的选择，防止开关快速切换时旧请求覆盖新请求。"""
    current = _equity_subscriptions.get(stream_id)
    if current is not None and version > current[0]:
        _equity_subscriptions[stream_id] = version, account_ids
        _sync_equity_accounts()


async def equity_events() -> AsyncGenerator[StreamEvent, None]:
    """按页面选择推送估值，切换账户无需重连执行与委托流。"""
    stream_id = uuid4().hex
    _equity_subscriptions[stream_id] = 0, set()
    try:
        yield StreamEvent("equity.ready", stream_id)
        while True:
            await asyncio.sleep(1)
            version, ids = _equity_subscriptions[stream_id]
            if ids:
                yield StreamEvent("equity.update", {"version": version, "data": equity_samples(ids)})
    finally:
        del _equity_subscriptions[stream_id]
        _sync_equity_accounts()


async def _forward(
    topic: Topic,
    source: Callable[[], AsyncGenerator[StreamEvent, None]],
    queue: asyncio.Queue[StreamEvent | Topic],
) -> None:
    """连接级转发允许背压；源队列负责全量恢复，故障按域重试。"""
    while True:
        try:
            async with aclosing(source()) as events:
                async for event in events:
                    # 估值只展示最新一帧，积压时给执行和委托事件让路。
                    if event.name == "equity.update" and not queue.empty():
                        continue
                    await queue.put(event)
        except Exception as exc:
            logger.exception("{} 实时订阅失败", topic)
            await queue.put(StreamEvent(f"{topic}.error", {"message": str(exc)}))
        await asyncio.sleep(1)


_streams: dict[str, asyncio.Queue[StreamEvent | Topic]] = {}


def resubscribe(stream_id: str, topic: Topic) -> bool:
    """在当前连接的发送队列内安排单域重订阅，保持快照与后续增量有序。"""
    queue = _streams.get(stream_id)
    if queue is None or queue.full():
        return False
    queue.put_nowait(topic)
    return True


async def merge_events(
    topics: tuple[Topic, ...] = ("execution", "control", "connection", "orders", "time_check", "equity"),
    *,
    heartbeat_seconds: float = 15.0,
) -> AsyncGenerator[StreamEvent | None, None]:
    """并行转发各域；空闲返回心跳，退出时回收所有连接专属任务及订阅。"""
    sources = {
        "execution": execution_events,
        "control": control_events,
        "connection": connection_events,
        "orders": orders_events,
        "time_check": time_check_events,
        "equity": equity_events,
    }
    stream_id = uuid4().hex
    queue: asyncio.Queue[StreamEvent | Topic] = asyncio.Queue(maxsize=_QUEUE_SIZE)
    _streams[stream_id] = queue
    tasks = {topic: asyncio.create_task(_forward(topic, sources[topic], queue)) for topic in topics}
    try:
        yield StreamEvent("stream.ready", stream_id)
        while True:
            try:
                event = await asyncio.wait_for(queue.get(), timeout=heartbeat_seconds)
            except TimeoutError:
                yield None
                continue
            if isinstance(event, StreamEvent):
                yield event
            elif event in tasks:
                tasks[event].cancel()
                await asyncio.gather(tasks[event], return_exceptions=True)
                tasks[event] = asyncio.create_task(_forward(event, sources[event], queue))
    finally:
        del _streams[stream_id]
        with anyio.CancelScope(shield=True):
            for task in tasks.values():
                task.cancel()
            await asyncio.gather(*tasks.values(), return_exceptions=True)


def _encode(event: StreamEvent | None) -> str:
    """编码带业务命名空间的 SSE 帧或心跳。"""
    if event is None:
        return ": ping\n\n"
    return f"event: {event.name}\ndata: {json.dumps(event.data, ensure_ascii=False)}\n\n"


def stream_response(request: Request) -> StreamingResponse:
    """创建统一响应，客户端离开即关闭生成器并释放订阅。"""

    async def frames() -> AsyncGenerator[str, None]:
        async with aclosing(merge_events()) as events:
            async for event in events:
                if await request.is_disconnected():
                    break
                yield _encode(event)

    return StreamingResponse(
        frames(),
        media_type="text/event-stream",
        headers={"Cache-Control": "no-cache", "X-Accel-Buffering": "no", "Connection": "keep-alive"},
    )

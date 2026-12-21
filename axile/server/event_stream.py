"""将独立业务订阅汇入有界 SSE 连接，各域分别恢复快照与错误。"""

from __future__ import annotations

import asyncio
import json
from collections.abc import AsyncGenerator, Callable
from contextlib import aclosing
from dataclasses import dataclass
from typing import Literal
from uuid import uuid4

import anyio
from fastapi import Request
from fastapi.responses import StreamingResponse
from loguru import logger

from axile.server.native_store import native_operation
from axile.server.quota_stream import monitor

Topic = Literal["control", "time_check", "notification"]
_QUEUE_SIZE = 32


@dataclass(frozen=True)
class StreamEvent:
    """携带业务命名空间的 SSE 帧。"""

    name: str
    data: object


async def control_events() -> AsyncGenerator[StreamEvent, None]:
    """订阅后先读取当前额度，之后只接收变更。"""
    async with monitor.subscribe() as queue:
        monitor.start()
        await monitor.refresh(requested=True)
        version = monitor.version
        yield StreamEvent("control.snapshot", monitor.snapshot)
        while True:
            seq, kind, data = await queue.get()
            if seq <= version:
                continue
            version = seq
            yield StreamEvent(f"control.{kind}", data)


async def time_check_events() -> AsyncGenerator[StreamEvent, None]:
    """时间检查仅推送状态，订阅不触发检查。"""
    from axile.server.time_check.service import service

    first = True
    async with aclosing(service.frames()) as frames:
        async for frame in frames:
            yield StreamEvent("time_check.snapshot" if first else "time_check.update", frame)
            first = False


async def notification_events() -> AsyncGenerator[StreamEvent, None]:
    """只在首次订阅和新告警提交时读取发送结果。"""
    from axile.server.account_runtime.changes import notification_listeners

    changed = asyncio.Event()
    notification_listeners.add(changed)
    try:
        first = True
        last = None
        while True:
            changed.clear()
            result = json.loads(await native_operation("notifications_get_system_json", {}))
            if first or last != result["finished_at"]:
                yield StreamEvent("notification.snapshot" if first else "notification.update", result)
                first = False
                last = result["finished_at"]
            await changed.wait()
    finally:
        notification_listeners.remove(changed)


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
    topics: tuple[Topic, ...] = ("control", "time_check", "notification"),
    *,
    heartbeat_seconds: float = 15.0,
) -> AsyncGenerator[StreamEvent | None, None]:
    """并行转发各域；空闲返回心跳，退出时回收所有连接专属任务及订阅。"""
    sources = {
        "control": control_events,
        "time_check": time_check_events,
        "notification": notification_events,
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
    data = event.data.decode() if isinstance(event.data, bytes) else json.dumps(event.data, ensure_ascii=False)
    return f"event: {event.name}\ndata: {data}\n\n"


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

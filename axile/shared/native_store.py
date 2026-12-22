"""业务阶段的原生入口；数据库连接和事务由 Rust 持有。"""

import asyncio
import json
from collections.abc import Callable, Coroutine
from threading import Event
from typing import Any

from axile.shared._native import _core
from axile.shared.logging import native_log_scope


def native_operation_sync(name: str, request: object, *native_args: Any, database: str | None = None) -> Any:
    """序列化业务请求；事实阶段由原生编码器处理非有限数。"""
    if database is None:
        from axile.shared.core.db import database_path

        database = database_path()
    evidence_input = name in getattr(_core, "EVIDENCE_INPUT_STAGES", ())
    with native_log_scope(request):
        return getattr(_core, name)(
            database, json.dumps(request, ensure_ascii=False, allow_nan=evidence_input), *native_args
        )


async def native_operation(name: str, request: object, *native_args: Any, database: str | None = None) -> Any:
    """在线程中调用完整业务阶段，避免 SQLite 等待阻塞事件循环。"""
    return await native_call(native_operation_sync, name, request, *native_args, database=database)


async def native_call(call: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
    """等待原生调用结束再传播取消，保留调用方的锁和任务占用。"""
    return await finish_before_cancel(asyncio.to_thread(call, *args, **kwargs))


async def finish_before_cancel[T](operation: Coroutine[Any, Any, T]) -> T:
    """已开始的写入及其收尾完成后，再向持锁调用方传播取消。"""
    worker = asyncio.create_task(operation)
    try:
        return await asyncio.shield(worker)
    except asyncio.CancelledError:
        await _drain_native(worker)
        raise


async def _drain_native(worker: asyncio.Task[Any]) -> None:
    """取消不能先释放调用方的锁；线程异常也不能覆盖原取消信号。"""
    while not worker.done():
        try:
            await asyncio.shield(worker)
        except asyncio.CancelledError:
            continue
        except Exception:  # noqa: BLE001 - 线程已结束，原调用的取消优先
            break
    if not worker.cancelled():
        worker.exception()


async def native_evidence_operation(request: object, cancelled: Event) -> Any:
    """原生证据导出检查共享取消标记，结束线程后再向上传播取消。"""
    from axile.shared.core.db import database_path

    control = _core.EvidenceCancellation()
    request_json = json.dumps(request, ensure_ascii=False, allow_nan=False)
    worker = asyncio.create_task(asyncio.to_thread(_core.collect_evidence, database_path(), request_json, control))
    try:
        while not worker.done():
            if cancelled.is_set():
                control.cancel()
                return await asyncio.shield(worker)
            await asyncio.wait({worker}, timeout=0.05)
        return worker.result()
    except asyncio.CancelledError:
        control.cancel()
        await _drain_native(worker)
        raise

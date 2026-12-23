"""业务阶段的原生入口；数据库连接和事务由 Rust 持有。"""

import asyncio
import json
from collections.abc import Callable
from typing import Any

from axile.shared._native import _core
from axile.shared.logging import native_log_scope


def database_path() -> str:
    """显式指定数据库的独立工具无需加载服务配置。"""
    from axile.shared.config import settings

    return str(settings.database_path)


def native_operation_sync(name: str, request: object, *, database: str | None = None) -> Any:
    """序列化业务请求；事实阶段由原生编码器处理非有限数。"""
    if database is None:
        database = database_path()
    evidence_input = name in _core.EVIDENCE_INPUT_STAGES
    with native_log_scope(request):
        return getattr(_core, name)(database, json.dumps(request, ensure_ascii=False, allow_nan=evidence_input))


async def native_call(call: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
    """等待原生调用结束再传播取消，保留调用方的锁和任务占用。"""
    worker = asyncio.create_task(asyncio.to_thread(call, *args, **kwargs))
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

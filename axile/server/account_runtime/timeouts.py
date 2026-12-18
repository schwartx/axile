"""账户同步操作的两级超时：请求先返回，账户槽由原任务持有至收尾。"""

import asyncio
import os
from contextlib import contextmanager
from contextvars import ContextVar

from loguru import logger

_SOFT_SECONDS = 30
_HARD_SECONDS = 120
_reply: ContextVar[asyncio.Future | None] = ContextVar("account_reply", default=None)
_draining: set[asyncio.Task] = set()


def _finished(task):
    _draining.discard(task)
    if not task.cancelled() and (error := task.exception()) is not None:
        logger.opt(exception=error).warning("账户请求结束后，后台操作收尾失败")


async def wait_for_reply(operation):
    """只分离已超时的请求；客户端提前取消仍传递给原任务。"""
    expired = asyncio.get_running_loop().create_future()
    token = _reply.set(expired)
    try:
        task = asyncio.create_task(operation)
    finally:
        _reply.reset(token)
    try:
        await asyncio.wait((task, expired), return_when=asyncio.FIRST_COMPLETED)
    except asyncio.CancelledError:
        task.cancel()
        _retain(task)
        raise
    finally:
        expired.cancel()
    if task.done():
        return task.result()
    _retain(task)
    raise TimeoutError("渠道操作超时，后台仍在收尾")


def _retain(task):
    _draining.add(task)
    task.add_done_callback(_finished)


@contextmanager
def watch_deadline(seconds, progress=None):
    """普通请求 30 秒返回、120 秒熔断；更长的既有操作预算不缩短。"""
    loop = asyncio.get_running_loop()
    expired = _reply.get()
    start = loop.time()
    soft = _SOFT_SECONDS
    hard = max(_HARD_SECONDS, seconds)

    def check():
        nonlocal alarm
        since = max(start, progress()) if progress else start
        elapsed = loop.time() - since
        if elapsed >= hard:
            os._exit(124)
        if elapsed >= soft and expired is not None and not expired.done():
            expired.set_result(None)
        alarm = loop.call_later((soft if elapsed < soft else hard) - elapsed, check)

    alarm = loop.call_later(soft, check)
    try:
        yield
    finally:
        alarm.cancel()

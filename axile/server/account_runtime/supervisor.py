"""主服务在启动时一次性交付子进程配置，之后只消费已提交的业务事件。"""

import asyncio
import sys
from contextlib import asynccontextmanager
from pathlib import Path

from loguru import logger

from axile.executor.instrument_catalog_records import catalog_date
from axile.server._native import _core
from axile.server.account_runtime.changes import background
from axile.server.account_runtime.transport import PROTOCOL_VERSION
from axile.server.connection_state import connection_config_key
from axile.server.core.db import database_path
from axile.server.execution_trace import collect_process, trace_environment
from axile.server.native_store import native_call

_supervisor = None


def get_supervisor() -> _core.AccountSupervisor:
    """返回当前服务共用的主管。"""
    if _supervisor is None:
        raise RuntimeError("账户主管尚未启动")
    return _supervisor


def session(account) -> tuple[int, str]:
    """只读请求绑定调用者读取的配置，实例选择由主管完成。"""
    return account.id, connection_config_key(account.broker_type, account.account_config)


@asynccontextmanager
async def lifecycle(account_id):
    """归档、删除和复制与进程切换共用同一把锁。"""
    lease = await get_supervisor().lock(account_id)
    try:
        yield
    finally:
        lease.release()


async def _events(supervisor, analysis):
    while True:
        events = await supervisor.events()
        for key, source, detail in events:
            if source == "trace":
                await asyncio.to_thread(collect_process, key)
            elif source == "error":
                logger.error("账户主管异常 account_id={} {}", key, detail)
            elif source == "quota_disconnected":
                logger.warning("额度确认流中断 account_id={}", key)
            elif source != "closed":
                background(key, source, analysis)
        if any(source == "closed" for _, source, _ in events):
            return


@asynccontextmanager
async def account_services(
    analysis=None, *, process_module="axile.server.account_runtime.process", diagnostic=False, unix_socket=False
):
    """HTTP、诊断和离线回放共享启动及关闭顺序。"""
    from axile.server.account_runtime.catalog import get_catalog

    global _supervisor
    supervisor = _core.AccountSupervisor(
        {
            "executable": sys.executable,
            "module": process_module,
            "env": trace_environment(),
            "database": str(Path(database_path()).resolve(strict=True)),
            "protocol": PROTOCOL_VERSION,
            "unix_socket": unix_socket,
            "diagnostic": diagnostic,
        },
        get_catalog(),
    )
    await native_call(supervisor.start, catalog_date())
    _supervisor = supervisor
    consumer = asyncio.create_task(_events(supervisor, analysis))
    try:
        yield supervisor
    finally:
        try:
            await supervisor.shutdown()
        finally:
            await consumer
            _supervisor = None
            get_catalog.cache_clear()

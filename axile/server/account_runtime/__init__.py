"""独立常驻账户进程与本机 gRPC 协议。"""

import asyncio
from contextlib import asynccontextmanager

from loguru import logger


@asynccontextmanager
async def account_services():
    """HTTP 和命令行共享启动、恢复及关闭顺序。"""
    from axile.server.account_runtime.catalog import close_catalog
    from axile.server.account_runtime.supervisor import get_supervisor
    from axile.server.connection_runtime import accounts
    from axile.server.execution.catalog_preheat import arm_catalog_preheat
    from axile.server.instrument_catalog import restore_signal_specs
    from axile.server.native_store import native_call
    from axile.server.quota_stream import monitor

    try:
        async with get_supervisor() as supervisor:
            await native_call(restore_signal_specs)
            arm_catalog_preheat()
            monitor.start()
            background = asyncio.create_task(_maintain())
            try:
                yield supervisor
            finally:
                background.cancel()
                await asyncio.gather(background, return_exceptions=True)
    finally:
        await monitor.close()
        await close_catalog()
        get_supervisor.cache_clear()
        accounts.clear()


async def _maintain():
    """补发通知，不依赖 Watch 或执行回包。"""
    from axile.server.execution import notification_outbox

    while True:
        await asyncio.sleep(2)
        if notification_outbox.recovering:
            continue
        try:
            await notification_outbox.wake_pending()
        except Exception:
            logger.exception("通知检查失败，稍后重试")

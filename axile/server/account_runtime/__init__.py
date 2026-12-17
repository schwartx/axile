"""独立常驻账户进程与本机 gRPC 协议。"""

import asyncio
from contextlib import asynccontextmanager

from loguru import logger


@asynccontextmanager
async def account_services():
    """HTTP 和命令行共享启动、恢复及关闭顺序。"""
    from axile.server.account_runtime.supervisor import get_supervisor
    from axile.server.account_runtime.views import get_views
    from axile.server.execution.catalog_preheat import arm_catalog_preheat
    from axile.server.execution.live import live_hub
    from axile.server.instrument_catalog import restore_signal_specs
    from axile.server.native_store import native_call
    from axile.server.quota_stream import monitor

    views = get_views()
    live_hub.bind_loop(asyncio.get_running_loop())
    try:
        async with get_supervisor() as supervisor:
            await native_call(restore_signal_specs, views.catalog)
            arm_catalog_preheat()
            monitor.start()
            background = asyncio.create_task(_maintain(supervisor))
            try:
                yield supervisor
            finally:
                background.cancel()
                await asyncio.gather(background, return_exceptions=True)
    finally:
        await monitor.close()
        await asyncio.to_thread(views.catalog.close)
        get_supervisor.cache_clear()
        get_views.cache_clear()


async def _maintain(supervisor):
    """补拉缺失的账户进程和未发送通知，不依赖 Watch 或执行回包。"""
    from axile.server.execution import intents, notification_outbox
    from axile.server.execution.live import live_hub

    while True:
        await asyncio.sleep(2)
        if notification_outbox.recovering:
            continue
        try:
            active = {row.account_id for row in await intents.active_intents()}
            for key in active:
                process = supervisor.processes.get(key)
                if not process or not process.alive():
                    supervisor.wake(key)
            await notification_outbox.wake_pending()
            for frame in live_hub.snapshot():
                if frame["account_id"] not in active:
                    await intents.sync_account_live(frame["account_id"])
        except Exception:
            logger.exception("账户和通知恢复检查失败，稍后重试")

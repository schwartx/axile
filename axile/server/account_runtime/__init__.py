"""独立常驻账户进程与本机 gRPC 协议。"""

from contextlib import asynccontextmanager


@asynccontextmanager
async def account_services(analysis=None):
    """HTTP 和命令行共享启动、恢复及关闭顺序。"""
    from axile.server.account_runtime.catalog import close_catalog
    from axile.server.account_runtime.changes import listen, main_committed
    from axile.server.account_runtime.supervisor import get_supervisor
    from axile.server.execution.catalog_preheat import arm_catalog_preheat
    from axile.server.instrument_catalog import restore_signal_specs
    from axile.server.native_store import native_call
    from axile.server.quota_stream import monitor

    try:
        async with get_supervisor() as supervisor:
            await native_call(restore_signal_specs)
            arm_catalog_preheat()
            monitor.start()
            supervisor.analysis = analysis
            supervisor.listeners.add(monitor.changed.set)
            with listen(lambda changes: main_committed(supervisor, changes)):
                yield supervisor
    finally:
        await monitor.close()
        await close_catalog()
        get_supervisor.cache_clear()

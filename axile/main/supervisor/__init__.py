"""在 CLI 中交付账户子进程的启动配置，供原生服务及诊断入口共用。"""

import sys
from contextlib import asynccontextmanager
from pathlib import Path

from axile.main.execution_trace import trace_environment
from axile.shared._native import _core
from axile.shared.native_store import database_path, native_call


@asynccontextmanager
async def account_services(
    *, process_module="axile.account.process", diagnostic=False, unix_socket=False, private_rules=None
):
    """提供账户进程管理器，退出时停止子进程。"""
    supervisor = await native_call(
        _core.AccountSupervisor,
        {
            "executable": sys.executable,
            "module": process_module,
            "env": trace_environment(),
            "database": str(Path(database_path()).resolve(strict=diagnostic)),
            "unix_socket": unix_socket,
            "diagnostic": diagnostic,
        },
        private_rules,
    )
    try:
        yield supervisor
    finally:
        await supervisor.shutdown()

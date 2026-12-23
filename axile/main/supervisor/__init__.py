"""在 CLI 中交付账户子进程的启动配置，供原生服务及诊断入口共用。"""

import sys
from contextlib import asynccontextmanager
from pathlib import Path

from axile.main.execution_trace import trace_environment
from axile.shared._native import _core
from axile.shared.connection_state import connection_config_key
from axile.shared.core.db import database_path
from axile.shared.native_store import native_call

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
async def account_services(
    *, process_module="axile.account.process", diagnostic=False, unix_socket=False, private_rules=None
):
    """提供账户进程管理器，退出时停止子进程。"""
    global _supervisor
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
    _supervisor = supervisor
    try:
        yield supervisor
    finally:
        try:
            await supervisor.shutdown()
        finally:
            _supervisor = None

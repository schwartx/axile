"""把 CLI 配置与按需调用 Python 的入口交给原生服务器。"""

import asyncio
import os
import sys
import sysconfig
from contextlib import AsyncExitStack, asynccontextmanager
from importlib.metadata import PackageNotFoundError, version
from importlib.util import find_spec
from pathlib import Path

from axile.algorithms.algorithm_loading import get_algorithm_directories
from axile.main.adapters import callbacks
from axile.main.execution_trace import trace_root
from axile.main.supervisor import account_services
from axile.notifications.default_account import DEFAULT_ACCOUNT_NOTIFICATION_CODE
from axile.notifications.default_system import DEFAULT_SYSTEM_NOTIFICATION_CODE
from axile.shared._native import _core
from axile.shared.config import CONFIG_TOML_PATH, is_configured, settings
from axile.shared.core.log_config import setup_logging
from axile.shared.native_store import database_path, native_call


def _configuration(headless: bool) -> dict:
    try:
        installed_version = version("axile")
    except PackageNotFoundError:
        installed_version = None
    return {
        "config_path": str(CONFIG_TOML_PATH),
        "version": installed_version,
        "headless": headless,
        "executable": sys.executable,
        "prefix": sys.prefix,
        "scripts": sysconfig.get_path("scripts"),
        "base_scripts": sysconfig.get_path("scripts", vars={"base": sys.base_prefix}),
        "user_scripts": sysconfig.get_path("scripts", scheme=sysconfig.get_preferred_scheme("user")),
        "editor_packages": {
            tool: str(Path(spec.origin).parent.parent)
            for tool in ("ruff", "ty")
            if (spec := find_spec(tool)) and spec.origin
        },
        "package_root": str(Path(__file__).resolve().parents[2]),
        "trace_root": str(trace_root()) if is_configured() else None,
        "algorithm_directories": [str(path.expanduser().resolve()) for path in get_algorithm_directories()],
        "default_account_notification_code": DEFAULT_ACCOUNT_NOTIFICATION_CODE,
        "default_system_notification_code": DEFAULT_SYSTEM_NOTIFICATION_CODE,
    }


@asynccontextmanager
async def serve(host="127.0.0.1", port=0, *, private_rules=None, diagnostic=False, headless=False):
    """在同一进程启动 Axum，结束时先排空请求和账户任务，再关闭数据库。"""
    workers = os.environ.get("WEB_CONCURRENCY", "").strip()
    if workers.isdigit() and int(workers) != 1:
        raise RuntimeError("Axile 仅支持单进程启动，请设置 WEB_CONCURRENCY=1")
    setup_logging()
    async with AsyncExitStack() as stack:
        supervisor = None
        if is_configured():
            stack.push_async_callback(native_call, _core.close_database, database_path())
            supervisor = await stack.enter_async_context(
                account_services(diagnostic=diagnostic, private_rules=private_rules)
            )
        server = await _core.Server.start(
            (host, port),
            Path(__file__).with_name("_static"),
            settings,
            _configuration(headless),
            callbacks(),
            supervisor,
        )
        address = f"http://{'[' + host + ']' if ':' in host else host}:{server.port}"
        running = server.wait()
        try:
            yield server, running, address
        finally:
            server.stop()
            await asyncio.shield(running)


@asynccontextmanager
async def running_server(host="127.0.0.1", port=0, *, diagnostic=False):
    """为隔离验收和只读基准提供真实回环服务。"""
    async with serve(host, port, diagnostic=diagnostic) as (_, _, address):
        yield address

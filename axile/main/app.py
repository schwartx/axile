"""把 CLI 配置与按需调用 Python 的入口交给原生服务器。"""

import asyncio
import json
import sys
import sysconfig
from contextlib import AsyncExitStack, asynccontextmanager
from dataclasses import asdict
from importlib.util import find_spec
from pathlib import Path

from axile.algorithms.algorithm_loading import get_algorithm_directories
from axile.main.adapters import invoke
from axile.main.execution.environment import package_version
from axile.main.execution_trace import trace_root
from axile.main.supervisor import account_services
from axile.shared._native import _core
from axile.shared.china_stock import STOCK_SPECIAL_WINDOWS
from axile.shared.config import CONFIG_TOML_PATH, is_configured, settings
from axile.shared.core.db import database_path, initialize_database
from axile.shared.core.log_config import setup_logging
from axile.shared.core.single_worker import ensure_single_worker
from axile.shared.default_account_notification import DEFAULT_ACCOUNT_NOTIFICATION_CODE
from axile.shared.default_system_notification import DEFAULT_SYSTEM_NOTIFICATION_CODE
from axile.shared.native_store import native_call


def _configuration(headless: bool) -> bytes:
    return json.dumps(
        {
            "init": {**asdict(settings), "app_log_dir": str(settings.app_log_dir)},
            "config_path": str(CONFIG_TOML_PATH.resolve()),
            "app_log_dir": str(settings.app_log_dir),
            "version": package_version("axile"),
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
            "time_check_first_run": settings.time_check_first_run,
            "algorithm_directories": [str(path.expanduser().resolve()) for path in get_algorithm_directories()],
            "stock_special_windows": STOCK_SPECIAL_WINDOWS,
            "default_account_notification_code": DEFAULT_ACCOUNT_NOTIFICATION_CODE,
            "default_system_notification_code": DEFAULT_SYSTEM_NOTIFICATION_CODE,
        },
        ensure_ascii=False,
        allow_nan=False,
    ).encode()


@asynccontextmanager
async def serve(host="127.0.0.1", port=0, *, migration_runner=None, diagnostic=False, headless=False):
    """在同一进程启动 Axum，结束时先排空请求和账户任务，再关闭数据库。"""
    ensure_single_worker()
    setup_logging()
    async with AsyncExitStack() as stack:
        supervisor = None
        if is_configured():
            if not diagnostic:
                await native_call(initialize_database, migration_runner)
            stack.push_async_callback(native_call, _core.close_database, database_path())
            supervisor = await stack.enter_async_context(account_services(diagnostic=diagnostic))
        server = await _core.Server.start(
            host, port, Path(__file__).with_name("_static"), _configuration(headless), invoke, supervisor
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

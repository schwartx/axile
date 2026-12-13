"""全局pytest配置和共享fixtures."""

from __future__ import annotations

import os
import tempfile
import tomllib
from collections import Counter
from pathlib import Path

import pytest

# 测试可能启动子进程；通过配置文件指针让父子进程共享同一个隔离数据库，
# 并确保任何服务端模块导入前都不会连接工作目录中的 ``axile.db``。
_TEST_RUNTIME = tempfile.TemporaryDirectory(prefix="axile-tests-")
_root = Path(_TEST_RUNTIME.name)
_TEST_CONFIG_PATH = _root / "config.toml"
_TEST_CONFIG_PATH.write_text(
    f'sqlalchemy_database_uri = "sqlite+aiosqlite:///{_root.as_posix()}/axile.db"\n'
    f'app_log_dir = "{_root.as_posix()}/logs"\n'
    'environment = "local"\n',
    encoding="utf-8",
)
os.environ["AXILE_CONFIG_TOML"] = str(_TEST_CONFIG_PATH)


def native_store_call(path: Path | str, operation: str, request: object) -> object:
    """对隔离文件库调用真实原生业务阶段。"""
    from axile.server.native_store import native_operation_sync

    return native_operation_sync(operation, request, database=str(path))


def initialize_native_database(path):
    return native_store_call(path, "migration_upgrade", {"public": "head"})


@pytest.fixture
def native_database(tmp_path: Path) -> Path:
    """每个用例使用真实 Rust 迁移初始化的独立 SQLite 文件。"""
    path = tmp_path / "native.db"
    initialize_native_database(path)
    return path


@pytest.fixture
def anyio_backend():
    """服务端任务使用 asyncio 队列和锁。"""
    return "asyncio"


def pytest_collection_finish(session):
    """按实际收集数限制 fixture 与标记组合展开的用例。"""
    config = Path(__file__).parents[1] / "pyproject.toml"
    limit = tomllib.loads(config.read_text(encoding="utf-8"))["tool"]["test-quality"]["cases"]
    counts = Counter(item.nodeid.split("[", 1)[0] for item in session.items)
    excess = [f"{name} ({count})" for name, count in counts.items() if count > limit]
    if excess:
        raise pytest.UsageError(f"单个测试最多 {limit} 个场景，超限用例为 {excess}")

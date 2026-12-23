"""跨平台验证原生迁移的只读检查与实际启动。"""

import sqlite3
from contextlib import closing

import pytest

from axile.shared._native import _core
from axile.shared.native_store import native_operation_sync


def test_native_initialization_is_read_only_until_upgrade(tmp_path):
    database = tmp_path / "axile.db"
    for operation in (_core.migration_current, _core.migration_check):
        result = operation(str(database), '{"public":"head"}')
        assert result["public"] is None
        assert result["public_target"] == _core.PUBLIC_HEAD
        assert not database.exists()

    with pytest.raises(_core.NativeError):
        _core.migration_upgrade(str(database), '{"public":"9999"}')
    assert not database.exists()
    native_operation_sync("migration_upgrade", {}, database=str(database))
    with closing(sqlite3.connect(database)) as oracle:
        assert oracle.execute("SELECT version_num FROM alembic_version").fetchall() == [(_core.PUBLIC_HEAD,)]
        assert oracle.execute("PRAGMA journal_mode").fetchone() == ("wal",)

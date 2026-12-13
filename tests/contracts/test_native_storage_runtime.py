"""跨平台验证原生迁移的只读检查与实际启动。"""

import sqlite3
from contextlib import closing

import pytest

from axile.server._native import _core
from axile.server.core import db


def test_native_initialization_is_read_only_until_upgrade(tmp_path, monkeypatch):
    database = tmp_path / "axile.db"
    monkeypatch.setattr(db, "database_path", lambda: str(database))
    for operation in (_core.migration_current, _core.migration_check):
        result = operation(str(database), '{"public":"head"}')
        assert result["public"] is None
        assert result["public_target"] == _core.PUBLIC_HEAD
        assert not database.exists()

    with pytest.raises(_core.NativeError):
        _core.migration_upgrade(str(database), '{"public":"9999"}')
    assert not database.exists()
    db.initialize_database()
    with closing(sqlite3.connect(database)) as oracle:
        assert oracle.execute("SELECT version_num FROM alembic_version").fetchall() == [(_core.PUBLIC_HEAD,)]
        assert oracle.execute("PRAGMA journal_mode").fetchone() == ("wal",)

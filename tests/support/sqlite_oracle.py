"""在线业务库的测试 SQL 固定在独立进程，避免两个 SQLite 实现相互干扰文件锁。"""

import sqlite3
from concurrent.futures import ProcessPoolExecutor
from contextlib import closing
from multiprocessing import get_context

_pool = ProcessPoolExecutor(max_workers=1, mp_context=get_context("spawn"))


def connect(database):
    """迁移前后先释放原生连接，在线事务校验则交给独立进程。"""
    from axile.server._native import _core

    _core.close_database(str(database))
    return sqlite3.connect(database)


def snapshot(database):
    with closing(connect(database)) as connection:
        return list(connection.iterdump())


def sql(path, statement, parameters=()):
    with closing(sqlite3.connect(path)) as connection, connection:
        connection.row_factory = sqlite3.Row
        return [dict(row) for row in connection.execute(statement, parameters)]


def online(task, *args):
    return _pool.submit(task, *args).result(timeout=5)

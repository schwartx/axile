"""Axile 原生存储的数据库路径与启动入口。"""

from __future__ import annotations

from functools import lru_cache

from axile.shared.config import settings


def database_path() -> str:
    """按服务启动目录解析 SQLite 文件路径。"""
    return str(settings.database_path)


def initialize_database() -> None:
    """供独立诊断和存储工具显式初始化公共库。"""
    from axile.shared.native_store import native_operation_sync

    native_operation_sync("migration_upgrade", {}, database=database_path())


def analysis_store():
    """原生分析只读访问点;绑定产物随构建提供,缺失时让请求显式失败而非静默回退."""
    return _analysis_store(database_path())


@lru_cache(maxsize=1)
def _analysis_store(path: str):
    """只缓存路径句柄，连接由 Rust 借用和归还。"""
    from axile.shared._native import _core

    return _core.Store(path)

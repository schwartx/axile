"""主进程共享合约目录。账户串行提出资料需求，柜台查询使用独立的原生 unary RPC。"""

from __future__ import annotations

from functools import cache

from axile.executor.instrument_catalog import (
    CatalogLimits,
)
from axile.server._native import _core
from axile.server.core.db import database_path


@cache
def get_catalog() -> _core.InstrumentCatalog:
    """在线交易目录和已保存规格由原生主管隔离持有。"""
    limits = CatalogLimits.from_env()
    return _core.InstrumentCatalog(database_path(), limits.ensure, limits.demand_source, limits.source, limits.refresh)

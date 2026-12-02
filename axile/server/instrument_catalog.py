"""服务启动时恢复合约规格；柜台查到的完整记录按批保存。"""

from functools import partial
from zoneinfo import ZoneInfo

from loguru import logger

from axile.executor.algorithms.utils.clock import clock_now, clock_now_us
from axile.executor.instrument_catalog_records import Instrument
from axile.server._native import _core
from axile.server.core.db import database_path
from axile.server.execution.worker_backend.manager import get_worker_backend_manager
from axile.server.native_store import native_operation_sync


def restore_signal_specs() -> None:
    """用已迁移的数据库初始化信号专用规格缓存。"""
    path = database_path()
    today = clock_now(tz=ZoneInfo("Asia/Shanghai")).strftime("%Y%m%d")
    rows = native_operation_sync("instrument_catalog_load", {"today": today}, database=path)
    specs = [
        Instrument(
            row["exchange"],
            row["symbol"],
            row["kind"],
            row["multiplier"],
            row["tick"],
            row["expiry"],
            {"UnderlyingInstrID": row["underlying_instr_id"], "ProductID": row["product_id"]},
        )
        for row in rows
    ]
    get_worker_backend_manager().instrument_catalog.configure_signal_specs(specs, partial(_save, path))


def _save(path: str, rows: list[Instrument], source: str) -> bool:
    records = [
        {
            "exchange": row.exchange,
            "symbol": row.symbol,
            "kind": row.kind,
            "multiplier": row.multiplier,
            "tick": row.tick,
            "expiry": row.expiry,
            "underlying_instr_id": row.extra.get("UnderlyingInstrID") or None,
            "product_id": row.extra.get("ProductID") or None,
        }
        for row in rows
    ]
    try:
        native_operation_sync(
            "instrument_catalog_save",
            {"rows": records, "source": source, "updated_at_us": clock_now_us()},
            database=path,
        )
    except _core.NativeError:
        logger.exception("保存信号合约规格失败 | 条数={}", len(rows))
        return False
    return True

"""服务启动时恢复合约规格；柜台查到的完整记录按批保存。"""

from datetime import datetime
from functools import partial
from math import isfinite
from typing import Any
from zoneinfo import ZoneInfo

from loguru import logger

from axile.executor.algorithms.utils.clock import clock_now, clock_now_us
from axile.executor.instrument_catalog_records import Instrument, normalize_catalog_symbol
from axile.executor.tq.market_data import TQMarketDataConfig
from axile.executor.tq.runtime import TQRuntime
from axile.server._native import _core
from axile.server.core.db import database_path
from axile.server.execution.worker_backend.manager import get_worker_backend_manager
from axile.server.native_store import native_operation_sync

_SHANGHAI = ZoneInfo("Asia/Shanghai")


def restore_signal_specs() -> None:
    """用已迁移的数据库初始化信号专用规格缓存。"""
    path = database_path()
    today = clock_now(tz=_SHANGHAI).strftime("%Y%m%d")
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


def _save(path: str, rows: list[Instrument], source: str) -> dict[str, Any] | None:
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
        return native_operation_sync(
            "instrument_catalog_save",
            {"rows": records, "source": source, "updated_at_us": clock_now_us()},
            database=path,
        )
    except _core.NativeError:
        logger.exception("保存信号合约规格失败 | 条数={}", len(rows))
        return None


def delete_signal_spec(exchange: str, symbol: str) -> bool:
    """删除 SQLite 记录和信号专用缓存中的同一条规格。"""
    catalog = get_worker_backend_manager().instrument_catalog
    return catalog.delete_signal_spec(
        f"{exchange}.{symbol}",
        lambda: native_operation_sync("instrument_catalog_delete", {"exchange": exchange, "symbol": symbol}),
    )


def fetch_tq_specs(config: TQMarketDataConfig, products: list[str]) -> list[Instrument]:
    """使用一次独立的天勤会话按品种读取合约规格。"""
    runtime = TQRuntime(config.build_api, market_only=True, wait_for_startup=False)
    try:
        runtime.wait_ready(10)
        rows = runtime.query_product_info([item.split(".")[1] for item in products], 20)
    finally:
        runtime.close()

    selected = {item.lower() for item in products}
    specs = []
    for raw in rows:
        exchange, product = raw["exchange_id"], raw["product_id"]
        if raw["ins_class"] != "FUTURE" or raw["expired"] or f"{exchange}.{product}".lower() not in selected:
            continue
        delivery = raw["expire_datetime"]
        record = Instrument(
            exchange,
            normalize_catalog_symbol(raw["instrument_id"]).split(".")[-1],
            "FUTURE",
            float(raw["volume_multiple"]),
            float(raw["price_tick"]),
            datetime.fromtimestamp(delivery, _SHANGHAI).strftime("%Y%m%d") if isfinite(delivery) else "",
            {"ProductID": product},
        )
        if record.has_specs and not record.expired():
            specs.append(record)
    return specs

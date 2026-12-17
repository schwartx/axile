"""服务启动时恢复合约规格；柜台查到的完整记录按批保存。"""

import asyncio
from collections.abc import Iterator
from datetime import datetime
from functools import partial
from math import isfinite
from typing import Any
from zoneinfo import ZoneInfo

from loguru import logger

from axile.common.logging import native_log_scope
from axile.executor.algorithms.utils.clock import clock_now, clock_now_us
from axile.executor.instrument_catalog_records import Instrument, normalize_catalog_symbol
from axile.executor.tq.market_data import TQMarketDataConfig
from axile.executor.tq.runtime import TQRuntime
from axile.server._native import _core
from axile.server.account_runtime.supervisor import existing
from axile.server.account_runtime.views import get_views
from axile.server.core.db import database_path
from axile.server.execution.resident_connection import AccountConnectionUnavailable
from axile.server.native_store import native_operation_sync

_SHANGHAI = ZoneInfo("Asia/Shanghai")


def restore_signal_specs(catalog=None) -> None:
    """从已迁移的数据库恢复保存的合约规格。"""
    path = database_path()
    today = clock_now(tz=_SHANGHAI).strftime("%Y%m%d")
    with native_log_scope(None):
        symbols, terms = _core.instrument_specs_load(path, today)

    def specs() -> Iterator[Instrument]:
        for symbol, index in symbols:
            exchange, kind, multiplier, tick, expiry, underlying, product = terms[index]
            yield Instrument(
                exchange,
                symbol,
                kind,
                multiplier,
                tick,
                expiry,
                {"UnderlyingInstrID": underlying, "ProductID": product},
            )

    if catalog is None:
        catalog = get_views().catalog
    catalog.configure_signal_specs(specs(), partial(_save, path))


def _save(path: str, rows: list[Instrument], source: str) -> dict[str, Any] | None:
    try:
        with native_log_scope(None):
            return _core.instrument_specs_save(path, rows, source, clock_now_us())
    except _core.NativeError:
        logger.exception("保存信号合约规格失败 | 条数={}", len(rows))
        return None


def delete_signal_spec(exchange: str, symbol: str) -> bool:
    """删除 SQLite 记录和信号专用缓存中的同一条规格。"""
    catalog = get_views().catalog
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
        specs.append(record)
    return specs


async def query_instruments(account, symbols, *, timeout=5.0, require_specs=False, use_cache=True):
    """优先读共享目录，缺失时只使用账户当前注册的资料来源。"""
    catalog = get_views().catalog
    if use_cache and account.trade_channel in {"ctp", "tq"}:
        cached = {
            symbol: row.wire()
            for symbol in symbols
            if (row := catalog.cached(symbol)) is not None and (row.has_specs or not require_specs)
        }
        if len(cached) == len(symbols):
            return cached
    source = existing(account).source
    if not source:
        raise AccountConnectionUnavailable("账户目录会话尚未就绪，请先连接账户")
    query = catalog.ensure if use_cache else catalog.query_source
    rows = await asyncio.to_thread(query, symbols, timeout=timeout, require_specs=require_specs, source_name=source[0])
    return {symbol: row.wire() for symbol, row in rows.items()}

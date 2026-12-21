"""服务启动时恢复合约规格；柜台查到的完整记录按批保存。"""

import json
from datetime import datetime
from math import isfinite
from zoneinfo import ZoneInfo

from axile.executor.instrument_catalog import CatalogError, catalog_keys
from axile.executor.instrument_catalog_records import Instrument, catalog_date, normalize_catalog_symbol
from axile.executor.tq.market_data import TQMarketDataConfig
from axile.executor.tq.runtime import TQRuntime
from axile.server._native import _core
from axile.server.account_runtime.supervisor import get_supervisor, session
from axile.server.account_runtime.transport import rpc

_SHANGHAI = ZoneInfo("Asia/Shanghai")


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
    keys = catalog_keys(symbols)
    try:
        rows = await rpc(
            get_supervisor().get_instruments(
                session(account),
                account.broker_type in {"ctp", "tq"},
                list(dict.fromkeys(keys.values())),
                timeout,
                require_specs,
                use_cache,
                catalog_date(),
            )
        )
    except _core.CatalogError as exc:
        message, code, causes = exc.args
        raise CatalogError(message, code, causes=json.loads(causes)) from exc
    return {symbol: rows[key] for symbol, key in keys.items()}

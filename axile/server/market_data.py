"""管理服务内独立于交易 worker 的行情会话。"""

import asyncio
from collections.abc import Mapping, Sequence
from threading import Lock

from loguru import logger

from axile.brokers import get_broker_plugin
from axile.brokers.market_data import (
    MarketDataConfiguration,
    MarketDataSource,
    MarketDataUnavailable,
)
from axile.common.serialization import from_payload
from axile.executor.instrument_catalog import CatalogError
from axile.executor.instrument_catalog_records import catalog_date, normalize_catalog_symbol
from axile.server._native._trading import PriceData
from axile.server.account_runtime.catalog import get_catalog
from axile.server.account_runtime.supervisor import get_supervisor, session
from axile.server.account_runtime.transport import rpc
from axile.server.connection_state import AccountConnectionUnavailable
from axile.server.db.models.account import Account
from axile.server.instrument_catalog import query_instruments

QUOTE_TIMEOUT = 5.0

_sources: dict[tuple[str, MarketDataConfiguration], MarketDataSource] = {}
_lock = Lock()


def market_config(broker_type: str, values: Mapping[str, object]) -> MarketDataConfiguration:
    """只把行情配置交给数据源，交易会话由账户进程持有。"""
    configure = get_broker_plugin(broker_type).configure_market_data
    if configure is None:
        raise MarketDataUnavailable("该交易接口尚未接入独立行情")
    return configure(values)


def read_market_data(
    broker_type: str, values: Mapping[str, object], symbols: Sequence[str], *, timeout: float = QUOTE_TIMEOUT
) -> dict[str, PriceData]:
    """仅使用行情配置获取快照。"""
    return read_configured_market_data((broker_type, market_config(broker_type, values)), symbols, timeout=timeout)


def read_configured_market_data(
    key: tuple[str, MarketDataConfiguration], symbols: Sequence[str], *, timeout: float = QUOTE_TIMEOUT
) -> dict[str, PriceData]:
    """使用调用方已构建的配置，从共用行情会话读取快照。"""
    with _lock:
        source = _sources.get(key)
        if source is None:
            source = _sources[key] = key[1].open()
    return source.snapshot(symbols, timeout=timeout)


def close_market_data() -> None:
    """释放当前服务使用的独立行情会话。"""
    with _lock:
        sources = tuple(_sources.values())
        _sources.clear()
    for source in sources:
        try:
            source.close()
        except Exception:  # noqa: BLE001 - 单个交易接口失败不阻断其余资源退出
            logger.warning("独立行情源关闭失败")


async def _fill_ctp_contract_specs(account: Account, quotes: dict[str, PriceData], *, timeout: float) -> None:
    """优先用缓存，缺项时通过所选账户的交易会话精确查询。"""
    date = catalog_date()
    missing: dict[str, list[str]] = {}
    for key, quote in quotes.items():
        if exchange := quote.exchange_id:
            symbol = f"{exchange}.{quote.symbol}"
            specs = get_catalog().cached(normalize_catalog_symbol(symbol), date)
            if specs is not None:
                quotes[key] = quote.updated(volume_multiple=specs[0], price_tick=specs[1])
            else:
                missing.setdefault(symbol, []).append(key)
    if not missing:
        return
    try:
        specs = await query_instruments(account, list(missing), timeout=timeout, require_specs=True)
    except (CatalogError, AccountConnectionUnavailable):
        return
    for symbol, pending_quotes in missing.items():
        for key in pending_quotes:
            quotes[key] = quotes[key].updated(
                volume_multiple=specs[symbol]["multiplier"], price_tick=specs[symbol]["tick"]
            )


async def account_quotes(
    account: Account, symbols: list[str], *, timeout: float, allow_stale: bool
) -> dict[str, PriceData]:
    """独立源提供行情；仅显式允许参考价时复用 CTP 账户，缺项再补查。"""
    rows = {}
    if allow_stale and account.broker_type == "ctp":
        try:
            reply = await rpc(get_supervisor().get_valuation_quotes(session(account), symbols, timeout))
        except AccountConnectionUnavailable:
            pass
        else:
            rows = {key: from_payload(PriceData, value) for key, value in reply.items()}
    missing = [symbol for symbol in symbols if symbol not in rows]
    if missing:
        rows.update(
            await asyncio.to_thread(
                read_market_data, str(account.broker_type), account.account_config, missing, timeout=timeout
            )
        )
    if account.broker_type == "ctp":
        await _fill_ctp_contract_specs(account, rows, timeout=timeout)
    return rows

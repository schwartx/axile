"""管理服务内独立于交易 worker 的行情会话。"""

import asyncio
import json
from collections.abc import Mapping, Sequence
from threading import Lock

from loguru import logger

from axile.channels import get_channel
from axile.channels.market_data import (
    MarketDataConfiguration,
    MarketDataSource,
    MarketDataUnavailable,
)
from axile.common.serialization import from_payload
from axile.executor.instrument_catalog import CatalogError
from axile.server._native._trading import PriceData
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.catalog import get_catalog
from axile.server.account_runtime.supervisor import existing
from axile.server.account_runtime.transport import rpc
from axile.server.connection_state import AccountConnectionUnavailable
from axile.server.db.models.account import AccountContext
from axile.server.instrument_catalog import query_instruments

_sources: dict[tuple[str, MarketDataConfiguration], MarketDataSource] = {}
_lock = Lock()


def market_config(channel: str, values: Mapping[str, object]) -> MarketDataConfiguration:
    """只把行情配置交给数据源，交易会话由账户进程持有。"""
    configure = get_channel(channel).configure_market_data
    if configure is None:
        raise MarketDataUnavailable("该渠道尚未接入独立行情")
    return configure(values)


def read_market_data(
    channel: str, values: Mapping[str, object], symbols: Sequence[str], *, timeout: float
) -> dict[str, PriceData]:
    """仅使用行情配置获取快照。"""
    return read_configured_market_data((channel, market_config(channel, values)), symbols, timeout=timeout)


def read_configured_market_data(
    key: tuple[str, MarketDataConfiguration], symbols: Sequence[str], *, timeout: float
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
        except Exception:  # noqa: BLE001 - 单个渠道失败不阻断其余资源退出
            logger.warning("独立行情源关闭失败")


def _apply_ctp_specs(quotes: dict[str, PriceData], *, signal: bool = False) -> dict[str, list[str]]:
    missing: dict[str, list[str]] = {}
    signal_lookup = get_catalog().cached_signal_specs if signal else None
    for key, quote in quotes.items():
        if exchange := quote.exchange_id:
            symbol = f"{exchange}.{quote.symbol}"
            instrument = signal_lookup(symbol) if signal_lookup else get_catalog().cached(symbol)
            if instrument is not None and instrument.has_specs:
                quotes[key] = quote.updated(volume_multiple=instrument.multiplier, price_tick=instrument.tick)
            elif not signal:
                missing.setdefault(symbol, []).append(key)
    return missing


async def _fill_ctp_contract_specs(account: AccountContext, quotes: dict[str, PriceData], *, timeout: float) -> None:
    """优先用缓存，缺项时通过所选账户的交易会话精确查询。"""
    missing = _apply_ctp_specs(quotes)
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
    account: AccountContext, symbols: list[str], *, timeout: float, allow_stale: bool
) -> dict[str, PriceData]:
    """独立源提供行情；仅显式允许参考价时复用 CTP 账户，缺项再补查。"""
    rows = {}
    if allow_stale and account.trade_channel == "ctp":
        try:
            reply = await rpc(existing(account).stub.GetValuationQuotes, pb.Symbols(symbols=symbols), timeout=timeout)
        except AccountConnectionUnavailable:
            pass
        else:
            rows = {key: from_payload(PriceData, json.loads(value)) for key, value in reply.quotes_json.items()}
    missing = [symbol for symbol in symbols if symbol not in rows]
    if missing:
        rows.update(
            await asyncio.to_thread(
                read_market_data, str(account.trade_channel), account.account_config, missing, timeout=timeout
            )
        )
    if account.trade_channel == "ctp":
        await _fill_ctp_contract_specs(account, rows, timeout=timeout)
    return rows

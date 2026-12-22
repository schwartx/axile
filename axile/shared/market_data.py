"""管理服务内独立于交易 worker 的行情会话。"""

from collections.abc import Mapping, Sequence
from threading import Lock

from loguru import logger

from axile.brokers import get_broker_plugin
from axile.brokers.market_data import (
    MarketDataConfiguration,
    MarketDataSource,
    MarketDataUnavailable,
)
from axile.shared._native._trading import PriceData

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
    from axile.shared._native import _core

    _core.close_markets()
    with _lock:
        sources = tuple(_sources.values())
        _sources.clear()
    for source in sources:
        try:
            source.close()
        except Exception:  # noqa: BLE001 - 单个交易接口失败不阻断其余资源退出
            logger.warning("独立行情源关闭失败")

"""独立行情由 Rust 按接口及行情配置复用会话。"""

from collections.abc import Mapping, Sequence

from axile.shared._native import _core
from axile.shared._native._trading import PriceData

QUOTE_TIMEOUT = 5.0


class MarketDataUnavailable(RuntimeError):
    """行情源配置或运行失败。"""


def read_configured_market_data(
    broker_type: str, config: Mapping[str, object], symbols: Sequence[str], *, starts: dict[str, int] | None = None
) -> dict[str, PriceData]:
    """普通行情订阅快照，信号行情还需要各腿的起始时间。"""
    try:
        if starts is not None:
            return _core.public_quotes(broker_type, config, "signal_quotes", {"symbols": symbols, "starts": starts})
        return _core.public_quotes(
            broker_type, config, "subscribe", {"symbols": symbols, "contracts": {}, "timeout": QUOTE_TIMEOUT}
        )
    except (ConnectionError, RuntimeError) as exc:
        raise MarketDataUnavailable(str(exc)) from exc


def close_market_data() -> None:
    """释放账户进程持有的独立行情源。"""
    _core.close_markets()

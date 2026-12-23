"""交易接口独立行情源的运行时契约。"""

from collections.abc import Callable, Mapping, Sequence
from typing import Literal, Protocol

from axile.shared._native import _trading

type MarketDataStatus = Literal["uninitialized", "connecting", "ready", "unavailable", "disconnected"]


class MarketDataSource(Protocol):
    """读取独立行情快照。"""

    def snapshot(self, symbols: Sequence[str], *, timeout: float) -> dict[str, _trading.PriceData]:
        """查询指定标的的行情快照。"""
        ...

    def close(self) -> None:
        """释放行情源资源。"""
        ...


type MarketDataFactory = Callable[[Mapping[str, object]], MarketDataConfiguration]


class MarketDataConfiguration(Protocol):
    """Python 适配器用此配置打开一份独立行情源。"""

    def open(self) -> MarketDataSource:
        """构造行情源，连接按首次读取启动。"""
        ...


class MarketDataUnavailableError(ValueError):
    """行情不足以支持新增交易，查询与撤单不受影响。"""

    reason_code = "COMMON.MARKET_DATA.UNAVAILABLE"

    def __init__(self, symbol: str, reason: str) -> None:
        self.execution_error = f"{symbol} 行情不可用于交易：{reason}"
        super().__init__(self.execution_error)

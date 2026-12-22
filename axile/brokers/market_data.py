"""交易接口独立行情源的运行时契约。"""

from collections.abc import Callable, Mapping, Sequence
from typing import Literal, Protocol

from axile.shared._native._trading import PriceData

type MarketDataStatus = Literal["uninitialized", "connecting", "ready", "unavailable", "disconnected"]


class MarketDataUnavailable(RuntimeError):
    """行情源配置或运行失败。"""


class MarketDataSource(Protocol):
    """读取独立行情快照。"""

    def snapshot(self, symbols: Sequence[str], *, timeout: float) -> dict[str, PriceData]:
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

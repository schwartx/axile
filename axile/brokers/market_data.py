"""交易接口独立行情源的运行时契约。"""

from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, field
from typing import Literal, Protocol

from axile.shared._native._trading import PriceData

type MarketDataStatus = Literal["uninitialized", "connecting", "ready", "unavailable", "disconnected"]


class MarketDataUnavailable(RuntimeError):
    """行情源配置或运行失败。"""


class MarketDataSource(Protocol):
    """公开行情读取及其独立连接状态。"""

    def snapshot(self, symbols: Sequence[str], *, timeout: float) -> dict[str, PriceData]:
        """查询指定标的的行情快照。"""
        ...

    def status(self) -> MarketDataStatus:
        """只读连接状态。"""
        ...

    def close(self) -> None:
        """释放行情源资源。"""
        ...


type MarketDataFactory = Callable[[Mapping[str, object]], MarketDataConfiguration]


class MarketDataConfiguration(Protocol):
    """可哈希的行情配置，同一配置共用行情源。"""

    @classmethod
    def from_account_config(cls, values: Mapping[str, object]) -> "MarketDataConfiguration":
        """从已保存的账户设置提取行情字段。"""
        ...

    def open(self) -> MarketDataSource:
        """构造行情源，连接按首次读取启动。"""
        ...


@dataclass(frozen=True, slots=True)
class PublicMarket:
    """独立行情的请求参数。会话由 Rust 持有。"""

    broker_type: str
    fields: tuple[tuple[str, object], ...] = field(repr=False)

    @classmethod
    def configure(cls, broker_type, fields, values):
        """仅提取插件声明的行情字段。"""
        return cls(broker_type, tuple((key, values[key]) for key in fields if key in values))

    def values(self):
        """返回独立行情参数。"""
        return dict(self.fields)

    def open(self):
        """延迟到首个行情请求时连接。"""
        return self

    def snapshot(self, symbols, *, timeout):
        """读取 Rust 行情缓存中的订阅快照。"""
        from axile.shared._native import _core

        try:
            return _core.public_quotes(
                self.broker_type,
                self.values(),
                "subscribe",
                {"symbols": list(symbols), "contracts": {}, "timeout": timeout},
            )
        except RuntimeError as exc:
            raise MarketDataUnavailable(str(exc)) from exc

    def close(self):
        """配置本身没有连接资源。"""

"""账户与交易 SDK 的边界。"""

from __future__ import annotations

from abc import ABC, abstractmethod
from typing import TYPE_CHECKING

from loguru import logger as default_logger

from axile.executor.algorithms.utils.clock import get_default_clock
from axile.executor.connection_state import ConnectionMonitor

if TYPE_CHECKING:
    from axile.executor.constants.trading import OrderDirection, OrderType
    from axile.server._native._trading import AccountAssets, Order, PriceData, Trade


def _ignore(*args, **kwargs):
    pass


class Broker(ABC):
    """单个账户的交易接口。构造时不打开网络连接。"""

    def __init__(
        self,
        config,
        *,
        on_order=_ignore,
        on_trade=_ignore,
        on_quote=_ignore,
        on_connection=_ignore,
        on_account_change=_ignore,
        connection=None,
        logger=default_logger,
    ):
        """创建未连接的柜台会话，观察者可按需提供。"""
        self.on_order = on_order
        self.on_trade = on_trade
        self.on_quote = on_quote
        self.on_connection = on_connection
        self.on_account_change = on_account_change
        self.account_config = config
        self.logger = logger
        self._closed = False
        self.connection = connection if connection is not None else ConnectionMonitor()
        self._setup()

    def market_data_now(self) -> float:
        """读取交易时钟。"""
        return get_default_clock().time()

    @abstractmethod
    def _setup(self) -> None: ...

    def before_close(self) -> None:
        """停止接收回报并释放订阅。"""

    @abstractmethod
    def _close(self) -> None: ...

    def close(self) -> None:
        """关闭失败或正常退出都释放 SDK 资源。"""
        if self._closed:
            return
        self._closed = True
        self.connection.close()
        try:
            self.before_close()
        finally:
            self._close()

    def connection_revision(self) -> int | None:
        """SDK 会话代次。"""
        return None

    def connection_recovery_in_progress(self) -> bool:
        """SDK 是否正在自行恢复。"""
        return False

    @abstractmethod
    def connect(self) -> None:
        """建立账户会话。"""

    @abstractmethod
    def is_connected(self) -> bool:
        """检查账户连接状态。"""

    @abstractmethod
    def check_trading_time(self) -> bool:
        """判断当前是否处于交易时段。"""

    @abstractmethod
    def get_account_assets(self) -> AccountAssets:
        """读取柜台资金与持仓。"""

    def get_market_data(self, symbols: list[str]) -> dict[str, PriceData]:
        """获取市场行情。"""
        raise NotImplementedError

    @abstractmethod
    def account_mark(self) -> str:
        """返回渠道账户标识。"""

    @abstractmethod
    def initialize_websocket(self, symbols: list[str] | None = None) -> None:
        """订阅行情。"""
        ...

    @abstractmethod
    def is_monitoring(self) -> bool:
        """返回监控状态。"""
        ...

    def place_order(
        self,
        symbol: str,
        direction: OrderDirection,
        order_type: OrderType,
        volume: float,
        price: float = 0,
        **kwargs: object,
    ) -> Order:
        """提交委托并返回柜台订单。"""
        raise NotImplementedError

    def get_pending_orders(self, symbol: str | None = None) -> list[Order]:
        """查询未完成委托，可按品种筛选。"""
        raise NotImplementedError

    def query_trades(self, symbol: str, order_id: str) -> list[Trade]:
        """按委托编号查询成交。"""
        raise NotImplementedError

    def cancel_order(self, symbol: str, order_id: str) -> bool:
        """按委托编号提交撤单。"""
        raise NotImplementedError

    @abstractmethod
    def market_data_status(self):
        """读取 SDK 行情状态。"""
        ...

    def reconcile_terminal_order(self, symbol: str, order_id: str, **kwargs) -> Order | None:
        """返回柜台单笔事实。渠道无查询接口时账本沿用已确认的回报。"""
        raise NotImplementedError

    def get_tick_size(self, symbol: str) -> float | None:
        """获取交易品种的最小价格变动单位."""
        raise NotImplementedError

    def query_recent_orders(self, symbol: str | None = None) -> list[Order]:
        """外部渠道未实现历史查询时明确报告能力缺失。"""
        raise NotImplementedError

    def query_recent_trades(self, symbol: str | None = None) -> list[Trade]:
        """外部渠道未实现历史查询时明确报告能力缺失。"""
        raise NotImplementedError

    def _symbol_session_block(self, symbol: str):
        """默认渠道不额外限制品种级时段。"""
        return None

    def _get_planning_market_data(
        self, symbols: list[str], reference_symbols: tuple[str, ...]
    ) -> tuple[dict[str, PriceData], tuple[float, dict[str, PriceData]] | None]:
        return (dict(self.get_market_data(symbols)) if symbols else {}), None

    def _normalize_symbol(self, symbol: str):
        """返回当前渠道在统一层使用的规范 symbol."""
        return symbol

    def _market_data_order_symbols(self, symbol: str):
        """返回公开下单行情的查询代码和统一代码。"""
        return symbol, symbol

    def _market_data_matches_order_symbol(self, symbol: str, quote: PriceData):
        """检查报价是否属于公开下单品种。"""
        return quote.symbol == self._market_data_order_symbols(symbol)[1]

    def check_query_deadline(self) -> None:
        """检查渠道特有的查询时限。"""

    def get_min_notional(self, symbol: str):
        """获取交易品种下单的最小名义价值."""
        _ = symbol
        return None

    def futures_exchange(self, symbol: str) -> str:
        """返回期货合约的交易所。"""
        raise NotImplementedError("此渠道没有期货合约")

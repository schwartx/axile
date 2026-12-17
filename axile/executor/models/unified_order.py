"""订单、逐笔成交使用原生账本快照，方向和委托类型是渠道公开枚举。"""

from enum import Enum

from axile.server._native._trading import Order, Trade

__all__ = ["Order", "OrderDirection", "OrderType", "Trade"]


class OrderDirection(str, Enum):
    """订单方向枚举."""

    BUY = Order.BUY  # 买入
    SELL = Order.SELL  # 卖出


class OrderType(str, Enum):
    """订单类型枚举."""

    MARKET = Order.MARKET  # 市价单
    LIMIT = Order.LIMIT  # 限价单

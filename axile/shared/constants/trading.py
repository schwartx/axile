"""交易接口使用的委托与持仓枚举。"""

from enum import Enum, StrEnum

from axile.shared._native._trading import Order, Position


class OrderDirection(str, Enum):
    """订单方向枚举."""

    BUY = Order.BUY  # 买入
    SELL = Order.SELL  # 卖出


class OrderType(str, Enum):
    """订单类型枚举."""

    MARKET = Order.MARKET  # 市价单
    LIMIT = Order.LIMIT  # 限价单
    UNKNOWN = "UNKNOWN"  # 仅接收无法分类的柜台委托


class PositionDirection(str, Enum):
    """持仓方向枚举."""

    LONG = Position.LONG
    SHORT = Position.SHORT
    NET = Position.NET


class TargetSizingStatus(StrEnum):
    """组合试算返回的目标数量状态。"""

    SIZED = "SIZED"
    UNAVAILABLE = "UNAVAILABLE"

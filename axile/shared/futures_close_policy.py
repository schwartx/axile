"""Python 交易接口对原生平仓能力的声明。"""

from dataclasses import dataclass, field


@dataclass(kw_only=True)
class FuturesCloseCapability:
    """供公共前端渲染模式与预设，不要求前端判断交易接口名称。"""

    modes: list[str]
    preset_version: str
    notice: str
    avoid_close_today_products: list[str] = field(default_factory=list)


def close_capability() -> FuturesCloseCapability:
    """CTP 与天勤共用平仓规则，预设表由独立接口提供。"""
    from axile.shared._native import _trading

    return FuturesCloseCapability(**_trading.FUTURES_CLOSE)

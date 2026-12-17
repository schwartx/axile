"""账户和持仓使用原生账本快照，保留渠道枚举和离线目标处理。"""

from enum import Enum

from axile.server._native._trading import DEGRADED_SOURCES, AccountAssets, Position, PositionFee, PositionQuantities

__all__ = [
    "DEGRADED_SNAPSHOT_SOURCES",
    "Position",
    "PositionDirection",
    "PositionFee",
    "PositionQuantities",
    "AccountAssets",
    "apply_symbol_controls",
    "closeable_volume",
    "is_degraded_snapshot_source",
    "position_targets",
]

DEGRADED_SNAPSHOT_SOURCES = frozenset(DEGRADED_SOURCES)


def is_degraded_snapshot_source(source: object) -> bool:
    """识别明确降级来源；渠道自定义来源仍可提供资产与持仓事实。"""
    return isinstance(source, str) and source in DEGRADED_SNAPSHOT_SOURCES


def closeable_volume(volume: float, frozen: float) -> float:
    """扣除已冻结的平仓量。"""
    return max(0.0, volume - frozen)


class PositionDirection(str, Enum):
    """持仓方向枚举."""

    LONG = Position.LONG
    SHORT = Position.SHORT
    NET = Position.NET


def position_targets(
    target: dict[str, float], held: set[str], forbidden_symbols: list[str], risk_symbols: list[str]
) -> dict[str, float]:
    """为持有但未指定目标的品种补零，并应用交易限制。"""
    planned = target.copy()
    for symbol in sorted(held):
        planned.setdefault(symbol, 0.0)
    return apply_symbol_controls(planned, forbidden_symbols, risk_symbols)


def apply_symbol_controls(
    target: dict[str, float], forbidden_symbols: list[str], risk_symbols: list[str]
) -> dict[str, float]:
    """按已匹配的合约名单过滤目标，禁投优先于风险归零。"""
    return {
        symbol: 0.0 if symbol in risk_symbols else weight
        for symbol, weight in target.items()
        if symbol not in forbidden_symbols
    }

"""期货渠道共享的开平意图翻译与今昨仓拆分。"""

import math
from dataclasses import dataclass
from typing import Any, cast

from axile.executor.models.unified_account_assets import Position, PositionDirection, UnifiedAccountAssets
from axile.executor.models.unified_order import OrderDirection


def is_close_intent(direction: OrderDirection, position_side: object) -> bool:
    """仅反向买卖表示平掉指定持仓侧；同向买卖表示开仓。"""
    if position_side not in (None, "LONG", "SHORT"):
        raise ValueError(f"不支持的 position_side: {position_side}")
    return (direction == OrderDirection.SELL and position_side == "LONG") or (
        direction == OrderDirection.BUY and position_side == "SHORT"
    )


def close_position_rows(
    symbol: str, direction: OrderDirection, assets: UnifiedAccountAssets
) -> list[tuple[float, float, float, float]]:
    """仅传入本合约待平方向的总仓、可用、今仓和昨仓。"""
    side = PositionDirection.LONG if direction == OrderDirection.SELL else PositionDirection.SHORT
    prefix = "long" if side == PositionDirection.LONG else "short"
    return [
        (
            p.volume,
            p.available_volume,
            float(p.extra.get(f"{prefix}_td", math.nan)),
            float(p.extra.get(f"{prefix}_yd", math.nan)),
        )
        for p in assets.positions
        if p.symbol == symbol and p.direction == side and p.volume > 0
    ]


def single_close_offset(plan: list[tuple[float, dict[str, object]]]) -> str:
    """单笔接口不能表达混合今昨仓；要求调用方通过分单接口提交。"""
    if len(plan) != 1:
        raise ValueError("平仓涉及今昨两类持仓，请先调用 plan_close_orders 拆单")
    return str(plan[0][1]["offset_flag"])


@dataclass(frozen=True)
class FuturesPosition:
    """可信快照中的实际多空持仓；今仓方向整体保护，防止中金所平今计费。"""

    long: int = 0
    short: int = 0
    long_today: int = 0
    short_today: int = 0

    @property
    def net(self) -> int:
        """实际净持仓。"""
        return self.long - self.short

    def targets(self, target: float, *, clear: bool = False) -> tuple[float, float]:
        """求满足保护条件和净仓目标的最小多空持仓。"""
        if clear:
            return 0, 0
        protected_long = self.long if self.long_today else 0
        protected_short = self.short if self.short_today else 0
        long = max(protected_long, target + protected_short)
        return long, long - target

    def legs(self, targets: tuple[float, float]) -> list[tuple[OrderDirection, float, str]]:
        """先平多余仓位，再补足缺少的方向。"""
        long, short = targets
        return [
            (direction, volume, offset)
            for direction, volume, offset in (
                (OrderDirection.SELL, self.long - long, "close"),
                (OrderDirection.BUY, self.short - short, "close"),
                (OrderDirection.BUY, long - self.long, "open"),
                (OrderDirection.SELL, short - self.short, "open"),
            )
            if volume > 0
        ]


def futures_position(symbol: str, assets: UnifiedAccountAssets, *, allow_frozen: bool = False) -> FuturesPosition:
    """聚合可信今昨仓；清仓可读取冻结持仓，发单仍按可平量校验。"""
    from axile.executor.models.unified_account_assets import is_degraded_snapshot_source

    if is_degraded_snapshot_source(assets.source):
        raise ValueError(f"{symbol}: 持仓快照尚未确认")
    totals = dict(long=0, short=0, long_today=0, short_today=0)
    for position in assets.positions:
        if position.symbol != symbol:
            continue
        side, total, today, _ = position_quantities(position)
        available = position.available_volume
        if not math.isfinite(available) or not 0 <= available <= total or int(available) != available:
            raise ValueError(f"{symbol}: 可用持仓数量无效")
        if not allow_frozen and available < total:
            raise ValueError(f"{symbol}: 持仓存在冻结量，拒绝规划锁仓或解锁")
        totals[side] += total
        totals[f"{side}_today"] += today
    return FuturesPosition(**totals)


def position_quantities(position: Position) -> tuple[str, int, int, int]:
    """校验单方向拆分；总量只采用统一持仓数量，昨仓表示当前剩余量。"""
    sides = {PositionDirection.LONG: "long", PositionDirection.SHORT: "short"}
    if position.direction not in sides:
        raise ValueError(f"{position.symbol}: CTP 持仓必须指定多空方向")
    side = sides[position.direction]

    def quantity(value: Any) -> int:
        if isinstance(value, bool) or not isinstance(value, (int, float)):
            raise ValueError(f"{position.symbol}: 持仓数量必须是非负整数")
        if not math.isfinite(value) or value < 0 or int(value) != value:
            raise ValueError(f"{position.symbol}: 持仓数量必须是非负整数")
        return int(value)

    def extra_quantity(*keys: str) -> int | None:
        values = [quantity(position.extra[key]) for key in keys if key in position.extra]
        if len(set(values)) > 1:
            raise ValueError(f"{position.symbol}: 持仓字段不一致 {keys}")
        return values[0] if values else None

    total = quantity(position.volume)
    reported_total = extra_quantity(f"{side}_total", f"{side}_position")
    today = extra_quantity(f"{side}_td", f"{side}_today_position")
    yesterday = extra_quantity(f"{side}_yd", f"{side}_yd_position")
    if reported_total is not None and reported_total != total:
        raise ValueError(f"{position.symbol}: 持仓总量与 volume 不一致")
    if today is None and yesterday is None:
        if total:
            raise ValueError(f"{position.symbol}: 缺少今昨持仓拆分")
        return side, 0, 0, 0
    if today is None:
        today = total - cast(int, yesterday)
    if yesterday is None:
        yesterday = total - today
    if today < 0 or yesterday < 0 or today + yesterday != total:
        raise ValueError(f"{position.symbol}: 今昨持仓与总量不一致")
    return side, total, today, yesterday


def validate_futures_order(
    symbol: str,
    direction: OrderDirection,
    volume: float,
    assets: UnifiedAccountAssets,
    *,
    offset: str,
    protect_today: bool,
) -> None:
    """发送前复核实际库存；计划解锁时不能因新出现的今仓改成锁仓。"""
    position = futures_position(symbol, assets, allow_frozen=offset == "close")
    if offset == "open":
        return
    today = position.long_today if direction == OrderDirection.SELL else position.short_today
    side = PositionDirection.LONG if direction == OrderDirection.SELL else PositionDirection.SHORT
    available = sum(p.available_volume for p in assets.positions if p.symbol == symbol and p.direction == side)
    if protect_today and today:
        raise ValueError(f"{symbol}: 待平方向出现今仓，停止解锁并等待重新规划")
    if volume > available:
        raise ValueError(f"{symbol}: 平仓量超过可用持仓")

"""从已启动的 GM 数据上下文读取竞价定价资料。"""

from __future__ import annotations

from datetime import date
from decimal import ROUND_CEILING, ROUND_FLOOR, Decimal, InvalidOperation
from typing import Any

from axile.brokers.gm.reference import daily_instrument


class ReferenceUnavailable(ValueError):
    """数据不足以支持本轮竞价；不使用替代价格。"""


def positive_decimal(value: object, name: str) -> Decimal:
    """拒绝缺失、布尔值、非有限值及非正数。"""
    try:
        result = Decimal(str(value))
    except (InvalidOperation, ValueError) as exc:
        raise ReferenceUnavailable(f"{name}不是有效数值") from exc
    if not result.is_finite() or result <= 0:
        raise ReferenceUnavailable(f"{name}必须是有限正数")
    return result


def load_percent_limit(
    symbol: str, trading_day: date, offset_pct: float, *, buy: bool, api: Any = None
) -> tuple[Decimal, dict[str, object]]:
    """用 GM 当日昨收基准计算限价，并按报价单位和涨跌停价收紧。"""
    try:
        today = daily_instrument(symbol, trading_day, api)
    except ValueError as exc:
        raise ReferenceUnavailable(str(exc)) from exc
    if today.get("sec_type") not in (1, 2):
        raise ReferenceUnavailable("竞价仅支持股票和基金")
    if today.get("is_suspended") not in (False, 0):
        raise ReferenceUnavailable("当日停牌或停牌状态未知")
    previous_close = positive_decimal(today.get("pre_close"), "当日昨收基准")
    tick = positive_decimal(today.get("price_tick"), "当日最小报价单位")
    lower = positive_decimal(today.get("lower_limit"), "跌停价")
    upper = positive_decimal(today.get("upper_limit"), "涨停价")
    if lower >= upper:
        raise ReferenceUnavailable("当日价格边界无效")
    offset = Decimal(str(offset_pct)) / 100
    multiplier = 1 + offset if buy else 1 - offset
    rounding = ROUND_FLOOR if buy else ROUND_CEILING
    price = (previous_close * multiplier / tick).to_integral_value(rounding=rounding) * tick
    return min(upper, max(lower, price)), {"previous_close": str(previous_close), "offset_pct": offset_pct}

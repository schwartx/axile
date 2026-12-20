"""单笔委托数量限制，解析渠道规格并在 SDK 边界校验。"""

from __future__ import annotations

from typing import Any

from axile.executor.channel_fields import field_value
from axile.executor.constants.trading import OrderType


def _as_positive_int(value: object, *, field: str) -> int | None:
    """把上限/下限字段解析为正整数；缺失或非正返回 None，非法则报错。"""
    if value is None:
        return None
    if isinstance(value, bool):
        raise ValueError(f"{field}: 数量限制不能是布尔值")
    if isinstance(value, float) and not value.is_integer():
        raise ValueError(f"{field}: 数量限制必须是正整数")
    try:
        number = int(value)  # type: ignore[arg-type]
    except (TypeError, ValueError) as exc:
        raise ValueError(f"{field}: 数量限制必须是正整数") from exc
    if number <= 0:
        return None
    return number


def contract_volume_bounds(instrument: object | None, order_type: OrderType | str) -> tuple[int | None, int | None]:
    """按订单类型读取合约最小/最大单笔数量。

    Returns
    -------
    tuple[int | None, int | None]
        ``(min_volume, max_volume)``；未配置的一侧为 ``None``。
    """
    if instrument is None:
        return None, None
    if order_type == OrderType.MARKET:
        min_name, max_name = "MinMarketOrderVolume", "MaxMarketOrderVolume"
    else:
        min_name, max_name = "MinLimitOrderVolume", "MaxLimitOrderVolume"
    minimum = _as_positive_int(field_value(instrument, min_name, None), field=min_name)
    maximum = _as_positive_int(field_value(instrument, max_name, None), field=max_name)
    if minimum is not None and maximum is not None and minimum > maximum:
        raise ValueError(f"合约数量限制冲突: {min_name}={minimum} > {max_name}={maximum}")
    return minimum, maximum


def user_max_single_order_size(trade_rule: dict[str, Any] | None) -> int | None:
    """读取用户 ``max_single_order_size``；未设置返回 None。"""
    if trade_rule is None:
        return None
    if not isinstance(trade_rule, dict):
        raise ValueError("trade_rule 必须是字典")
    return _as_positive_int(trade_rule.get("max_single_order_size"), field="max_single_order_size")


def effective_max_order_volume(
    instrument: object | None,
    order_type: OrderType | str,
    trade_rule: dict[str, Any] | None = None,
) -> tuple[int | None, int | None]:
    """合并合约与用户限制，返回 ``(min_volume, max_volume)``。

    用户上限与合约上限同时存在时取更严（更小）的最大值；任一侧缺失则忽略该侧。
    """
    from axile.server._native import _trading

    bounds = contract_volume_bounds(instrument, order_type)
    cap = user_max_single_order_size(trade_rule)
    return bounds if cap is None else _trading.volume_bounds(bounds, cap)


def is_positive_integer_volume(volume: object) -> bool:
    """数量接受正整数和整数值浮点数。"""
    return isinstance(volume, int | float) and not isinstance(volume, bool) and volume > 0 and volume.is_integer()


def ensure_order_volume_allowed(
    volume: float,
    *,
    instrument: object | None,
    order_type: OrderType | str,
    trade_rule: dict[str, Any] | None = None,
) -> int:
    """在原生发单前校验单笔数量，通过则返回 int(volume)。"""
    if not is_positive_integer_volume(volume):
        raise ValueError("CTP 下单数量必须为正整数")
    lots = int(volume)
    minimum, maximum = effective_max_order_volume(instrument, order_type, trade_rule)
    if minimum is not None and lots < minimum:
        raise ValueError(f"CTP 下单数量 {lots} 低于合约最小数量 {minimum}")
    if maximum is not None and lots > maximum:
        raise ValueError(f"CTP 下单数量 {lots} 超过单笔上限 {maximum}")
    return lots


__all__ = [
    "contract_volume_bounds",
    "effective_max_order_volume",
    "ensure_order_volume_allowed",
    "is_positive_integer_volume",
    "user_max_single_order_size",
]

"""计算持仓可平量并提取原生展示字段。"""

from __future__ import annotations

import math
from collections.abc import Mapping
from datetime import date, datetime


def closeable_volume(volume: float, frozen: float) -> float:
    """扣除已冻结的平仓量。"""
    return max(0.0, volume - frozen)


def native_number(value: object) -> float | None:
    """保留有限数值和真实零，过滤空值、布尔值及 CTP 无效数值哨兵。"""
    if not isinstance(value, (int, float, str)) or isinstance(value, bool) or value == "":
        return None
    try:
        number = float(value)
    except (TypeError, ValueError, OverflowError):
        return None
    return number if math.isfinite(number) and abs(number) < 1.7976931348623157e308 else None


def native_text(value: object) -> str | None:
    """只接受原生文本或日期，不展开未知对象。"""
    if isinstance(value, (datetime, date)):
        return value.isoformat()
    return value if isinstance(value, str) and value else None


def field_float(row: Mapping, name: str) -> float:
    """无有效值时按零处理，仅用于不区分缺失与零的字段。"""
    return native_number(row.get(name)) or 0.0


def is_positive_integer_volume(volume: object) -> bool:
    """数量接受正整数和整数值浮点数。"""
    return isinstance(volume, int | float) and not isinstance(volume, bool) and volume > 0 and volume.is_integer()

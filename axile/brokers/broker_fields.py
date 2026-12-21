"""读取交易接口字典或 SDK 对象字段，数值转换失败时返回零。"""

import math
from typing import Any


def field_value(row: object, name: str, default: Any = "") -> Any:
    """按字段名读取字典键或对象属性，缺失时返回默认值。"""
    if isinstance(row, dict):
        return row.get(name, default)
    return getattr(row, name, default)


def field_float(row: object, name: str) -> float:
    """读取有限浮点数，缺失、格式错误或非有限时返回零。"""
    try:
        value = float(field_value(row, name, 0) or 0)
    except (TypeError, ValueError):
        return 0.0
    return value if math.isfinite(value) else 0.0


def is_positive_integer_volume(volume: object) -> bool:
    """数量接受正整数和整数值浮点数。"""
    return isinstance(volume, int | float) and not isinstance(volume, bool) and volume > 0 and volume.is_integer()

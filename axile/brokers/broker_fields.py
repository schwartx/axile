"""交易接口的数量与数值转换。"""

from collections.abc import Mapping

from axile.brokers.position_attributes import native_number


def field_float(row: Mapping, name: str) -> float:
    """无有效值时按零处理，仅用于不区分缺失与零的字段。"""
    return native_number(row.get(name)) or 0.0


def is_positive_integer_volume(volume: object) -> bool:
    """数量接受正整数和整数值浮点数。"""
    return isinstance(volume, int | float) and not isinstance(volume, bool) and volume > 0 and volume.is_integer()

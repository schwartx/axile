"""沿用原有渠道接口，字段编码和解码由原生账本完成。"""

from datetime import UTC

from axile.executor.models.value_conversion import PriceValueConversion
from axile.server._native._trading import _decode_conversion, conversion, decode_index, index_row

__all__ = ["conversion", "decode_conversion", "decode_index", "index_row", "observed_at"]


def observed_at() -> str:
    """读取当前注入的时钟。"""
    from axile.executor.algorithms.utils.clock import clock_now_iso

    return clock_now_iso(tz=UTC)


def decode_conversion(value: tuple | None) -> PriceValueConversion | None:
    """恢复公开的换算证据类型。"""
    fields = _decode_conversion(value)
    return None if fields is None else PriceValueConversion(**fields)

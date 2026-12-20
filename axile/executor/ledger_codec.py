"""沿用原有渠道接口，字段编码和解码由原生账本完成。"""

from datetime import UTC

from axile.server._native._trading import conversion, decode_conversion, decode_index, index_row

__all__ = ["conversion", "decode_conversion", "decode_index", "index_row", "observed_at"]


def observed_at() -> str:
    """读取当前注入的时钟。"""
    from axile.executor.algorithms.utils.clock import clock_now_iso

    return clock_now_iso(tz=UTC)

"""原生账本的渠道扩展字段编解码。"""

from datetime import UTC
from typing import cast

import msgspec

from axile.executor.models.value_conversion import PriceValueConversion


def _channel_field(value: object) -> str:
    if isinstance(value, str):
        return str(value)
    raise TypeError(f"账本不支持扩展字段 {type(value).__name__}")


def encode_fields(fields: object) -> str:
    """序列化渠道扩展信息，保留字符串子类的原值。"""
    return msgspec.json.encode(fields, enc_hook=_channel_field).decode()


def observed_at() -> str:
    """仅在渠道未提供时间时读取当前注入的时钟。"""
    from axile.executor.algorithms.utils.clock import clock_now_iso

    return clock_now_iso(tz=UTC)


_INDEX_FIELDS = ("symbol", "index", "ask_rate", "time_ms", "received_at", "source", "valuation_type", "assumed_at")


def index_row(index: dict) -> tuple:
    """提取渠道确认的资产指数观测。"""
    return tuple(index[key] for key in _INDEX_FIELDS)


def decode_index(row: tuple) -> dict:
    """按原字段名公开资产指数。"""
    return dict(zip(_INDEX_FIELDS, row, strict=True))


def conversion(value: PriceValueConversion | None) -> tuple | None:
    """冻结成交计价所使用的汇率及指数来源。"""
    if value is None:
        return None
    ref = value.reference
    indices = None
    if ref:
        # 历史记录按计价币命名基准指数；新记录统一使用 base_index。
        base_key = "base_index" if "base_index" in ref else f"{value.value_currency.lower()}_index"
        indices = (
            index_row(cast("dict", ref["quote_index"])),
            index_row(cast("dict", ref[base_key])),
            ref["generation"],
        )
    return value.price_currency, value.value_currency, value.rate, indices


def decode_conversion(value: tuple | None) -> PriceValueConversion | None:
    """读取委托或成交所引用的换算证据。"""
    if value is None:
        return None
    price, currency, rate, indices = value
    reference = {}
    if indices:
        quote, base, generation = indices
        reference = {"quote_index": decode_index(quote), "base_index": decode_index(base), "generation": generation}
    return PriceValueConversion(price_currency=price, value_currency=currency, rate=rate, reference=reference)

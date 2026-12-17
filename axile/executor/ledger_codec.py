"""原生账本的渠道扩展字段编解码。"""

from copy import deepcopy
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


# 只有渠道允许公开的原始标量能进入前端，不能透传 SDK 账户和认证对象。
_ORDER_FIELDS = {
    "hedge_flag",
    "native_order_type",
    "original_order_type",
    "time_condition",
    "gtd_date",
    "volume_condition",
    "contingent_condition",
    "submit_status",
    "active_time",
    "suspend_time",
    "native_update_time",
    "cancel_time",
    "order_local_id",
    "force_close_reason",
    "exchange_order_id",
    "ex_ord_id",
    "offset_leg2",
    "order_business",
    "order_style",
    "order_duration",
    "order_qualifier",
    "ord_rej_reason",
    "algo_order_id",
    "time_in_force",
    "price_match",
    "self_trade_prevention_mode",
    "working_type",
    "good_till_date",
    "min_volume",
    "stop_price",
    "filled_amount",
    "value",
    "percent",
    "target_volume",
    "target_value",
    "target_percent",
    "cum_quote",
    "activate_price",
    "price_rate",
    "is_online",
    "is_dead",
    "is_error",
    "reduce_only",
    "close_position",
    "price_protect",
    "tq_symbol",
    "cl_ord_id",
    "status_msg",
    "ord_rej_reason_detail",
    "error_msg",
    "cancel_reason",
}
_TRADE_FIELDS = {
    "order_ref",
    "event_date",
    "event_clock",
    "tq_symbol",
    "gm_symbol",
    "cl_ord_id",
    "exchange_order_id",
    "execution_type",
    "order_status",
    "exchange_trade_id",
    "amount",
    "cost",
    "realized_pnl",
    "is_maker",
}


def observed_at() -> str:
    """仅在渠道未提供时间时读取当前注入的时钟。"""
    from axile.executor.algorithms.utils.clock import clock_now_iso

    return clock_now_iso(tz=UTC)


def channel_fields(
    kind: str, raw: str, native_symbol: str, exchange_order_id: str, extra: dict | None, attributes: dict | None
) -> tuple[dict, str]:
    """隔离渠道回调的私有上下文，账本只接收展示白名单中的标量。"""
    extra = {**(extra or {}), **(attributes or {})}
    if any(value is not None and not isinstance(value, (str, int, float, bytes)) for value in extra.values()):
        extra = deepcopy(extra)
    if raw:
        return extra, raw
    names = _ORDER_FIELDS if kind == "order" else _TRADE_FIELDS
    row = {}
    for fields in (extra.get(f"raw_{kind}_data"), extra):
        if isinstance(fields, dict):
            for key, value in fields.items():
                if key in names and isinstance(value, (str, int, float, bool)):
                    row[key] = value
    if exchange_order_id:
        row["exchange_order_id"] = exchange_order_id
    if native_symbol:
        row["tq_symbol"] = native_symbol
    return extra, encode_fields(row) if row else ""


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
    indices = (
        (index_row(cast("dict", ref["quote_index"])), index_row(cast("dict", ref["usdt_index"])), ref["generation"])
        if ref
        else None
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
        reference = {"quote_index": decode_index(quote), "usdt_index": decode_index(base), "generation": generation}
    return PriceValueConversion(price_currency=price, value_currency=currency, rate=rate, reference=reference)

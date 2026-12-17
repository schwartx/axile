"""原生账本的渠道扩展字段编解码。"""

from typing import cast

import msgspec

from axile.executor.models.unified_order import OrderDirection, OrderType, TradeRecord, UnifiedOrder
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


def _public_raw(record: UnifiedOrder | TradeRecord, source: str, names: set[str]) -> str:
    if record.raw:
        return record.raw
    extra = record.extra
    row = {}
    for fields in (extra.get(source), extra):
        if isinstance(fields, dict):
            for key, value in fields.items():
                if key in names and isinstance(value, (str, int, float, bool)):
                    row[key] = value
    if record.exchange_order_id:
        row["exchange_order_id"] = record.exchange_order_id
    if record.native_symbol:
        row["tq_symbol"] = record.native_symbol
    return encode_fields(row) if row else ""


def order_raw(order: UnifiedOrder) -> str:
    return _public_raw(order, "raw_order_data", _ORDER_FIELDS)


_INDEX_FIELDS = ("symbol", "index", "ask_rate", "time_ms", "received_at", "source", "valuation_type", "assumed_at")


def index_row(index: dict) -> tuple:
    return tuple(index[key] for key in _INDEX_FIELDS)


def decode_index(row: tuple) -> dict:
    return dict(zip(_INDEX_FIELDS, row, strict=True))


def _conversion(record: UnifiedOrder | TradeRecord) -> tuple | None:
    value = record.value_conversion
    if value is None:
        return None
    ref = value.reference
    indices = (
        (index_row(cast("dict", ref["quote_index"])), index_row(cast("dict", ref["usdt_index"])), ref["generation"])
        if ref
        else None
    )
    return value.price_currency, value.value_currency, value.rate, indices


def _decode_conversion(value: tuple | None) -> PriceValueConversion | None:
    if value is None:
        return None
    price, currency, rate, indices = value
    reference = {}
    if indices:
        quote, base, generation = indices
        reference = {"quote_index": decode_index(quote), "usdt_index": decode_index(base), "generation": generation}
    return PriceValueConversion(price_currency=price, value_currency=currency, rate=rate, reference=reference)


def order_row(order: UnifiedOrder) -> tuple:
    """将渠道委托编码为账本输入。"""
    fields = (
        order.direction,
        order.order_type,
        order.volume,
        order.price,
        order.status,
        order.filled_volume,
        order.avg_price,
        order.create_time,
        order.update_time,
    )
    info = (
        order_raw(order),
        _conversion(order),
        order.trading_day,
        order.exchange_id,
        order.offset,
        order.ctp_key,
        order.avg_from_trades,
        order.client_order_id,
        order.position_side,
        order.last_msg,
    )
    return (order.symbol, order.order_id), fields, info


def decode_order(row: tuple, execution_id: str | None = None) -> UnifiedOrder:
    """将账本委托投影为渠道模型。"""
    (symbol, order_id), fields, extension = row
    direction, kind, volume, price, status, filled, avg, created, updated = fields
    raw, conversion, day, exchange, offset, ctp, derived, client, side, message = extension
    return UnifiedOrder(
        execution_id=execution_id,
        raw=raw,
        trading_day=day,
        exchange_id=exchange,
        offset=offset,
        ctp_key=ctp,
        avg_from_trades=derived,
        client_order_id=client,
        position_side=side,
        last_msg=message,
        symbol=symbol,
        order_id=order_id,
        direction=OrderDirection(direction),
        order_type=OrderType(kind),
        volume=volume,
        price=price,
        status=status,
        filled_volume=filled,
        avg_price=avg,
        create_time=created,
        update_time=updated,
        value_conversion=_decode_conversion(conversion),
    )


def trade_key(trade: TradeRecord) -> tuple:
    """按合约、交易日、交易所和成交号标识逐笔。"""
    return (
        trade.symbol,
        trade.trading_day,
        trade.exchange_id,
        trade.trade_id,
    )


def trade_row(trade: TradeRecord) -> tuple:
    """将渠道成交编码为账本输入。"""
    key = trade_key(trade)
    fields = trade.order_id, trade.trade_time, trade.trade_volume, trade.trade_price, trade.trade_value
    info = (
        _public_raw(trade, "raw_trade_data", _TRADE_FIELDS),
        _conversion(trade),
        trade.direction,
        trade.offset,
        trade.position_side,
        trade.timestamp,
        trade.client_order_id,
        trade.commission,
        trade.commission_asset,
        trade.hedge_flag,
        trade.order_sys_id,
        trade.offset_flag,
    )
    return key, fields, info


def decode_trade(row: tuple) -> TradeRecord:
    """将账本成交投影为渠道模型。"""
    key, (order_id, time, volume, price, value), extension = row
    raw, conversion, direction, offset, side, timestamp, client, fee, currency, hedge, sys_id, flag = extension
    return TradeRecord(
        offset_flag=flag,
        hedge_flag=hedge,
        order_sys_id=sys_id,
        raw=raw,
        direction=direction,
        offset=offset,
        position_side=side,
        timestamp=timestamp,
        trading_day=key[1],
        exchange_id=key[2],
        client_order_id=client,
        commission=fee,
        commission_asset=currency,
        symbol=key[0],
        trade_id=key[3],
        order_id=order_id,
        trade_time=time,
        trade_volume=volume,
        trade_price=price,
        trade_value=value,
        value_conversion=_decode_conversion(conversion),
    )

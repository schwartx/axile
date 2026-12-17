"""原生账本的渠道扩展字段编解码。"""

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


def _extra(record: UnifiedOrder | TradeRecord) -> tuple[str, str | None]:
    return encode_fields(record.extra), encode_fields(record.value_conversion) if record.value_conversion else None


def _decode_extra(extension: tuple[str, str | None]) -> tuple[dict, PriceValueConversion | None]:
    raw, conversion = extension
    return msgspec.json.decode(raw), msgspec.json.decode(conversion, type=PriceValueConversion) if conversion else None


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
    return (order.symbol, order.order_id), fields, _extra(order)


def decode_order(row: tuple, execution_id: str | None = None) -> UnifiedOrder:
    """将账本委托投影为渠道模型。"""
    (symbol, order_id), fields, extension = row
    direction, kind, volume, price, status, filled, avg, created, updated = fields
    extra, conversion = _decode_extra(extension)
    if execution_id:
        extra["execution_id"] = execution_id
    return UnifiedOrder(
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
        extra=extra,
        value_conversion=conversion,
    )


def trade_key(trade: TradeRecord) -> tuple:
    """按合约、交易日、交易所和成交号标识逐笔。"""
    return (
        trade.symbol,
        str(trade.extra.get("trading_day", "")),
        str(trade.extra.get("exchange_id", "")),
        trade.trade_id,
    )


def trade_row(trade: TradeRecord) -> tuple:
    """将渠道成交编码为账本输入。"""
    key = trade_key(trade)
    fields = trade.order_id, trade.trade_time, trade.trade_volume, trade.trade_price, trade.trade_value
    return key, fields, _extra(trade)


def decode_trade(row: tuple) -> TradeRecord:
    """将账本成交投影为渠道模型。"""
    key, (order_id, time, volume, price, value), extension = row
    extra, conversion = _decode_extra(extension)
    return TradeRecord(
        symbol=key[0],
        trade_id=key[3],
        order_id=order_id,
        trade_time=time,
        trade_volume=volume,
        trade_price=price,
        trade_value=value,
        extra=extra,
        value_conversion=conversion,
    )

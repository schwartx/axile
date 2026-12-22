"""TqSdk 快照到 Axile 统一模型的纯转换函数."""

from __future__ import annotations

from collections.abc import Mapping
from datetime import UTC, datetime

from axile.algorithms.utils.clock import SCHEDULER_TIMEZONE, clock_now
from axile.brokers.broker_fields import field_float as _float
from axile.brokers.position_attributes import closeable_volume, native_number, native_position_attributes
from axile.shared._native import _trading
from axile.shared._native._core import tq_to_axile
from axile.shared.china_futures import fill_offset
from axile.shared.constants.trading import OrderType, PositionDirection
from axile.shared.serialization import encode_fields


def _iso_from_nano(nanos: int) -> str:
    try:
        return datetime.fromtimestamp(nanos / 1_000_000_000, UTC).isoformat() if nanos > 0 else ""
    except (TypeError, ValueError, OSError, OverflowError):
        return ""


def _quote_time(value: str | int) -> tuple[str, int]:
    if isinstance(value, int):
        return _iso_from_nano(value), value // 1_000_000
    try:
        parsed = datetime.fromisoformat(value)
        if parsed.tzinfo is None:
            parsed = parsed.replace(tzinfo=SCHEDULER_TIMEZONE)
        return parsed.isoformat(), int(parsed.timestamp() * 1000)
    except (TypeError, ValueError, OverflowError, OSError):
        return "", 0


def _native_code(row: Mapping) -> tuple[str, str]:
    exchange = row.get("exchange_id") or ""
    local = row.get("instrument_id") or row.get("symbol") or ""
    return exchange, f"{exchange}.{local}" if exchange and not local.startswith(f"{exchange}.") else local


def to_price_data(row: Mapping) -> _trading.PriceData:
    """转换天勤行情快照."""
    exchange, full_symbol = _native_code(row)
    update_time, timestamp = _quote_time(row.get("datetime", ""))
    volume = native_number(row.get("volume"))
    return _trading.PriceData(
        symbol=tq_to_axile(full_symbol),
        last_price=_float(row, "last_price"),
        bids=[
            (price, _float(row, f"bid_volume{level}"))
            for level in range(1, 6)
            if (price := _float(row, f"bid_price{level}")) > 0
        ],
        asks=[
            (price, _float(row, f"ask_volume{level}"))
            for level in range(1, 6)
            if (price := _float(row, f"ask_price{level}")) > 0
        ],
        volume=volume if volume is not None else 0.0,
        turnover=_float(row, "amount"),
        timestamp=timestamp,
        received_at=clock_now().timestamp(),
        update_time=update_time,
        volume_is_cumulative=True,
        volume_known=volume is not None,
        native_symbol=full_symbol,
        exchange_id=exchange,
        source="tq.subscription",
        time_basis="exchange",
        price_tick=_float(row, "price_tick"),
        volume_multiple=max(0.0, _float(row, "volume_multiple")) or None,
        upper_limit_price=max(0.0, _float(row, "upper_limit")),
        lower_limit_price=max(0.0, _float(row, "lower_limit")),
        pre_settlement_price=max(0.0, _float(row, "pre_settlement")) or None,
    )


def _order_status(row: Mapping, filled: float, volume: float) -> str:
    error = row.get("is_error")
    if error is True:
        return _trading.OrderStatus.REJECTED
    status = row.get("status") or ""
    if status == "ALIVE":
        return _trading.OrderStatus.PARTIALLY_FILLED if filled else _trading.OrderStatus.PENDING
    if status != "FINISHED":
        return _trading.OrderStatus.UNKNOWN
    if filled >= volume > 0:
        return _trading.OrderStatus.FILLED
    message = row.get("last_msg") or ""
    if error is None and any(word in message for word in ("拒绝", "失败", "错误", "不合法")):
        return _trading.OrderStatus.REJECTED
    return _trading.OrderStatus.CANCELED


def to_order(row: Mapping) -> _trading.Order:
    """转换天勤订单快照."""
    exchange, full_symbol = _native_code(row)
    volume = _float(row, "volume_orign")
    filled = max(0.0, volume - _float(row, "volume_left"))
    price_type = row.get("price_type")
    return _trading.Order(
        order_id=row.get("order_id") or "",
        symbol=tq_to_axile(full_symbol),
        direction=row.get("direction"),
        order_type=OrderType.MARKET.value if price_type in ("ANY", "BEST", "FIVELEVEL") else price_type,
        volume=volume,
        price=_float(row, "limit_price"),
        status=_order_status(row, filled, volume),
        filled_volume=filled,
        avg_price=_float(row, "trade_price"),
        create_time=_iso_from_nano(row.get("insert_date_time", 0)),
        exchange_id=exchange,
        offset=row.get("offset") or "",
        last_msg=row.get("last_msg") or "",
        exchange_order_id=row.get("exchange_order_id") or "",
        native_symbol=full_symbol,
        raw=encode_fields(
            {
                key: row.get(key)
                for key in ("time_condition", "volume_condition", "offset_leg2", "is_online", "is_dead", "is_error")
            }
        ),
    )


def to_trade(row: Mapping) -> _trading.Trade:
    """转换天勤成交快照."""
    exchange, full_symbol = _native_code(row)
    commission = native_number(row.get("commission"))
    return _trading.Trade(
        trade_id=row.get("trade_id") or row.get("exchange_trade_id") or "",
        symbol=tq_to_axile(full_symbol),
        order_id=row.get("order_id") or "",
        trade_time=_iso_from_nano(row.get("trade_date_time", 0)),
        trade_volume=_float(row, "volume"),
        trade_price=_float(row, "price"),
        exchange_id=exchange,
        direction=row.get("direction") or "",
        offset=fill_offset(exchange, row.get("offset") or ""),
        native_symbol=full_symbol,
        commission=commission,
        commission_asset="CNY" if commission is not None else "",
        raw=encode_fields({"exchange_trade_id": row.get("exchange_trade_id") or ""}),
    )


def has_position(row: Mapping | None) -> bool:
    """多空对锁的净仓为零，两侧仍然需要估值。"""
    return row is not None and any(
        float(row.get(name, 0) or 0) != 0
        for name in ("pos_long_today", "pos_long_his", "pos_short_today", "pos_short_his")
    )


def to_positions(
    position_rows: Mapping[str, Mapping],
    quotes: dict[str, _trading.PriceData],
    multipliers: dict[str, float],
) -> list[_trading.Position]:
    """按最新成交价分别计算多空持仓货值。"""
    positions: list[_trading.Position] = []
    for full_symbol, row in position_rows.items():
        symbol = tq_to_axile(full_symbol)
        quote = quotes.get(full_symbol)
        price = quote.last_price if quote is not None and quote.last_price > 0 else None
        multiplier = multipliers.get(full_symbol)
        for direction, side in ((PositionDirection.LONG, "long"), (PositionDirection.SHORT, "short")):
            today = _float(row, f"pos_{side}_today")
            total = today + _float(row, f"pos_{side}_his")
            if not total:
                continue
            attrs = _position_attributes(row, side)
            frozen = float(attrs.get("frozen", 0.0))
            value = _trading.Position.notional(total, price, multiplier)
            positions.append(
                _trading.Position(
                    symbol=symbol,
                    volume=total,
                    available_volume=closeable_volume(total, frozen),
                    market_value=value,
                    direction=direction,
                    avg_price=attrs.get("position_price"),
                    today_volume=today,
                    frozen=frozen,
                    position_cost=attrs.get("position_cost"),
                    position_profit=attrs.get("position_profit"),
                    native_symbol=full_symbol,
                    exchange_id=str(attrs.get("exchange_id") or ""),
                    last_price=price,
                    volume_multiple=multiplier,
                    raw=encode_fields(
                        {
                            "position_attributes": attrs,
                            "market_value_provenance": _valuation_provenance(quote, price, multiplier, value),
                        }
                    ),
                )
            )
    return positions


def _position_attributes(row: Mapping, side: str) -> dict[str, float | str]:
    """保留本方向原生价格、盈亏和保证金；未知值不补零。"""
    return native_position_attributes(
        row,
        {
            "today_volume": f"pos_{side}_today",
            "yesterday_volume": f"pos_{side}_his",
            "open_price": f"open_price_{side}",
            "position_price": f"position_price_{side}",
            "open_cost": f"open_cost_{side}",
            "position_cost": f"position_cost_{side}",
            "float_profit": f"float_profit_{side}",
            "position_profit": f"position_profit_{side}",
            "margin": f"margin_{side}",
            "frozen": f"volume_{side}_frozen",
            "frozen_today": f"volume_{side}_frozen_today",
            "frozen_yesterday": f"volume_{side}_frozen_his",
            "option_market_value": f"market_value_{side}",
        },
        {"exchange_id": "exchange_id", "native_symbol": "instrument_id"},
    )


def _valuation_provenance(
    quote: _trading.PriceData | None, price: float | None, multiplier: float | None, value: float | None
) -> dict[str, object]:
    fields = {"price": price, "multiplier": multiplier, "quote_time": quote.update_time if quote is not None else None}
    if value is None:
        if quote is None:
            reason = "missing_quote"
        elif price is None:
            reason = "invalid_price"
        elif multiplier is None:
            reason = "invalid_multiplier"
        else:
            reason = "calculation_overflow"
        return {**fields, "source": "unavailable", "reason": reason}
    stale = quote is None or quote.timestamp <= 0 or clock_now().timestamp() - quote.timestamp / 1000 > 300
    return {**fields, "source": "tq_last_price", "price_status": "reference" if stale else "latest"}


__all__ = ["has_position", "to_order", "to_positions", "to_price_data", "to_trade"]

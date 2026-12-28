"""GM 执行器共享的转换与状态辅助."""

from __future__ import annotations

import hashlib
import json
import math
import re
from datetime import datetime
from enum import IntEnum
from typing import Any

from gm.api import (  # type: ignore  # pyright: ignore[reportUnknownVariableType]
    ExecType_Trade,
    OrderSide_Buy,
    OrderSide_Sell,
    OrderType_AHT,
    OrderType_Limit,
    OrderType_Limit_FAK,
    OrderType_Limit_FOK,
    OrderType_Market,
)

from axile.brokers.python.fields import native_number
from axile.shared._native._core import gm_to_axile
from axile.shared._native._trading import Order, PriceData, Trade
from axile.shared.constants import OrderStatus
from axile.shared.constants.trading import OrderDirection, OrderType
from axile.trace import bind as bind_trace

trace = bind_trace(__file__)


def from_gm_price(tick: dict[str, Any], *, source: str = "") -> PriceData:
    """保留柜台原始成交价和盘口。"""
    bid_prices: list[Any] = tick["bid_price"] if tick["bid_price"] else []
    ask_prices: list[Any] = tick["ask_price"] if tick["ask_price"] else []
    bid_volumes: list[Any] = tick["bid_volume"] if tick["bid_volume"] else []
    ask_volumes: list[Any] = tick["ask_volume"] if tick["ask_volume"] else []
    gm_symbol = str(tick["symbol"])
    volume = native_number(tick.get("volume"))
    return PriceData(
        symbol=gm_to_axile(gm_symbol),
        last_price=float(tick["price"]),
        bids=[(float(price), float(quantity)) for price, quantity in zip(bid_prices, bid_volumes) if float(price) > 0],
        asks=[(float(price), float(quantity)) for price, quantity in zip(ask_prices, ask_volumes) if float(price) > 0],
        volume=volume if volume is not None else 0.0,
        turnover=0.0,
        timestamp=tick["timestamp"],
        update_time=tick["dt"],
        native_symbol=gm_symbol,
        source=source,
        time_basis="exchange" if source else "",
        volume_known=volume is not None,
    )


def from_gm_current(tick: dict[str, Any]) -> PriceData:
    """将 current 快照转换为与订阅一致的价量格式。"""
    created = tick["created_at"]
    quotes = tick.get("quotes", [])
    data = {
        "symbol": tick.get("symbol", "UNKNOWN"),
        "dt": created.strftime("%Y-%m-%d %H:%M:%S.%f")[:-3],
        "timestamp": int(created.timestamp() * 1000),
        "price": tick["price"],
        "volume": tick.get("last_volume"),
    }
    for side in ("bid", "ask"):
        levels = [(quote[f"{side}_p"], quote.get(f"{side}_v", 0)) for quote in quotes if quote.get(f"{side}_p", 0) > 0]
        data[f"{side}_price"] = [price for price, _ in levels]
        data[f"{side}_volume"] = [volume for _, volume in levels]
    return from_gm_price(data, source="gm.current")


def convert_gm_side_to_direction(side: int) -> OrderDirection:
    """将 GM 买卖方向转换为统一方向枚举."""
    if side == OrderSide_Buy:
        return OrderDirection.BUY
    if side == OrderSide_Sell:
        return OrderDirection.SELL
    return OrderDirection.BUY


_PRICED_TYPES = {
    OrderType_Limit: "LIMIT",
    OrderType_Limit_FAK: "LIMIT_FAK",
    OrderType_Limit_FOK: "LIMIT_FOK",
    OrderType_AHT: "AHT",
}


def convert_gm_order_type_to_type(order_type: int) -> OrderType:
    """按委托价格约束分类，成交条件单独保留。"""
    if order_type in _PRICED_TYPES:
        return OrderType.LIMIT
    if order_type == OrderType_Market or order_type in range(20, 29):
        return OrderType.MARKET
    return OrderType.UNKNOWN


def _order_fields(order: dict[str, Any]) -> dict[str, str]:
    """仅传递由柜台明确提供的展示字段。"""
    kind = order.get("order_type")
    fields = {
        "display.native_order_type": _PRICED_TYPES.get(kind, f"GM_{kind}" if isinstance(kind, int) else "UNKNOWN")
    }
    for key in ("filled_amount", "order_business", "ord_rej_reason"):
        value = native_number(order.get(key))
        if value is not None:
            fields[f"display.{key}"] = str(int(value)) if value.is_integer() else str(value)
    return fields


def _rejection(order: dict[str, Any]) -> str:
    """拒单说明只保留短文本，屏蔽账户标识与凭据。"""
    detail = order.get("ord_rej_reason_detail")
    if order.get("status") != 8 or not isinstance(detail, str):
        return ""
    message = " ".join(detail.split())
    if re.search(r"(?i)password|token|secret|authorization|密码|密钥", message):
        return "拒单详情含敏感信息，请在柜台核对"
    account = str(order.get("account_id") or "")
    return (message.replace(account, "***") if account else message)[:256]


def convert_gm_status_to_string(status: int) -> str:
    """将 GM 订单状态转换为中文状态字符串."""
    status_map = {
        1: OrderStatus.SUBMITTED,
        2: OrderStatus.PARTIALLY_FILLED,
        3: OrderStatus.FILLED,
        5: OrderStatus.CANCELED,
        8: OrderStatus.REJECTED,
        6: OrderStatus.SUBMITTED,  # 待撤期间原单仍可成交
        10: OrderStatus.PENDING,
        12: OrderStatus.EXPIRED,
        15: OrderStatus.PENDING,
        16: OrderStatus.SUBMITTED,
    }
    return status_map.get(status, OrderStatus.UNKNOWN)


def _build_gm_trade_id(
    *,
    exec_id: object,
    cl_ord_id: object,
    exchange_order_id: object,
    symbol: object,
    trade_time: object,
    trade_volume: float,
    trade_price: float,
) -> str:
    """为 GM 成交记录构造稳定且尽量不冲突的 trade_id."""
    if exec_id:
        return str(exec_id)

    identity_payload = {
        "order_id": str(exchange_order_id or cl_ord_id or ""),
        "symbol": str(symbol or ""),
        "trade_time": str(trade_time or ""),
        "trade_volume": float(trade_volume),
        "trade_price": float(trade_price),
    }
    payload = json.dumps(identity_payload, sort_keys=True, ensure_ascii=True, separators=(",", ":"))
    digest = hashlib.sha1(payload.encode("utf-8")).hexdigest()[:16]
    return f"gm-fallback:{digest}"


def _effect(row: dict[str, Any]) -> str:
    effect = row.get("position_effect")
    if effect in (None, 0):
        return {OrderSide_Buy: "OPEN", OrderSide_Sell: "CLOSE"}.get(row.get("side"), "")
    return {
        1: "OPEN",
        2: "CLOSE",
        3: "CLOSETODAY",
        4: "CLOSEYESTERDAY",
        "PositionEffect_Open": "OPEN",
        "PositionEffect_Close": "CLOSE",
        "PositionEffect_CloseToday": "CLOSETODAY",
        "PositionEffect_CloseYesterday": "CLOSEYESTERDAY",
    }.get(effect, "")


def convert_gm_trade_to_trade_record(trade: dict[str, Any]) -> Trade | None:
    """仅将有效成交回报转换为成交；其他回报保留在交易接口日志中。"""
    if trade.get("exec_type") != ExecType_Trade:
        trace(trade.get("symbol"), trade.get("exec_id"), trade.get("exec_type"))
        return None
    try:
        trade_volume = float(trade.get("volume", 0))
        trade_price = float(trade.get("price", 0))
    except (TypeError, ValueError, OverflowError):
        # @trace 成交数量或价格无法转换
        trace(trade.get("symbol"), trade.get("exec_id"))
        return None
    if any(isinstance(trade.get(key), bool) for key in ("volume", "price")) or not (
        math.isfinite(trade_volume) and trade_volume > 0 and math.isfinite(trade_price) and trade_price > 0
    ):
        # @trace 成交数量或价格无效
        trace(trade.get("symbol"), trade.get("exec_id"), trade_volume, trade_price)
        return None
    trade_time = trade.get("created_at")
    if isinstance(trade_time, datetime):
        trade_time = trade_time.isoformat()

    gm_symbol = str(trade.get("symbol", ""))
    trace(
        gm_symbol,
        trade.get("exec_id"),
        trade.get("order_id"),
        trade.get("cl_ord_id"),
        trade_volume,
        trade_price,
        trade.get("amount"),
        trade.get("cost"),
    )
    return Trade(
        direction={OrderSide_Buy: "BUY", OrderSide_Sell: "SELL"}.get(trade.get("side"), ""),
        offset=_effect(trade),
        account_id=trade.get("account_id"),
        exchange_order_id=str(trade.get("order_id") or ""),
        client_order_id=str(trade.get("cl_ord_id") or ""),
        commission=native_number(trade.get("commission")),
        weak_identity=not trade.get("exec_id"),
        trade_id=_build_gm_trade_id(
            exec_id=trade.get("exec_id"),
            cl_ord_id=trade.get("cl_ord_id"),
            exchange_order_id=trade.get("order_id"),
            symbol=trade.get("symbol"),
            trade_time=trade_time,
            trade_volume=trade_volume,
            trade_price=trade_price,
        ),
        symbol=gm_to_axile(gm_symbol),
        order_id=gm_actionable_order_id(trade),
        trade_time=trade_time or "",
        trade_volume=trade_volume,
        trade_price=trade_price,
        # 掘金 A 股成交量已按股返回，价格为每股价格。
        volume_multiple=1.0,
        native_symbol=gm_symbol,
    )


def gm_actionable_order_id(order: dict[str, Any]) -> str:
    """返回 GM 通用层使用的可操作订单主键."""
    return str(order.get("cl_ord_id") or order.get("order_id") or "")


def from_gm_order(order: dict[str, Any]) -> Order:
    """将 GM 订单数据转换为统一订单模型."""
    create_time = order.get("created_at")
    if isinstance(create_time, datetime):
        create_time = create_time.isoformat()

    gm_symbol = str(order.get("symbol", ""))
    trace(
        gm_symbol,
        order.get("order_id"),
        order.get("cl_ord_id"),
        order.get("status"),
        order.get("volume"),
        order.get("filled_volume"),
        order.get("price"),
        order.get("ex_ord_id"),
        order.get("order_business"),
        order.get("order_style"),
        order.get("order_duration"),
        order.get("order_qualifier"),
        order.get("ord_rej_reason"),
        order.get("algo_order_id"),
        order.get("filled_amount"),
        order.get("value"),
        order.get("percent"),
        order.get("target_volume"),
        order.get("target_value"),
        order.get("target_percent"),
    )
    return Order(
        order_id=gm_actionable_order_id(order),
        native_identity=_order_fields(order),
        last_msg=_rejection(order),
        offset=_effect(order),
        position_side={1: "LONG", 2: "SHORT"}.get(order.get("position_side"), ""),
        account_id=order.get("account_id"),
        exchange_order_id=str(order.get("order_id") or ""),
        client_order_id=str(order.get("cl_ord_id") or ""),
        symbol=gm_to_axile(gm_symbol),
        direction=convert_gm_side_to_direction(order.get("side", 0)).value,
        order_type=convert_gm_order_type_to_type(order.get("order_type", 0)).value,
        volume=float(order.get("volume", 0)),
        price=float(order.get("price", 0)),
        status=convert_gm_status_to_string(order.get("status", 0)),
        filled_volume=float(order.get("filled_volume") or 0),
        avg_price=float(order.get("filled_vwap") or 0),
        create_time=create_time or "",
        update_time=(
            order["updated_at"].isoformat()
            if isinstance(order.get("updated_at"), datetime)
            else order.get("updated_at") or ""
        ),
        native_symbol=gm_symbol,
    )


class AccConnectionState(IntEnum):
    """账户连接状态枚举."""

    CONNECTING = 1
    CONNECTED = 2
    LOGGEDIN = 3
    DISCONNECTING = 4
    DISCONNECTED = 5
    ERROR = 6

    def __str__(self) -> str:
        """返回账户连接状态的中文描述."""
        return {
            AccConnectionState.CONNECTING: "连接中",
            AccConnectionState.CONNECTED: "已连接",
            AccConnectionState.LOGGEDIN: "已登录",
            AccConnectionState.DISCONNECTING: "断开中",
            AccConnectionState.DISCONNECTED: "已断开",
            AccConnectionState.ERROR: "错误",
        }.get(self, "未知")


class AccountStatusError(Exception):
    """账户状态异常错误."""


__all__ = [
    "AccConnectionState",
    "AccountStatusError",
    "from_gm_order",
    "convert_gm_order_type_to_type",
    "convert_gm_side_to_direction",
    "convert_gm_status_to_string",
    "convert_gm_trade_to_trade_record",
    "from_gm_price",
]

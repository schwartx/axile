"""GM 执行器共享的转换与状态辅助."""

from __future__ import annotations

import hashlib
import json
import math
from datetime import datetime
from enum import IntEnum
from typing import Any

from gm.api import (  # type: ignore  # pyright: ignore[reportUnknownVariableType]
    ExecType_Trade,
    OrderSide_Buy,
    OrderSide_Sell,
    OrderType_Limit,
)
from loguru import logger

from axile.common.china_stock import AUCTION_PHASES, SHANGHAI, stock_phase
from axile.common.gm_symbols import GM_SYMBOL_RESOLVER
from axile.executor.constants.order_status import OrderStatus
from axile.executor.constants.trading import OrderDirection, OrderType
from axile.executor.ledger_codec import encode_fields
from axile.executor.position_attributes import native_number
from axile.server._native._trading import Order, PriceData, Trade


def from_gm_price(tick: dict[str, Any]) -> PriceData:
    """竞价时买卖一一致才采用虚拟匹配价，单独保留最新成交价。"""
    bid_prices: list[Any] = tick["bid_price"] if tick["bid_price"] else []
    ask_prices: list[Any] = tick["ask_price"] if tick["ask_price"] else []
    bid_volumes: list[Any] = tick["bid_volume"] if tick["bid_volume"] else []
    ask_volumes: list[Any] = tick["ask_volume"] if tick["ask_volume"] else []
    gm_symbol = str(tick["symbol"])
    price_basis = ""
    last_trade_price = None
    volume = native_number(tick.get("volume"))
    last_price = float(tick["price"])
    if (
        tick["timestamp"] > 0
        and stock_phase(datetime.fromtimestamp(tick["timestamp"] / 1000, SHANGHAI)) in AUCTION_PHASES
    ):
        bid = float(bid_prices[0]) if bid_prices else 0.0
        ask = float(ask_prices[0]) if ask_prices else 0.0
        last_trade_price = last_price
        price_basis = "auction_indicative"
        # 未成交时 price 无效；没有明确匹配价则留零，让定量校验阻断。
        last_price = bid if math.isfinite(bid) and bid > 0 and bid == ask else 0.0

    return PriceData(
        symbol=GM_SYMBOL_RESOLVER.to_axile(gm_symbol),
        last_price=last_price,
        bids=[(float(price), float(quantity)) for price, quantity in zip(bid_prices, bid_volumes) if float(price) > 0],
        asks=[(float(price), float(quantity)) for price, quantity in zip(ask_prices, ask_volumes) if float(price) > 0],
        volume=volume if volume is not None else 0.0,
        turnover=0.0,
        timestamp=tick["timestamp"],
        update_time=tick["dt"],
        native_symbol=gm_symbol,
        volume_known=volume is not None,
        price_basis=price_basis,
        last_trade_price=last_trade_price,
    )


def from_gm_current(tick: dict[str, Any]) -> PriceData:
    """将 current 快照转换为与订阅一致的价量和交易时段语义。"""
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
    result = from_gm_price(data)
    result = result.updated(source="gm.current", time_basis="exchange")
    return result


def convert_gm_side_to_direction(side: int) -> OrderDirection:
    """将 GM 买卖方向转换为统一方向枚举."""
    if side == OrderSide_Buy:
        return OrderDirection.BUY
    if side == OrderSide_Sell:
        return OrderDirection.SELL
    return OrderDirection.BUY


def convert_gm_order_type_to_type(order_type: int) -> OrderType:
    """将 GM 订单类型转换为统一订单类型枚举."""
    if order_type == OrderType_Limit:
        return OrderType.LIMIT
    return OrderType.MARKET


def convert_gm_status_to_string(status: int) -> str:
    """将 GM 订单状态转换为中文状态字符串."""
    status_map = {
        1: OrderStatus.SUBMITTED,
        2: OrderStatus.PARTIALLY_FILLED,
        3: OrderStatus.FILLED,
        5: OrderStatus.CANCELED,
        8: OrderStatus.REJECTED,
        10: "待报",
        12: OrderStatus.EXPIRED,
        15: "待触发",
        16: "已触发",
    }
    return status_map.get(status, "未知")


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
    """仅将有效成交回报转换为成交；其他回报保留在渠道日志中。"""
    if trade.get("exec_type") != ExecType_Trade:
        logger.warning("GM 非成交执行回报: {}", trade)
        return None
    try:
        trade_volume = float(trade.get("volume", 0))
        trade_price = float(trade.get("price", 0))
    except (TypeError, ValueError, OverflowError):
        logger.error("GM 成交回报数量或价格非法: {}", trade)
        return None
    if any(isinstance(trade.get(key), bool) for key in ("volume", "price")) or not (
        math.isfinite(trade_volume) and trade_volume > 0 and math.isfinite(trade_price) and trade_price > 0
    ):
        logger.error("GM 成交回报数量或价格非法: {}", trade)
        return None
    trade_time = trade.get("created_at")
    if isinstance(trade_time, datetime):
        trade_time = trade_time.isoformat()

    gm_symbol = str(trade.get("symbol", ""))
    return Trade(
        direction={OrderSide_Buy: "BUY", OrderSide_Sell: "SELL"}.get(trade.get("side"), ""),
        offset=_effect(trade),
        account_id=trade.get("account_id"),
        exchange_order_id=str(trade.get("order_id") or ""),
        client_order_id=str(trade.get("cl_ord_id") or ""),
        commission=native_number(trade.get("commission")),
        trade_id=_build_gm_trade_id(
            exec_id=trade.get("exec_id"),
            cl_ord_id=trade.get("cl_ord_id"),
            exchange_order_id=trade.get("order_id"),
            symbol=trade.get("symbol"),
            trade_time=trade_time,
            trade_volume=trade_volume,
            trade_price=trade_price,
        ),
        symbol=GM_SYMBOL_RESOLVER.to_axile(gm_symbol),
        order_id=str(trade.get("cl_ord_id") or trade.get("order_id") or ""),
        trade_time=trade_time or "",
        trade_volume=trade_volume,
        trade_price=trade_price,
        native_symbol=gm_symbol,
        raw=encode_fields({key: trade[key] for key in ("amount", "cost") if key in trade}),
    )


def _get_gm_actionable_order_id(order: dict[str, Any]) -> str:
    """返回 GM 通用层使用的可操作订单主键."""
    return str(order.get("cl_ord_id") or order.get("order_id") or "")


def from_gm_order(order: dict[str, Any]) -> Order:
    """将 GM 订单数据转换为统一订单模型."""
    create_time = order.get("created_at")
    if isinstance(create_time, datetime):
        create_time = create_time.isoformat()

    actionable_order_id = _get_gm_actionable_order_id(order)

    gm_symbol = str(order.get("symbol", ""))
    return Order(
        order_id=actionable_order_id,
        offset=_effect(order),
        position_side={1: "LONG", 2: "SHORT"}.get(order.get("position_side"), ""),
        account_id=order.get("account_id"),
        exchange_order_id=str(order.get("order_id") or ""),
        client_order_id=str(order.get("cl_ord_id") or ""),
        symbol=GM_SYMBOL_RESOLVER.to_axile(gm_symbol),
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
        raw=encode_fields(
            {
                key: order[key]
                for key in (
                    "ex_ord_id",
                    "order_business",
                    "order_style",
                    "order_duration",
                    "order_qualifier",
                    "ord_rej_reason",
                    "ord_rej_reason_detail",
                    "algo_order_id",
                    "filled_amount",
                    "value",
                    "percent",
                    "target_volume",
                    "target_value",
                    "target_percent",
                )
                if isinstance(order.get(key), (str, int, float, bool))
            }
        ),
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

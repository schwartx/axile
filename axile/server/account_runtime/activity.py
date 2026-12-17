"""读取本次账户连接的近期委托、成交和失败记录。"""

from __future__ import annotations

from datetime import UTC, datetime
from typing import Any
from zoneinfo import ZoneInfo

from axile.executor.algorithms.utils.clock import clock_monotonic, clock_now_iso
from axile.server._native._trading import Trade
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.orders import public_order
from axile.server.account_runtime.transport import encode


def _trade(trade: Trade) -> dict[str, Any]:
    return {
        "trade_id": trade.trade_id,
        "raw": trade.raw,
        "order_id": trade.order_id,
        "symbol": trade.symbol,
        "direction": trade.direction,
        "offset": trade.offset or None,
        "time": trade.trade_time,
        "price": trade.trade_price,
        "volume": trade.trade_volume,
        "value": trade.trade_value,
        "trading_day": trade.trading_day or None,
        "exchange_id": trade.exchange_id or None,
        "hedge_flag": trade.hedge_flag or None,
        "order_sys_id": trade.order_sys_id or None,
        "client_order_id": trade.client_order_id or None,
        "exchange_order_id": trade.exchange_order_id or None,
        "native_symbol": trade.native_symbol or None,
        "commission": trade.commission,
        "commission_asset": trade.commission_asset or None,
        "position_side": trade.position_side or None,
    }


def _time(value: str | None) -> float:
    if not value:
        return 0
    try:
        parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
        return (parsed if parsed.tzinfo else parsed.replace(tzinfo=ZoneInfo("Asia/Shanghai"))).timestamp()
    except ValueError:
        return 0


def _query(executor: Any, symbol: str | None) -> None:
    activity = executor.account_orders.activity
    channel = str(executor.channel_type)
    errors: list[str] = []
    if channel not in {"ctp", "tq", "gm"}:
        if symbol is None and _query_symbol(executor, None, errors, allow_unsupported=True):
            activity.mark_query(
                symbol, scope="渠道近期全账户记录，每类最多1000笔；时间范围由渠道提供；另含本次连接观测", errors=errors
            )
            return
        symbols = [symbol] if symbol else activity.symbols()
        if not symbol:
            try:
                symbols = sorted(set(symbols) | {p.symbol for p in executor.get_account_assets().positions})
            except Exception:
                errors.append("持仓品种读取失败，仅核对已观测品种")
        scope = "渠道近期指定品种记录，单品种最多1000笔；另含本次连接观测"
        if not symbol:
            scope += "；全部视图仅覆盖已观测及持仓品种"
        if len(symbols) > 8:
            errors.append("品种较多，本次仅核对前8个品种；可指定品种继续核对")
        symbols = symbols[:8]
    else:
        symbols = [symbol]
        scope = "柜台当前交易日记录 + 本次连接观测" if channel in {"ctp", "tq"} else "GM 当前可查询记录 + 本次连接观测"
    deadline = clock_monotonic() + 20
    for item in symbols:
        if clock_monotonic() >= deadline:
            errors.append("核对时间已达上限，剩余品种未核对")
            break
        _query_symbol(executor, item, errors)
    activity.mark_query(symbol, scope=scope, errors=errors)


def _query_symbol(executor: Any, symbol: str | None, errors: list[str], *, allow_unsupported: bool = False) -> bool:
    """可选账户查询只在明确不支持时回退，不把失败当作空的成功结果。"""
    activity = executor.account_orders.activity
    supported = True
    for label, query, observe in (
        ("委托", executor.query_recent_orders, activity.observe_order),
        ("成交", executor.query_recent_trades, lambda row: activity.observe_trade(row, historical=True)),
    ):
        try:
            rows = query(symbol)
            for row in rows:
                observe(row)
            if len(rows) >= 1000:
                errors.append(f"{symbol or '账户'}{label}记录较多，查询结果可能被渠道截断")
        except NotImplementedError:
            supported = False
            if not allow_unsupported:
                errors.append(f"{symbol or '账户'}{label}查询尚未支持，保留最后观测记录")
        except Exception:
            errors.append(f"{symbol or '账户'}{label}核对失败，保留最后观测记录")
    return supported


def query_activity(runtime, executor, request: pb.ActivityRequest) -> pb.Activity:
    """显式核对才访问渠道；分页及自动刷新只复制连接内记录。"""
    symbol = request.symbol or None
    if request.refresh:
        _query(executor, symbol)
    activity = executor.account_orders.activity
    snapshot = activity.snapshot(symbol)
    limit = min(500, max(1, request.limit if request.HasField("limit") else 100))
    orders = sorted(
        [public_order(order) for order in snapshot["orders"]],
        key=lambda order: (_time(order["create_time"]), order["order_id"]),
        reverse=True,
    )
    trades = sorted(snapshot["trades"], key=lambda trade: (_time(trade.trade_time), trade.trade_id), reverse=True)
    ended_orders = [order for order in orders if order["status"] in {"已撤销", "已拒绝", "已过期"}]
    failures = sorted(snapshot["failures"], key=lambda row: (_time(row["time"]), row["event_id"]), reverse=True)
    result = {
        "channel": str(executor.channel_type),
        "orders": orders[:limit],
        "ended_orders": ended_orders[:limit],
        "trades": [_trade(trade) for trade in trades[:limit]],
        "failures": failures[:limit],
        "scope": snapshot["scope"],
        "started_at": snapshot["started_at"],
        "sampled_at": clock_now_iso(tz=UTC),
        "queried_at": snapshot["queried_at"],
        "errors": snapshot["errors"]
        + ([f"本次连接记录较多，每类仅保留最近{snapshot['capacity']}笔"] if snapshot["dropped"] else []),
        "symbols": activity.symbols(),
        "limit": limit,
        "truncated": any((len(rows) > limit for rows in (orders, ended_orders, trades, failures))),
        "asset_refresh": None,
        "generation": runtime.generation,
        "instance_id": runtime.order_instance,
    }
    return pb.Activity(
        channel=result["channel"],
        sampled_at=result["sampled_at"],
        truncated=result["truncated"],
        activity_json=encode(result),
    )

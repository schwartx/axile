"""读取 Ledger 快照、核对终态和提交人工撤单。"""

from __future__ import annotations

import asyncio
from datetime import UTC
from math import isfinite
from typing import Any

from loguru import logger
from msgspec import ValidationError

from axile.executor import order_cancellation, order_queries
from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.executor.quota import AccountControlBlockedError
from axile.server._native._trading import Order
from axile.server.account_runtime import account_pb2 as pb
from axile.server.connection_state import AccountConnectionUnavailable
from axile.server.native_store import native_call


def instance(runtime):
    """进程与渠道会话的联合身份。"""
    return f"{runtime.state.binding.instance_id}:{runtime.generation}"


async def operation(runtime, account, call, *, cancel_instance: str | None = None):
    """人工操作可与交易并行，借用期间禁止结束额度会话。"""
    from axile.server.account_runtime.connection import require_ready

    def run():
        with runtime.resource_lock:
            require_ready(runtime, account)
            if cancel_instance is not None and cancel_instance != instance(runtime):
                raise ValueError("委托会话已变化，请重新核对")
            with runtime.risk.orders(account, cancel=cancel_instance is not None):
                return call(runtime)

    return await native_call(run)


def public_order(order: Order) -> dict[str, Any]:
    """交易状态只读账本字段；渠道展示内容由浏览器解析。"""
    identity = {
        "exchange_id": order.exchange_id,
        "trading_day": order.trading_day,
        "client_order_id": order.client_order_id,
        "exchange_order_id": order.exchange_order_id,
        "native_symbol": order.native_symbol,
    }
    if order.ctp_key:
        front, session, ref, sys_id, _ = order.ctp_key
        identity.update(front_id=str(front), session_id=str(session), order_ref=ref, order_sys_id=sys_id)
    average = order.avg_price
    priced = order.filled_volume > 0 and isfinite(average) and average > 0
    return {
        "raw": order.raw,
        "position_side": order.position_side or None,
        "avg_price": average if priced else None,
        "avg_price_source": ("trades" if order.avg_from_trades else "native") if priced else None,
        "order_id": order.order_id,
        "symbol": order.symbol,
        "direction": order.direction.value,
        "offset": order.offset or None,
        "order_type": order.order_type.value,
        "price": order.price,
        "volume": order.volume,
        "filled_volume": order.filled_volume,
        "remaining_volume": order.remaining_volume,
        "status": order.status,
        "create_time": order.create_time or None,
        "execution_id": order.execution_id,
        "native_identity": {key: value for key, value in identity.items() if value},
        "uncertain": not order.is_active() and not order.is_completed(),
        "update_time": None if order.ctp_key else order.update_time,
        "reason": order.last_msg or None,
    }


def terminal_order(runtime: Any, symbol: str, order_id: str) -> Order | None:
    """只有渠道返回明确终态才确认结束，查不到订单不推断撤单成功。"""
    order = order_queries.reconcile_terminal_order(runtime, symbol, order_id)
    return (
        order
        if order is not None and order.is_completed() and order.order_id == order_id and order.symbol == symbol
        else None
    )


def _pending(commands):
    for key, (_, receipt, previous) in commands.items():
        if key == receipt["request_id"] and receipt["state"] not in {"terminal", "failed"}:
            yield (receipt["symbol"], receipt["order_id"]), receipt, previous


def settle_cancellations(runtime):
    """由账本变化推进回执。订阅和展示不会改变任何命令状态。"""
    commands = runtime.state.cancel_commands
    for key, receipt, previous in _pending(commands):
        terminal = runtime.ledger.terminal_order(key)
        if terminal is not None:
            receipt.update(state="terminal", message=f"订单实际状态：{terminal.status}", order=public_order(terminal))
        elif (failure := runtime.ledger.cancel_rejection(key)) and failure[0] != previous:
            receipt.update(state="failed", message=failure[1])
    # 同一回执的重试标识一起回收，绝不淘汰仍在途的撤单。
    ended = [
        key
        for key, (_, item, _) in commands.items()
        if key == item["request_id"] and item["state"] in {"terminal", "failed"}
    ]
    expired = set(ended[:-50])
    if expired:
        for key, (_, item, _) in tuple(commands.items()):
            if item["request_id"] in expired:
                del commands[key]


def current_orders(runtime):
    """在当前委托旁展示命令回执，缺失终态不能推断撤单成功。"""
    snapshot = runtime.ledger.order_view()
    active = {(o.symbol, o.order_id): public_order(o) for o in snapshot["data"]}
    complete = snapshot["complete"] and all(not o["uncertain"] for o in active.values())
    items = []
    for key, (_, item, _) in runtime.state.cancel_commands.items():
        if key != item["request_id"]:
            continue
        if item["state"] not in {"terminal", "failed"}:
            identity = item["symbol"], item["order_id"]
            if identity in active:
                item = {**item, "order": active[identity]}
            else:
                complete = False
                item = {**item, "state": "unknown", "message": "未查询到订单终态，撤单结果待确认"}
                if item["order"] is not None:
                    active[identity] = {**item["order"], "uncertain": True}
        items.append(item)
    return {
        "data": sorted(active.values(), key=lambda o: (o["create_time"] or "", o["order_id"]), reverse=True),
        "count": len(active) if complete else None,
        "complete": complete,
        "instance_id": instance(runtime),
        "sampled_at": snapshot["sampled_at"] or "",
        "version": snapshot["version"],
        "error": snapshot.get("error"),
        "cancellations": items[-50:],
    }


def query_orders(runtime, tracked):
    """刷新挂单，核实不在挂单中的待确认委托。"""
    order_queries.refresh_pending_orders(runtime)
    active = {(o.symbol, o.order_id) for o in runtime.ledger.pending(None)}
    for key in tracked:
        if key not in active:
            try:
                terminal_order(runtime, *key)
            except Exception:
                logger.warning("撤单终态待核实 {}", key)


def cancel_order(runtime, request: pb.CancelRequest):
    """仅对已确认活跃的委托报撤，柜台受理不等于订单已撤销。"""
    key = request.order.symbol, request.order.order_id
    snapshot = runtime.ledger.order_view()
    if not snapshot["complete"]:
        order_queries.refresh_pending_orders(runtime)
        snapshot = runtime.ledger.order_view()
    order = next((o for o in snapshot["data"] if (o.symbol, o.order_id) == key and not o.is_completed()), None)
    if order is None:
        order = terminal_order(runtime, *key)
        state = "terminal" if order else "failed"
        message = "订单已结束，未提交撤单" if order else "未找到当前委托，订单状态待确认；未提交撤单"
    elif not order.is_active():
        state, message = "failed", "订单状态未知，未提交撤单"
    else:
        submitted = order_cancellation.cancel_order(runtime, *key)
        state = "submitted" if submitted else "failed"
        message = "撤单请求已提交，等待实际回报" if submitted else "撤单请求未提交成功"
    return {"state": state, "message": message, "order": public_order(order) if order else None}


def _validate_cancel_request(request: pb.CancelRequest) -> None:
    for name, value, limit in (
        ("request_id", request.command_id, 100),
        ("symbol", request.order.symbol, 100),
        ("order_id", request.order.order_id, 200),
    ):
        if not value:
            raise ValidationError(f"Expected `str` of length >= 1 - at `$.{name}`")
        if len(value) > limit:
            raise ValidationError(f"Expected `str` of length <= {limit} - at `$.{name}`")


async def verify_orders(runtime):
    """显式同步挂单时核对未确认回执。"""
    tracked = [key for key, _, _ in _pending(runtime.state.cancel_commands)]
    expected = instance(runtime)

    def query(owner):
        if expected != instance(runtime):
            raise ValueError("委托会话已变化")
        return query_orders(owner, tracked)

    await operation(runtime, await runtime.current(), query)
    if expected != instance(runtime):
        return
    if tracked:
        settle_cancellations(runtime)
        runtime.state.notify(pb.WatchRequest.ORDERS)


async def cancel(runtime, request):
    """登记回执后只发送一次，客户端重试复用回执。"""
    account = await runtime.current()
    _validate_cancel_request(request)
    order = request.order
    if account.trade_channel == "ctp":
        from axile.executor.ctp_input_validation import validate_cancel_id

        validate_cancel_id(order.order_id)
    async with runtime.order_lock:
        if request.instance_id != instance(runtime):
            raise ValueError("委托会话已变化")
        key = request.command_id
        commands = runtime.state.cancel_commands
        if previous := commands.get(key):
            original, receipt, _ = previous
            if original != request:
                raise ValueError("同一请求标识不能用于不同订单或代际")
            return receipt
        identity = (order.symbol, order.order_id)
        for target, receipt, prior in _pending(commands):
            if target == identity:
                commands[key] = (request, receipt, prior)
                return receipt
        receipt = {
            "request_id": key,
            "order_id": order.order_id,
            "symbol": order.symbol,
            "requested_at": clock_now_iso(tz=UTC),
            "state": "submitting",
            "message": "正在提交撤单请求",
            "order": None,
        }
        # 在 SDK 调用前占用命令标识；请求断开、发送超时都不能导致重发。
        last = runtime.ledger.cancel_rejection(identity)
        commands[key] = request, receipt, last[0] if last else None
        try:
            reply = await operation(
                runtime, account, lambda runtime: cancel_order(runtime, request), cancel_instance=request.instance_id
            )
            if receipt["state"] not in {"terminal", "failed"}:
                receipt.update(reply)
        except (
            AccountConnectionUnavailable,
            AccountControlBlockedError,
            order_cancellation.CancelNotAllowedError,
        ) as exc:
            if receipt["state"] not in {"terminal", "failed"}:
                receipt.update(state="failed", message=str(exc))
        except (asyncio.CancelledError, Exception) as exc:
            if receipt["state"] not in {"terminal", "failed"}:
                receipt.update(state="unknown", message="撤单结果待确认，未自动重发")
            if isinstance(exc, asyncio.CancelledError):
                raise
            logger.exception("撤单结果待确认，未自动重发")
        finally:
            settle_cancellations(runtime)
            runtime.state.notify(pb.WatchRequest.ORDERS)
        return receipt

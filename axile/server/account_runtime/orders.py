"""读取 Ledger 快照、核对终态和提交人工撤单。"""

from __future__ import annotations

import asyncio
import json
from datetime import UTC
from math import isfinite
from typing import Any, cast

from loguru import logger
from msgspec import ValidationError

from axile.executor import order_cancellation, order_queries, quota
from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.server._native import _core
from axile.server._native._trading import Order
from axile.server.account_orders import merge_snapshot
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.transport import encode
from axile.server.core.db import database_path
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


def _observe_cancellation(runtime: Any, symbol: str, order_id: str) -> None:
    guard = quota.get_control_session(runtime)
    if guard is None:
        return
    records = cast(list[dict[str, Any]], guard.monitor_snapshot()["records"])
    event = next(
        (
            event
            for event in records
            if event["operation"] == "cancel_order"
            and event["metadata"].get("order_id") == order_id
            and event["symbol"] == symbol
        ),
        None,
    )
    if event is None:
        return
    observations = runtime.state.cancel_observations
    observations[symbol, order_id] = (guard, event["event_uid"])
    observations.move_to_end((symbol, order_id))
    while len(observations) > 512:
        observations.popitem(last=False)


def cancellation_failures(runtime: Any, tracked: list, *, persist: bool = True) -> list[dict[str, Any]]:
    """仅读取本轮跟踪订单的失败回报，显式核对时更新持久化结果。"""
    observations = runtime.state.cancel_observations
    events, failures = [], []
    for symbol, order_id in tracked:
        observation = observations.get((symbol, order_id))
        if observation is None:
            continue
        guard, uid = observation
        event = next((event for event in guard.monitor_snapshot()["records"] if event["event_uid"] == uid), None)
        if event is None or event["outcome"] not in {
            "broker_rejected",
            "broker_sync_rejected",
            "downstream_error",
            "policy_blocked",
        }:
            continue
        events.append(event)
        failures.append(
            {
                "symbol": symbol,
                "order_id": order_id,
                "message": event["metadata"].get("error_msg") or "撤单被拒绝或未提交成功",
            }
        )
    if events and persist:
        _core.control_update_event_outcomes(database_path(), events)
    return failures


def orders_message(runtime, snapshot, failures) -> pb.Orders:
    """主动查询和 Watch 共用账本版本、委托身份和公开字段。"""
    return pb.Orders(
        instance_id=instance(runtime),
        generation=runtime.generation,
        version=snapshot["version"],
        complete=snapshot["complete"],
        error=snapshot.get("error"),
        sampled_at=snapshot.get("sampled_at") or "",
        active_json=[encode(public_order(row)) for row in snapshot["data"]],
        resolved_json=[encode(public_order(row)) for row in snapshot["resolved"]],
        cancel_failures_json=[encode(row) for row in failures],
    )


def query_orders(runtime, tracked: list[tuple[str, str]]) -> pb.Orders:
    """刷新挂单，核实不在挂单中的待确认委托。"""
    order_queries.refresh_pending_orders(runtime)
    snapshot = runtime.ledger.order_view()
    if tracked:
        active = {(o.symbol, o.order_id) for o in snapshot["data"] if not o.is_completed()}
        resolved = {}
        for key in tracked:
            if key in active:
                continue
            try:
                terminal = terminal_order(runtime, *key)
            except Exception:
                # 单笔核实失败仍返回其余快照，未确认的委托保持未知。
                continue
            if terminal is not None:
                resolved[key] = terminal
        snapshot = runtime.ledger.order_view()
        for order in snapshot["resolved"]:
            resolved.setdefault((order.symbol, order.order_id), order)
        snapshot["resolved"] = list(resolved.values())
    snapshot["sampled_at"] = clock_now_iso(tz=UTC)
    return orders_message(runtime, snapshot, cancellation_failures(runtime, tracked))


def cancel_order(runtime, request: pb.CancelRequest) -> pb.Cancellation:
    """仅对已确认活跃的委托报撤，柜台受理不等于订单已撤销。"""
    key = request.order.symbol, request.order.order_id
    snapshot = runtime.ledger.order_view()
    if not snapshot["complete"]:
        order_queries.refresh_pending_orders(runtime)
        snapshot = runtime.ledger.order_view()
    order = next((o for o in snapshot["data"] if (o.symbol, o.order_id) == key and not o.is_completed()), None)
    if order is None:
        order = terminal_order(runtime, *key)
        state = "terminal" if order else "unknown"
        message = "订单已结束，未提交撤单" if order else "未找到当前委托，订单状态待确认；未提交撤单"
    elif not order.is_active():
        state, message = "unknown", "订单状态未知，未提交撤单"
    else:
        try:
            submitted = order_cancellation.cancel_order(runtime, *key)
        finally:
            _observe_cancellation(runtime, *key)
        state = "submitted" if submitted else "failed"
        message = "撤单请求已提交，等待实际回报" if submitted else "撤单请求未提交成功"
    return pb.Cancellation(
        command_id=request.command_id,
        state=state,
        message=message,
        order_json=encode(public_order(order)) if order else None,
    )


def order_snapshot(binding, value):
    """显式查询与订阅使用相同的委托字段及代际。"""
    return {
        "version": value.version,
        "instance_id": value.instance_id,
        "generation": value.generation,
        "worker_instance_id": binding.instance_id,
        "sampled_at": value.sampled_at,
        "complete": value.complete,
        "error": value.error if value.HasField("error") else None,
        "data": [json.loads(row) for row in value.active_json],
        "resolved": [json.loads(row) for row in value.resolved_json],
        "cancel_failures": [json.loads(row) for row in value.cancel_failures_json],
    }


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
    tracked = [
        (item["symbol"], item["order_id"])
        for item in runtime.state.receipts.values()
        if item["state"] not in {"terminal", "failed"}
    ]
    expected = instance(runtime)

    def query(owner):
        if expected != instance(runtime):
            raise ValueError("委托会话已变化")
        return query_orders(owner, tracked)

    reply = await operation(runtime, await runtime.current(), query)
    if expected != instance(runtime):
        return
    if tracked:
        merge_snapshot(order_snapshot(runtime.state.binding, reply), runtime.state.receipts)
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
        previous = runtime.state.cancel_commands.get(key)
        if previous:
            original, receipt = previous
            if original != request:
                raise ValueError("同一请求标识不能用于不同订单或代际")
            return receipt
        receipts = runtime.state.receipts
        for receipt in receipts.values():
            if (receipt["symbol"], receipt["order_id"]) == (order.symbol, order.order_id) and receipt["state"] not in {
                "terminal",
                "failed",
            }:
                runtime.state.cancel_commands[key] = request, receipt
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
        runtime.state.cancel_commands[key] = request, receipt
        receipts[key] = receipt
        try:
            reply = await operation(
                runtime, account, lambda runtime: cancel_order(runtime, request), cancel_instance=request.instance_id
            )
            if receipt["state"] not in {"terminal", "failed"}:
                receipt.update(state=reply.state, message=reply.message)
                if reply.HasField("order_json"):
                    receipt["order"] = json.loads(reply.order_json)
        except (asyncio.CancelledError, Exception) as exc:
            if receipt["state"] not in {"terminal", "failed"}:
                receipt.update(state="unknown", message="撤单结果待确认，未自动重发")
            if isinstance(exc, asyncio.CancelledError):
                raise
            logger.exception("撤单结果待确认，未自动重发")
        finally:
            runtime.state.notify(pb.WatchRequest.ORDERS)
        ended = [k for k, v in receipts.items() if v["state"] in {"terminal", "failed"}]
        for old in ended[:-50]:
            receipts.pop(old)
        return receipt

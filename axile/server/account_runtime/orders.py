"""读取 Ledger 快照、核对终态和提交人工撤单。"""

from __future__ import annotations

import json
from collections import OrderedDict
from datetime import UTC
from math import isfinite
from typing import Any, cast

from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.executor.quota import Quota
from axile.server._native import _core
from axile.server._native._trading import Order
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.transport import encode
from axile.server.core.db import database_path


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


def terminal_order(executor: Any, symbol: str, order_id: str) -> Order | None:
    """只有渠道返回明确终态才确认结束，查不到订单不推断撤单成功。"""
    reconcile = getattr(executor, "reconcile_terminal_order", None)
    if not callable(reconcile):
        return None
    order = cast(Order | None, reconcile(symbol, order_id))
    return (
        order
        if order is not None and order.is_completed() and order.order_id == order_id and order.symbol == symbol
        else None
    )


def _observe_cancellation(executor: Any, symbol: str, order_id: str) -> None:
    getter = getattr(executor, "get_control_session", None)
    guard = cast(Quota | None, getter() if callable(getter) else None)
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
    observations = getattr(executor, "_manual_cancel_observations", None)
    if observations is None:
        observations = executor._manual_cancel_observations = OrderedDict()
    observations[symbol, order_id] = (guard, event["event_uid"])
    observations.move_to_end((symbol, order_id))
    while len(observations) > 512:
        observations.popitem(last=False)


def cancellation_failures(executor: Any, tracked: list, *, persist: bool = True) -> list[dict[str, Any]]:
    """仅读取本轮跟踪订单的失败回报，显式核对时更新持久化结果。"""
    observations = getattr(executor, "_manual_cancel_observations", {})
    events, failures = [], []
    by_guard: dict[int, dict[str, dict]] = {}
    for symbol, order_id in tracked:
        observation = observations.get((symbol, order_id))
        if observation is None:
            continue
        guard, uid = observation
        # 一轮按额度会话读取一次；同一事件沿用快照中首次出现的记录。
        if id(guard) not in by_guard:
            records = by_guard[id(guard)] = {}
            for row in guard.monitor_snapshot()["records"]:
                records.setdefault(row["event_uid"], row)
        event = by_guard[id(guard)].get(uid)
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
        instance_id=runtime.order_instance,
        generation=runtime.generation,
        version=snapshot["version"],
        complete=snapshot["complete"],
        error=snapshot.get("error"),
        sampled_at=snapshot.get("sampled_at") or "",
        active_json=[encode(public_order(row)) for row in snapshot["data"]],
        resolved_json=[encode(public_order(row)) for row in snapshot["resolved"]],
        cancel_failures_json=[encode(row) for row in failures],
    )


def query_orders(runtime, executor, tracked: list[tuple[str, str]]) -> pb.Orders:
    """刷新挂单，核实不在挂单中的待确认委托。"""
    executor.get_pending_orders(None)
    book = executor.account_orders
    snapshot = book.snapshot()
    if tracked:
        active = {(o.symbol, o.order_id) for o in snapshot["data"] if not o.is_completed()}
        resolved = {}
        for key in tracked:
            if key in active:
                continue
            try:
                terminal = terminal_order(executor, *key)
            except Exception:
                # 单笔核实失败仍返回其余快照，未确认的委托保持未知。
                continue
            if terminal is not None:
                resolved[key] = terminal
        snapshot = book.snapshot()
        for order in snapshot["resolved"]:
            resolved.setdefault((order.symbol, order.order_id), order)
        snapshot["resolved"] = list(resolved.values())
    snapshot["sampled_at"] = clock_now_iso(tz=UTC)
    return orders_message(runtime, snapshot, cancellation_failures(executor, tracked))


def cancel_order(executor, request: pb.CancelRequest) -> dict[str, Any]:
    """仅对已确认活跃的委托报撤，柜台受理不等于订单已撤销。"""
    key = request.order.symbol, request.order.order_id
    book = executor.account_orders
    snapshot = book.snapshot()
    if not snapshot["complete"]:
        executor.get_pending_orders(None)
        snapshot = book.snapshot()
    order = next((o for o in snapshot["data"] if (o.symbol, o.order_id) == key and not o.is_completed()), None)
    if order is None:
        order = terminal_order(executor, *key)
        state = "terminal" if order else "unknown"
        message = "订单已结束，未提交撤单" if order else "未找到当前委托，订单状态待确认；未提交撤单"
    elif not order.is_active():
        state, message = "unknown", "订单状态未知，未提交撤单"
    else:
        try:
            submitted = executor.cancel_order(*key)
        finally:
            _observe_cancellation(executor, *key)
        state = "submitted" if submitted else "failed"
        message = "撤单请求已提交，等待实际回报" if submitted else "撤单请求未提交成功"
    result: dict[str, Any] = {"state": state, "message": message}
    if order:
        # 内部回执不再经过 JSON 往返，仍拒绝非有限数量和价格。
        if not all(map(isfinite, (order.price, order.volume, order.filled_volume, order.remaining_volume))):
            raise ValueError("Out of range float values are not JSON compliant")
        result["order"] = public_order(order)
    return result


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

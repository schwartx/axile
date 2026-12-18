"""账户句柄上的委托快照与 SSE 变更通知。"""

from __future__ import annotations

from copy import deepcopy
from typing import Any

from axile.common.serialization import from_payload
from axile.executor.algorithms.utils.clock import clock_monotonic
from axile.server.connection_events import ConnectionEventHub
from axile.server.connection_runtime import accounts, current_session, matches_session
from axile.server.connection_state import ConnectionBinding, connection_config_key

orders_hub = ConnectionEventHub("orders_sampled")


def consume_orders_snapshot(binding: ConnectionBinding, snapshot: dict | None, update=None) -> None:
    """只允许同一实例、同一代际和版本的委托心跳续期。"""
    key = binding.account_id
    latest = accounts.get(key)
    if latest is None or latest.process.binding != binding or not matches_session(binding):
        return
    previous = latest.orders
    now = clock_monotonic()
    if snapshot is None:
        if previous is None or update.generation < previous["generation"]:
            return
        if update.unavailable:
            if latest.orders_sampled:
                latest.orders_sampled = 0
                orders_hub.changed(key)
            return
        if not latest.orders_sampled or (update.generation, update.version) != (
            previous["generation"],
            previous["version"],
        ):
            return
    elif previous and (snapshot["generation"], snapshot["version"]) < (previous["generation"], previous["version"]):
        return
    recovered = now - latest.orders_sampled > 5
    latest.orders = deepcopy(snapshot) if snapshot is not None else previous
    latest.orders_sampled = now
    orders_hub.sampled(key, 5.01)
    if recovered or snapshot is not None and snapshot != previous:
        orders_hub.changed(key)


def read_orders_snapshot(account: Any) -> dict[str, Any] | None:
    """读取最近委托，失联时保留数据并撤销可信状态。"""
    key = connection_config_key(account.trade_channel, account.account_config)
    latest = accounts.get(account.id)
    if latest is None or latest.config_key != key or latest.orders is None:
        return None
    result = deepcopy(latest.orders)
    current = current_session(account.id, key)
    if (
        not matches_session(latest.process.binding)
        or current["status"] != "ready"
        or not latest.orders_sampled
        or clock_monotonic() - latest.orders_sampled > 5
    ):
        result.update(complete=False, error=current["message"] or "账户委托同步已中断，状态待确认")
    return result


async def orders_frames(account_ids: set[int] | None = None) -> list[dict[str, Any]]:
    """组装 多账户 SSE 快照，不触发任何渠道请求。"""
    from datetime import UTC

    from axile.executor.algorithms.utils.clock import clock_now_iso
    from axile.server.account_orders import link_executions, merge_snapshot
    from axile.server.db.models.account import AccountSnapshot
    from axile.server.native_store import native_operation

    accounts = await native_operation(
        "connection_accounts", {"account_ids": sorted(account_ids) if account_ids is not None else None}
    )
    frames = []
    for value in accounts:
        account = from_payload(AccountSnapshot, value)
        result = read_orders_snapshot(account)
        if result is None:
            result = {"data": [], "complete": False, "sampled_at": clock_now_iso(tz=UTC), "error": "账户委托尚未同步"}
        snapshot = merge_snapshot(result)
        await link_executions(account, snapshot["data"])
        frames.append({"account_id": account.id, "snapshot": snapshot})
    return frames


def forget_orders(account_id: int) -> None:
    """通知订阅者移除已删除的账户。"""
    orders_hub.changed(account_id)


def reset_orders() -> None:
    """服务会话重置时通知订阅者重新读取。"""
    orders_hub.changed()

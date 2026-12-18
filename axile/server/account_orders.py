"""账户级当前委托服务，独立于 execution 生命周期。"""

from __future__ import annotations

import json
from typing import Any

from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import existing
from axile.server.account_runtime.transport import rpc
from axile.server.db.models.account import AccountContext
from axile.server.native_store import native_operation


async def query_repair_trades(account: AccountContext) -> list[dict]:
    """仅用户主动核对时请求成交，不连带刷新资产。"""
    result = await rpc(existing(account).stub.GetRepairTrades, pb.Empty())
    return [json.loads(row) for row in result.trades_json]


def merge_snapshot(result: dict[str, Any], receipts: dict | None = None) -> dict[str, Any]:
    """合并账本委托与撤单回执，缺少终态时保留待确认委托。"""
    receipts = receipts or {}
    orders = {(row["symbol"], row["order_id"]): row for row in result["data"]}
    resolved = {(row["symbol"], row["order_id"]): row for row in result.get("resolved", [])}
    failures = {(row["symbol"], row["order_id"]): row["message"] for row in result.get("cancel_failures", [])}
    complete = result.get("complete", True) and all(not order["uncertain"] for order in orders.values())
    for receipt in receipts.values():
        if receipt["state"] in {"terminal", "failed"}:
            continue
        key = receipt["symbol"], receipt["order_id"]
        terminal = resolved.get(key)
        current = orders.get(key)
        if terminal is not None:
            receipt["state"], receipt["order"] = "terminal", terminal
            receipt["message"] = f"订单实际状态：{terminal['status']}"
        elif current is not None:
            receipt["order"] = current
            if (receipt["symbol"], receipt["order_id"]) in failures:
                receipt["state"] = "failed"
                receipt["message"] = failures[receipt["symbol"], receipt["order_id"]]
        else:
            # 挂单列表缺失只证明本次未查询到；保留最后已知数量，等待真实终态。
            complete = False
            receipt["state"], receipt["message"] = "unknown", "未查询到订单终态，撤单结果待确认"
            if receipt["order"] is not None:
                orders[key] = {**receipt["order"], "uncertain": True}
    return {
        "data": sorted(
            orders.values(), key=lambda order: (order["create_time"] or "", order["order_id"]), reverse=True
        ),
        "count": len(orders) if complete else None,
        "sampled_at": result["sampled_at"],
        "complete": complete,
        "instance_id": result.get("instance_id"),
        "version": result.get("version", 0),
        "error": result.get("error"),
        "cancellations": result.get("cancellations", list(receipts.values())[-50:]),
        "asset_refresh": None,
    }


async def link_executions(account: AccountContext, orders: list[dict[str, Any]]) -> None:
    """挂单和活动明细按账户、品种、委托号批量关联，外部终端委托保持未关联。"""
    identities = {(order["symbol"], order["order_id"]) for order in orders if order["execution_id"] is None}
    if not identities:
        return
    rows = await native_operation("order_execution_links", {"account_id": account.id, "identities": sorted(identities)})
    linked = {(symbol, order_id): execution_id for symbol, order_id, execution_id in rows}
    for order in orders:
        if order["execution_id"] is None:
            order["execution_id"] = linked.get((order["symbol"], order["order_id"]))

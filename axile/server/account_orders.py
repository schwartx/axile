"""账户级当前委托服务，独立于 execution 生命周期。"""

from __future__ import annotations

import json
from typing import Any

from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import existing
from axile.server.account_runtime.transport import rpc
from axile.server.db.models.account import Account
from axile.server.native_store import native_operation


async def query_repair_trades(account: Account) -> list[dict]:
    """仅用户主动核对时请求成交，不连带刷新资产。"""
    result = await rpc(existing(account).stub.GetRepairTrades, pb.Empty())
    return [json.loads(row) for row in result.trades_json]


async def link_executions(account: Account, orders: list[dict[str, Any]]) -> None:
    """挂单和活动明细按账户、品种、委托号批量关联，外部终端委托保持未关联。"""
    identities = {(order["symbol"], order["order_id"]) for order in orders if order["execution_id"] is None}
    if not identities:
        return
    rows = await native_operation("order_execution_links", {"account_id": account.id, "identities": sorted(identities)})
    linked = {(symbol, order_id): execution_id for symbol, order_id, execution_id in rows}
    for order in orders:
        if order["execution_id"] is None:
            order["execution_id"] = linked.get((order["symbol"], order["order_id"]))

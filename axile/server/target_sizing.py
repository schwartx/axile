"""目标展示和持仓对账共用原生的冻结数量投影。"""

from __future__ import annotations

import json
from typing import Any

from axile.server._native._core import project_target_view
from axile.server.db.models.account import Account
from axile.server.native_store import native_operation


def canonical_target_symbols(broker_type: str, symbols: list[str]) -> dict[str, str]:
    """一次解析一份冻结证据所需的合约别名。"""
    from axile.brokers import get_broker_plugin

    canonicalize = get_broker_plugin(broker_type).canonicalize_symbol
    return {symbol: canonicalize(symbol) for symbol in symbols}


async def read_account_target(account: Account, snapshot: dict[str, Any] | None) -> dict[str, Any]:
    """按确切目标快照读取并投影证据。"""
    from axile.brokers.rebalance_signal import SIGNAL_BROKER

    broker_type = account.broker_type
    if snapshot is None or (broker_type == SIGNAL_BROKER and snapshot.get("signal_quantities") is not None):
        return project_target_view(json.dumps({"snapshot": snapshot}, ensure_ascii=False), broker_type)
    return await native_operation(
        "account_target_view",
        {
            "broker_type": broker_type,
            "account_id": account.id,
            "portfolio_id": account.portfolio_id,
            "snapshot_id": snapshot["id"],
        },
        canonical_target_symbols,
    )

"""目标展示和持仓对账共用原生的冻结数量投影。"""

from __future__ import annotations

import json
from typing import Any

from axile.server._native import _core
from axile.server.db.models.account import AccountContext
from axile.server.native_store import native_operation
from axile.server.target_weight_snapshots import target_snapshot_public


def canonical_target_symbols(channel: str, symbols: list[str]) -> dict[str, str]:
    """一次解析一份冻结证据所需的合约别名。"""
    from axile.channels import get_channel

    canonicalize = get_channel(channel).canonicalize_symbol
    return {symbol: canonicalize(symbol) for symbol in symbols}


async def read_account_target(account: AccountContext, snapshot: dict[str, Any] | None) -> dict[str, Any]:
    """按确切目标快照读取并投影证据。"""
    if snapshot is None:
        return target_snapshot_public(None, weight_kind="normalized")
    from axile.channels.rebalance_signal import SIGNAL_CHANNEL

    channel = account.trade_channel
    if channel == SIGNAL_CHANNEL:
        return _core.project_target_view(json.dumps({"snapshot": snapshot}, ensure_ascii=False), SIGNAL_CHANNEL)
    return await native_operation(
        "account_target_view",
        {
            "channel": channel,
            "pairs": [
                {
                    "account_id": snapshot["account_id"],
                    "portfolio_id": snapshot["portfolio_id"],
                    "snapshot_id": snapshot["id"],
                }
            ],
        },
        canonical_target_symbols,
    )

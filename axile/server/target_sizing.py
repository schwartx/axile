"""目标展示和持仓对账共用原生的冻结数量投影。"""

from __future__ import annotations

import json
from typing import Any

from axile.server._native._core import project_target_view
from axile.server.native_store import native_operation


def canonical_target_symbols(channel: str, symbols: list[str]) -> dict[str, str]:
    """一次解析一份冻结证据所需的合约别名。"""
    from axile.channels import get_channel

    canonicalize = get_channel(channel).canonicalize_symbol
    return {symbol: canonicalize(symbol) for symbol in symbols}


async def read_account_target(account: object, snapshot: dict[str, Any] | None) -> dict[str, Any]:
    """按确切目标快照读取并投影证据。"""
    from axile.channels.rebalance_signal import SIGNAL_CHANNEL

    channel = getattr(account, "trade_channel")
    if snapshot is None or (channel == SIGNAL_CHANNEL and snapshot.get("signal_quantities") is not None):
        return project_target_view(json.dumps({"snapshot": snapshot}, ensure_ascii=False), channel)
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

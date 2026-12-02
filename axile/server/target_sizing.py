"""目标展示和持仓对账共用原生的冻结数量投影。"""

from __future__ import annotations

import json
from collections.abc import Callable
from typing import Any

from axile.server._native import _core
from axile.server.native_store import native_operation
from axile.server.target_weight_snapshots import target_snapshot_public


def canonical_target_symbols(channel: str, symbols: list[str]) -> dict[str, str]:
    """一次解析一份冻结证据所需的合约别名。"""
    from axile.channels import get_channel

    canonicalize = get_channel(channel).canonicalize_symbol
    return {symbol: canonicalize(symbol) for symbol in symbols}


def resolve_account_target(bundle: dict[str, Any], canonicalize: Callable[[str], str]) -> dict[str, Any]:
    """投影显式提供的冻结证据，与数据库读取共用选择规则。"""
    return _core.project_target_view(
        json.dumps(bundle, ensure_ascii=False),
        "",
        lambda _channel, symbols: {symbol: canonicalize(symbol) for symbol in symbols},
    )


def resolve_signal_target(snapshot: dict[str, Any] | None) -> dict[str, Any]:
    """读取信号快照自带的目标数量。"""
    from axile.channels.rebalance_signal import SIGNAL_CHANNEL

    return _core.project_target_view(json.dumps({"snapshot": snapshot}, ensure_ascii=False), SIGNAL_CHANNEL)


async def read_account_target(account: object, snapshot: dict[str, Any] | None) -> dict[str, Any]:
    """按确切目标快照读取并投影证据。"""
    if snapshot is None:
        return target_snapshot_public(None, weight_kind="normalized")
    from axile.channels.rebalance_signal import SIGNAL_CHANNEL

    channel = getattr(account, "trade_channel")
    if channel == SIGNAL_CHANNEL:
        return resolve_signal_target(snapshot)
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

"""清仓执行场景."""

from typing import Any

from axile.common.serialization import to_payload
from axile.server.db.models.account import AccountContext
from axile.server.execution.execution_algorithms import resolve_empty_positions_algorithm
from axile.server.execution.recovery import pending_recovery


async def prepare_clear_positions(
    account: AccountContext, algorithm: dict[str, object] | None = None
) -> dict[str, Any]:
    """解析清仓算法、通知和恢复参数。"""
    resolved_algorithm = resolve_empty_positions_algorithm(account, algorithm)
    return {
        "trade_rules": account.trade_rules,
        "futures_close_policy": to_payload(account.futures_close_policy),
        "algorithm": resolved_algorithm,
        "server_notification": bool(account.execution_notification_code),
        "feishu_account": {
            "id": account.id,
            "name": account.name,
            "market": account.market,
            "trade_channel": str(account.trade_channel),
            "brokerage": account.brokerage,
            "remark": account.remark,
            "portfolio_id": account.portfolio_id,
            "weight_precision": account.weight_precision,
            "long_leverage": account.long_leverage,
            "short_leverage": account.short_leverage,
        },
        **await pending_recovery(account),
    }

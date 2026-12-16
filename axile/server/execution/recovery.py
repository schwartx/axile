"""调仓与清仓共用的历史恢复输入。"""

from axile.server.db.models.account import AccountContext
from axile.server.native_store import native_operation


async def pending_recovery(account: AccountContext) -> dict[str, object]:
    """CTP 在登录时恢复未回报的报单，不从历史执行结果推算委托或持仓。"""
    if str(account.trade_channel) == "ctp":
        return {}
    return {
        op: await native_operation("execution_read", {"op": op, "account_id": account.id})
        for op in ("pending_order_terminals", "pending_positions")
    }

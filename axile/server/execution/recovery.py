"""调仓与清仓共用的待核对委托和持仓。"""

from axile.executor.trading_calendar import TradingSession
from axile.server.native_store import native_operation_sync


def pending_recovery(account_id: int, session: TradingSession | None) -> dict[str, object]:
    """按渠道提供的会话范围读取未决委托和待确认持仓。"""
    scope: dict[str, object] = {"account_id": account_id}
    if session is not None:
        scope["trading_day"] = session.day.strftime("%Y%m%d")
        scope["session_start_us"] = int(session.start.timestamp()) * 1_000_000
    return {
        op: native_operation_sync("execution_read", {"op": op, **scope})
        for op in ("pending_order_terminals", "pending_positions")
    }

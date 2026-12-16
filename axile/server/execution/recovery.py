"""调仓与清仓共用的待核对委托和持仓。"""

from datetime import date, datetime, time, timedelta
from typing import cast

from axile.channels.gm_sessions import SHANGHAI
from axile.channels.schedule_clock import CN_FUTURES_NIGHT_PREPARE
from axile.server.db.models.account import AccountContext
from axile.server.native_store import native_call, native_operation_sync
from axile.server.trading_calendar import CalendarDecisionStatus, evaluate_channel_calendar_day


def _session_start_us(day: date) -> int:
    # 周一的夜盘从周五开始。节前无夜盘时从交易日零点算起。
    previous = day - timedelta(days=3 if day.weekday() == 0 else 1)
    if evaluate_channel_calendar_day("ctp", previous).status == CalendarDecisionStatus.AVAILABLE_CLOSED:
        start = datetime.combine(day, time.min, SHANGHAI)
    else:
        start = datetime.combine(previous, CN_FUTURES_NIGHT_PREPARE, SHANGHAI)
    return int(start.timestamp()) * 1_000_000


def pending_recovery(account_id: int, trading_day: str | None = None) -> dict[str, object]:
    """只有 CTP 会话按柜台交易日缩小恢复范围。"""
    scope: dict[str, object] = {"account_id": account_id}
    if trading_day:
        scope.update(trading_day=trading_day, session_start_us=_session_start_us(date.fromisoformat(trading_day)))
    return {
        op: native_operation_sync("execution_read", {"op": op, **scope})
        for op in ("pending_order_terminals", "pending_positions")
    }


async def initial_recovery(account: AccountContext) -> dict[str, object]:
    """CTP 等 worker 取得真实交易日后再读，避免把跨日委托放进执行输入。"""
    if str(account.trade_channel) == "ctp":
        return {}
    return await native_call(pending_recovery, cast(int, account.id))

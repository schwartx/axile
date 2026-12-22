"""账户详情与未来触发时间。"""

from __future__ import annotations

from datetime import datetime
from typing import Any

from fastapi import APIRouter, Response

from axile.algorithms.utils.clock import SCHEDULER_TIMEZONE, clock_now
from axile.brokers.rebalance_signal import schedule_broker
from axile.main.api.routes.account_support import _account_operation, _account_read_request
from axile.main.api.routes.history.schedule import preview_for
from axile.shared.db.models import Account
from axile.shared.serialization import from_payload

router = APIRouter()


@router.get(
    "/{account_id:int}",
    response_model=None,
)
async def account_info(account_id: int) -> Response:
    """获取账户详情."""
    return Response(
        content=await _account_operation("account_info_json", _account_read_request() | {"account_id": account_id}),
        media_type="application/json",
    )


@router.get(
    "/{account_id}/next_run_time",
    response_model=None,
)
async def account_next_run_time(
    account_id: int,
) -> dict[str, Any]:
    """
    获取账户未来三次调度执行时间.

    Parameters
    ----------
    account_id : int
        账户 ID。

    Returns
    -------
    dict[str, Any]
        账户的调度状态与未来触发时间。

    Raises
    ------
    HTTPException
        账户不存在时抛出 404。

    """
    context = await _account_operation("account_next_run_context", {"account_id": account_id})
    account = from_payload(Account, context["account"])
    now = clock_now(tz=SCHEDULER_TIMEZONE)
    active = account.is_started and not account.archived_at and account.portfolio_id and account.cron_expr.strip()
    runs, executions = [], []
    if active:
        preview = preview_for(schedule_broker(account), account.cron_expr, account.broker_options, account.supplement)
        runs, executions = preview.next_times(now.replace(tzinfo=None))
        if account.supplement:
            pending = (datetime.fromisoformat(at) for at in context["pending_scheduled_at"])
            executions = sorted(set(executions).union(at for at in pending if at > now))[:3]
    return {
        "account_id": account_id,
        "is_scheduled": bool(active),
        "next_run_time": runs[0].isoformat() if runs else None,
        "next_run_times": [at.isoformat() for at in runs],
        "next_execution_times": [at.isoformat() for at in executions],
    }

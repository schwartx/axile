"""账户详情与未来触发时间。"""

from __future__ import annotations

from datetime import datetime, time, timedelta
from typing import Any, cast

from fastapi import APIRouter, Response

from axile.brokers.gm_sessions import GMSessionSettings
from axile.brokers.rebalance_signal import schedule_broker as market_broker
from axile.brokers.schedule_clock import SCHEDULER_TIMEZONE
from axile.common.broker_type import BrokerType
from axile.common.market_calendar import CalendarDecisionStatus, evaluate_broker_calendar_moment, schedule_windows
from axile.common.schedule import account_cron
from axile.common.serialization import from_payload
from axile.executor.algorithms.utils.clock import clock_now
from axile.server.api.routes.account_support import _account_operation, _account_read_request
from axile.server.db.models import Account

router = APIRouter()


def _next_run_times(trigger, current, *, limit: int = 3) -> list[str]:
    result: list[str] = []
    while current is not None and len(result) < limit:
        encoded = current.isoformat()
        if not result or result[-1] != encoded:
            result.append(encoded)
        current = trigger.next(current, exclusive=True)
    return result


def _next_execution_times(
    trigger, current, broker_type: BrokerType | str, *, gm_sessions: GMSessionSettings | None = None, limit: int = 3
) -> list[str]:
    """按轻量交易日历过滤未来真正会执行的触发时间。"""
    if current is None:
        return []

    result: list[str] = []
    first_day = current.astimezone(SCHEDULER_TIMEZONE).date()
    last_day = first_day + timedelta(days=400)
    while current is not None and len(result) < limit:
        local_time = current.astimezone(SCHEDULER_TIMEZONE)
        calendar_day = local_time.date()
        if calendar_day > last_day:
            break
        decision = evaluate_broker_calendar_moment(
            broker_type, local_time, windows=schedule_windows(broker_type, gm_sessions)
        )
        if decision.status not in {CalendarDecisionStatus.AVAILABLE_CLOSED, CalendarDecisionStatus.UNAVAILABLE}:
            result.append(current.isoformat())
            current = trigger.next(current, exclusive=True)
            continue
        if decision.reason_code == "CALENDAR.SESSION_CLOSED":
            current = trigger.next(current, exclusive=True)
            continue
        next_day = datetime.combine(calendar_day + timedelta(days=1), time.min, tzinfo=SCHEDULER_TIMEZONE)
        current = trigger.next(next_day)
    return result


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
    trigger = account_cron(account)
    first = trigger.next(clock_now(tz=SCHEDULER_TIMEZONE)) if trigger else None
    next_run_times = _next_run_times(trigger, first)
    schedule_broker = market_broker(account)
    next_execution_times = (
        _next_execution_times(
            trigger,
            first,
            schedule_broker,
            gm_sessions=GMSessionSettings.from_broker_options(account.broker_options),
        )
        if trigger is not None
        else []
    )
    if account.supplement and trigger is not None:
        from axile.server.api.routes.history.schedule import SchedulePreviewRequest, schedule_preview

        preview = await schedule_preview(
            SchedulePreviewRequest(
                broker_type=cast("BrokerType", schedule_broker),
                cron_expr=account.cron_expr,
                supplement=account.supplement,
                broker_options=account.broker_options,
                limit=30,
            )
        )
        now = clock_now(tz=SCHEDULER_TIMEZONE)
        times = {
            item["scheduled_at"]
            for item in preview["items"]
            if item["action"] == "execute" and (item["base_scheduled_at"] is None or item["base_scheduled_at"] >= now)
        }
        times.update(
            datetime.fromisoformat(scheduled_at)
            for scheduled_at in context["pending_scheduled_at"]
            if datetime.fromisoformat(scheduled_at) > now
        )
        next_execution_times = [value.isoformat() for value in sorted(times)[:3]]
    return {
        "account_id": account_id,
        "is_scheduled": trigger is not None,
        "next_run_time": next_run_times[0] if next_run_times else None,
        "next_run_times": next_run_times,
        "next_execution_times": next_execution_times,
    }

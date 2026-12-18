"""账户排程预览与统一活动流接口。"""

from __future__ import annotations

from dataclasses import dataclass, field
from datetime import datetime
from typing import Annotated, Any

from apscheduler.triggers.cron import CronTrigger  # type: ignore[import-not-found]
from fastapi import APIRouter, Depends, HTTPException, Query, Response, status
from msgspec import Meta

from axile.channels import get_channel
from axile.channels.gm_sessions import GMSessionSettings
from axile.channels.schedule_settings import validate_schedule_options
from axile.common.china_stock import STOCK_SPECIAL_WINDOWS, stock_phase
from axile.common.serialization import provided_fields
from axile.common.trade_channel import TradeChannel
from axile.common.trading_calendar import SHINNY_COVERAGE_START, shinny_coverage_end
from axile.executor.algorithms.utils.clock import clock_now
from axile.server._native import _core
from axile.server.api.inputs import PageLimit, json_body
from axile.server.api.responses import analysis_json
from axile.server.cron import SCHEDULER_TIMEZONE, effective_triggers, is_blank_cron_expr
from axile.server.db.models.account_settings import SupplementSettings
from axile.server.supplement_plan import plan_supplements
from axile.server.trading_calendar import (
    CalendarDecisionStatus,
    evaluate_channel_calendar_moment,
    schedule_windows,
)

router = APIRouter()


@dataclass(kw_only=True)
class SchedulePreviewRequest:
    """未来原始 Cron 触发点的只读预览请求。"""

    trade_channel: TradeChannel
    cron_expr: str
    channel_options: dict[str, dict[str, Any]] = field(default_factory=dict)
    supplement: SupplementSettings | None = None
    scheduled_ats: (
        Annotated[
            list[Annotated[datetime, Meta(tz=True)]],
            Meta(min_length=1, max_length=100, description="仅重算指定基础触发的补发摘要，不推进预览游标"),
        ]
        | None
    ) = field(default=None)
    after: Annotated[datetime, Meta(tz=True)] | None = None
    limit: Annotated[int, Meta(ge=1, le=100)] = field(default=5)

    __forbid_unknown__ = True

    def validate(self) -> None:
        """在输入入口检查本对象的业务约束。"""
        if "channel_options" in provided_fields(self):
            object.__setattr__(self, "channel_options", validate_schedule_options(self.channel_options))


def _field_error(field: str, message: str) -> HTTPException:
    return HTTPException(
        status_code=status.HTTP_422_UNPROCESSABLE_CONTENT,
        detail=[{"type": "value_error", "loc": ["body", field], "msg": message, "input": None}],
    )


def _next_schedule_times(
    triggers: list[CronTrigger],
    *,
    start: datetime,
    limit: int,
    exclusive: bool = False,
) -> list[datetime]:
    """合并多个 CronTrigger，按北京时间返回去重后的未来触发点。"""
    next_values = [trigger.get_next_fire_time(None, start) for trigger in triggers]
    if exclusive:
        for index, value in enumerate(next_values):
            while value is not None and value <= start:
                value = triggers[index].get_next_fire_time(value, value)
            next_values[index] = value
    result: list[datetime] = []
    while len(result) < limit:
        candidates = [value for value in next_values if value is not None]
        if not candidates:
            break
        current = min(candidates)
        result.append(current)
        for index, value in enumerate(next_values):
            if value == current:
                next_values[index] = triggers[index].get_next_fire_time(current, current)
    return result


def _calendar_summary(channel: TradeChannel, current: datetime) -> dict[str, Any]:
    """返回渠道当前使用的 Shinny 日历摘要。"""
    declaration = get_channel(str(channel)).descriptor.calendar
    if declaration is None:
        return {
            "requirement": "not_required",
            "availability": "not_required",
            "unavailable_reason": None,
            "calendar_id": None,
            "label": None,
            "coverage_start": None,
            "coverage_end": None,
        }
    decision = evaluate_channel_calendar_moment(channel, current)
    return {
        "requirement": "required",
        "availability": "unavailable" if decision.status is CalendarDecisionStatus.UNAVAILABLE else "available",
        "unavailable_reason": decision.unavailable_reason,
        "calendar_id": declaration.calendar_id,
        "label": declaration.label,
        "coverage_start": SHINNY_COVERAGE_START,
        "coverage_end": shinny_coverage_end(),
    }


def _phase_label(channel: TradeChannel, moment: datetime) -> str | None:
    if str(channel) != "gm":
        return None
    phase = stock_phase(moment)
    return STOCK_SPECIAL_WINDOWS[phase][2] if phase in STOCK_SPECIAL_WINDOWS else None


@router.post("/schedule-preview", response_model=None)
async def schedule_preview(
    payload: Annotated[SchedulePreviewRequest, Depends(json_body(SchedulePreviewRequest))],
) -> dict[str, Any]:
    """按时间游标只读预览未来 Cron 触发点及其交易日历动作。"""
    try:
        get_channel(str(payload.trade_channel))
        sessions = GMSessionSettings.from_channel_options(payload.channel_options)
        windows = schedule_windows(payload.trade_channel, sessions)
    except (KeyError, ValueError) as exc:
        raise _field_error("trade_channel", str(exc)) from exc

    evaluated_at = clock_now(tz=SCHEDULER_TIMEZONE)
    calendar = _calendar_summary(payload.trade_channel, evaluated_at)
    if is_blank_cron_expr(payload.cron_expr):
        return {
            "timezone": "Asia/Shanghai",
            "evaluated_at": evaluated_at,
            "calendar": calendar,
            "items": [],
            "next_cursor": None,
            "has_more": False,
        }
    try:
        triggers = effective_triggers(payload.cron_expr, payload.trade_channel, sessions)
    except ValueError as exc:
        raise _field_error("cron_expr", str(exc)) from exc

    skipped_statuses = {CalendarDecisionStatus.AVAILABLE_CLOSED, CalendarDecisionStatus.UNAVAILABLE}

    def expand_base(base: datetime) -> tuple[list[datetime], Any]:
        decision = evaluate_channel_calendar_moment(payload.trade_channel, base, windows=windows)
        if payload.supplement is None or decision.status in skipped_statuses:
            return [base], decision
        points, _ = plan_supplements(payload.trade_channel, payload.cron_expr, payload.supplement, base, sessions)
        return points, decision

    def preview_item(moment: datetime, decision: Any, *, base_count: int | None = None) -> dict[str, Any]:
        return {
            "scheduled_at": moment,
            "base_scheduled_at": moment if base_count is not None else None,
            "index": 0,
            "effective_count": base_count or 0,
            "is_last": not base_count,
            "calendar_day": decision.day,
            "calendar_status": decision.status,
            "action": "skip" if decision.status in skipped_statuses else "execute",
            "unavailable_reason": decision.unavailable_reason,
            "calendar_id": decision.calendar_id,
            "label": decision.label,
            "reason_code": decision.reason_code,
            "phase_label": _phase_label(payload.trade_channel, moment),
        }

    items = []
    if payload.scheduled_ats is not None:
        bases = sorted({value.astimezone(SCHEDULER_TIMEZONE) for value in payload.scheduled_ats})
        for base in bases:
            points, decision = expand_base(base)
            items.append(preview_item(base, decision, base_count=len(points) - 1))
        return {
            "timezone": "Asia/Shanghai",
            "evaluated_at": evaluated_at,
            "calendar": calendar,
            "items": items,
            "next_cursor": None,
            "has_more": False,
        }

    start = payload.after.astimezone(SCHEDULER_TIMEZONE) if payload.after is not None else evaluated_at
    metadata = {}
    if payload.supplement:
        # 包含游标所在旧组的未来补发，再合并基础触发；旧组不从 cron 反推。
        from datetime import timedelta

        lookback = start - timedelta(minutes=payload.supplement.count * payload.supplement.interval_minutes)
        bases = _next_schedule_times(
            triggers, start=lookback, limit=(payload.supplement.count + 1) * (payload.limit + 2)
        )
        expanded = []
        for base in bases:
            points, _ = expand_base(base)
            for index, point in enumerate(points):
                if point > start or (payload.after is None and point == start):
                    expanded.append(point)
                    metadata[point] = {
                        "base_scheduled_at": base,
                        "index": index,
                        "effective_count": len(points) - 1,
                        "is_last": index == len(points) - 1,
                    }
        scheduled = sorted(set(expanded))[: payload.limit + 1]
    else:
        scheduled = _next_schedule_times(
            triggers, start=start, limit=payload.limit + 1, exclusive=payload.after is not None
        )
    has_more = len(scheduled) > payload.limit
    page = scheduled[: payload.limit]
    for scheduled_at in page:
        local_time = scheduled_at.astimezone(SCHEDULER_TIMEZONE)
        decision = evaluate_channel_calendar_moment(payload.trade_channel, local_time, windows=windows)
        items.append({**preview_item(local_time, decision), **metadata.get(scheduled_at, {})})
    return {
        "timezone": "Asia/Shanghai",
        "evaluated_at": evaluated_at,
        "calendar": calendar,
        "items": items,
        "next_cursor": items[-1]["scheduled_at"] if items else None,
        "has_more": has_more,
    }


@router.get("/{account_id}/activity/symbols", response_model=None)
async def account_activity_symbols(
    account_id: int,
    since: str,
    until: str,
    symbol: Annotated[str | None, Query()] = None,
) -> Response:
    """从原生读快照返回品种汇总及所选品种成交。"""
    return await analysis_json(_core.activity_symbols, account_id, since, until, symbol or None)


@router.get("/{account_id}/activity", response_model=None)
async def account_activity(
    account_id: int,
    skip: int = Query(0, ge=0, le=2**63 - 1),
    limit: PageLimit = 100,
    since: Annotated[str | None, Query()] = None,
    until: Annotated[str | None, Query()] = None,
) -> Response:
    """从同一原生读快照返回执行与休市混排页。"""
    return await analysis_json(_core.journal, account_id, skip, limit, since, until)


__all__ = ["SchedulePreviewRequest", "account_activity", "account_activity_symbols", "router"]

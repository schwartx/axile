"""账户排程预览接口。"""

from __future__ import annotations

from dataclasses import dataclass, field
from datetime import datetime
from typing import Annotated, Any

from fastapi import APIRouter, Depends, HTTPException, status
from msgspec import Meta

from axile.algorithms.utils.clock import clock_now
from axile.brokers import get_broker_plugin
from axile.brokers.gm_sessions import GMSessionSettings
from axile.brokers.schedule_clock import SCHEDULER_TIMEZONE
from axile.brokers.schedule_settings import validate_schedule_options
from axile.main.api.inputs import json_body
from axile.main.supplement_plan import plan_supplements
from axile.shared.china_stock import STOCK_SPECIAL_WINDOWS, stock_phase
from axile.shared.cron import Cron
from axile.shared.db.models.account_settings import SupplementSettings
from axile.shared.market_calendar import (
    CalendarDecisionStatus,
    evaluate_broker_calendar_moment,
    schedule_windows,
)
from axile.shared.models.account_config import prepare_broker_type
from axile.shared.schedule import effective_cron
from axile.shared.serialization import provided_fields
from axile.shared.trading_calendar import SHINNY_COVERAGE_START, shinny_coverage_end

router = APIRouter()


@dataclass(kw_only=True)
class SchedulePreviewRequest:
    """未来原始 Cron 触发点的只读预览请求。"""

    broker_type: str
    cron_expr: str
    broker_options: dict[str, dict[str, Any]] = field(default_factory=dict)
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
    prepare = staticmethod(prepare_broker_type)

    def validate(self) -> None:
        """在输入入口检查本对象的业务约束。"""
        if "broker_options" in provided_fields(self):
            object.__setattr__(self, "broker_options", validate_schedule_options(self.broker_options))


def _field_error(field: str, message: str) -> HTTPException:
    return HTTPException(
        status_code=status.HTTP_422_UNPROCESSABLE_CONTENT,
        detail=[{"type": "value_error", "loc": ["body", field], "msg": message, "input": None}],
    )


def _next_schedule_times(
    cron: Cron,
    *,
    start: datetime,
    limit: int,
    exclusive: bool = False,
) -> list[datetime]:
    """按北京时间返回去重后的未来触发点。"""
    result = []
    for _ in range(limit):
        point = cron.next(start, exclusive=exclusive)
        if point is None:
            break
        result.append(point)
        start, exclusive = point, True
    return result


def _calendar_summary(broker_type: str, current: datetime) -> dict[str, Any]:
    """返回交易接口当前使用的 Shinny 日历摘要。"""
    declaration = get_broker_plugin(broker_type).descriptor.calendar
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
    decision = evaluate_broker_calendar_moment(broker_type, current)
    return {
        "requirement": "required",
        "availability": "unavailable" if decision.status is CalendarDecisionStatus.UNAVAILABLE else "available",
        "unavailable_reason": decision.unavailable_reason,
        "calendar_id": declaration.calendar_id,
        "label": declaration.label,
        "coverage_start": SHINNY_COVERAGE_START,
        "coverage_end": shinny_coverage_end(),
    }


def _phase_label(broker_type: str, moment: datetime) -> str | None:
    if broker_type != "gm":
        return None
    phase = stock_phase(moment)
    return STOCK_SPECIAL_WINDOWS[phase][2] if phase in STOCK_SPECIAL_WINDOWS else None


def _selected_base_preview(payload: SchedulePreviewRequest, base: datetime) -> dict[str, Any]:
    """只重算已有基础触发的补发摘要，保持原时间点及日历动作。"""
    local_time = base.astimezone(SCHEDULER_TIMEZONE)
    decision = evaluate_broker_calendar_moment(
        payload.broker_type,
        local_time,
        windows=schedule_windows(payload.broker_type, GMSessionSettings.from_broker_options(payload.broker_options)),
    )
    skipped = decision.status in {CalendarDecisionStatus.AVAILABLE_CLOSED, CalendarDecisionStatus.UNAVAILABLE}
    points = [local_time]
    if payload.supplement is not None and not skipped:
        points, _ = plan_supplements(
            payload.broker_type,
            payload.cron_expr,
            payload.supplement,
            local_time,
            GMSessionSettings.from_broker_options(payload.broker_options),
        )
    return {
        "scheduled_at": local_time,
        "base_scheduled_at": local_time,
        "index": 0,
        "effective_count": len(points) - 1,
        "is_last": len(points) == 1,
        "calendar_day": decision.day,
        "calendar_status": decision.status,
        "action": "skip" if skipped else "execute",
        "unavailable_reason": decision.unavailable_reason,
        "calendar_id": decision.calendar_id,
        "label": decision.label,
        "reason_code": decision.reason_code,
        "phase_label": _phase_label(payload.broker_type, local_time),
    }


@router.post("/schedule-preview", response_model=None)
async def schedule_preview(
    payload: Annotated[SchedulePreviewRequest, Depends(json_body(SchedulePreviewRequest))],
) -> dict[str, Any]:
    """按时间游标只读预览未来 Cron 触发点及其交易日历动作。"""
    try:
        get_broker_plugin(payload.broker_type)
        schedule_windows(payload.broker_type, GMSessionSettings.from_broker_options(payload.broker_options))
    except (KeyError, ValueError) as exc:
        raise _field_error("broker_type", str(exc)) from exc

    evaluated_at = clock_now(tz=SCHEDULER_TIMEZONE)
    calendar = _calendar_summary(payload.broker_type, evaluated_at)
    try:
        cron = effective_cron(
            payload.cron_expr,
            payload.broker_type,
            GMSessionSettings.from_broker_options(payload.broker_options),
        )
    except ValueError as exc:
        raise _field_error("cron_expr", str(exc)) from exc

    if cron is None:
        return {
            "timezone": "Asia/Shanghai",
            "evaluated_at": evaluated_at,
            "calendar": calendar,
            "items": [],
            "next_cursor": None,
            "has_more": False,
        }
    if payload.scheduled_ats is not None:
        bases = sorted({value.astimezone(SCHEDULER_TIMEZONE) for value in payload.scheduled_ats})
        return {
            "timezone": "Asia/Shanghai",
            "evaluated_at": evaluated_at,
            "calendar": calendar,
            "items": [_selected_base_preview(payload, base) for base in bases],
            "next_cursor": None,
            "has_more": False,
        }

    start = payload.after.astimezone(SCHEDULER_TIMEZONE) if payload.after is not None else evaluated_at
    scheduled = _next_schedule_times(
        cron,
        start=start,
        limit=payload.limit + 1,
        exclusive=payload.after is not None,
    )
    metadata = {}
    if payload.supplement:
        # 包含游标所在旧组的未来补发，再合并基础触发；旧组不从 cron 反推。
        from datetime import timedelta

        lookback = start - timedelta(minutes=payload.supplement.count * payload.supplement.interval_minutes)
        bases = _next_schedule_times(cron, start=lookback, limit=(payload.supplement.count + 1) * (payload.limit + 2))
        expanded = []
        for base in bases:
            decision = evaluate_broker_calendar_moment(
                payload.broker_type,
                base,
                windows=schedule_windows(
                    payload.broker_type, GMSessionSettings.from_broker_options(payload.broker_options)
                ),
            )
            points = [base]
            if decision.status not in {CalendarDecisionStatus.AVAILABLE_CLOSED, CalendarDecisionStatus.UNAVAILABLE}:
                points, _ = plan_supplements(
                    payload.broker_type,
                    payload.cron_expr,
                    payload.supplement,
                    base,
                    GMSessionSettings.from_broker_options(payload.broker_options),
                )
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
    has_more = len(scheduled) > payload.limit
    page = scheduled[: payload.limit]
    items = []
    for scheduled_at in page:
        local_time = scheduled_at.astimezone(SCHEDULER_TIMEZONE)
        decision = evaluate_broker_calendar_moment(
            payload.broker_type,
            local_time,
            windows=schedule_windows(
                payload.broker_type, GMSessionSettings.from_broker_options(payload.broker_options)
            ),
        )
        items.append(
            {
                "scheduled_at": local_time,
                "base_scheduled_at": None,
                "index": 0,
                "effective_count": 0,
                "is_last": True,
                "calendar_day": decision.day,
                "calendar_status": decision.status,
                "action": "skip"
                if decision.status in {CalendarDecisionStatus.AVAILABLE_CLOSED, CalendarDecisionStatus.UNAVAILABLE}
                else "execute",
                "unavailable_reason": decision.unavailable_reason,
                "calendar_id": decision.calendar_id,
                "label": decision.label,
                "reason_code": decision.reason_code,
                "phase_label": _phase_label(payload.broker_type, local_time),
                **metadata.get(scheduled_at, {}),
            }
        )
    return {
        "timezone": "Asia/Shanghai",
        "evaluated_at": evaluated_at,
        "calendar": calendar,
        "items": items,
        "next_cursor": items[-1]["scheduled_at"] if items else None,
        "has_more": has_more,
    }


__all__ = ["SchedulePreviewRequest", "router"]

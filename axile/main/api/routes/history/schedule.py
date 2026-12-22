"""账户排程预览接口。"""

from __future__ import annotations

from dataclasses import dataclass, field
from datetime import datetime
from typing import Annotated, Any

from fastapi import APIRouter, Depends, HTTPException, status
from msgspec import Meta

from axile.algorithms.utils.clock import SCHEDULER_TIMEZONE, clock_now
from axile.brokers import get_broker_plugin
from axile.brokers.gm_sessions import GMSessionSettings
from axile.brokers.schedule_settings import validate_schedule_options
from axile.main.api.inputs import json_body
from axile.shared._native import _trading
from axile.shared.china_stock import STOCK_SPECIAL_WINDOWS
from axile.shared.db.models.account_settings import SupplementSettings
from axile.shared.market_calendar import market_settings
from axile.shared.models.account_config import prepare_broker_type
from axile.shared.serialization import provided_fields
from axile.shared.trading_calendar import CHINA_COVERAGE_END, CHINA_COVERAGE_START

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


def _local(value: datetime) -> datetime:
    """在 API 边界转换为原生调度器使用的上海本地时刻。"""
    return value.astimezone(SCHEDULER_TIMEZONE).replace(tzinfo=None)


def preview_for(
    broker_type: str, cron_expr: str, options: dict, supplement: SupplementSettings | None
) -> _trading.SchedulePreview:
    """使用与账户相同的插件市场声明和已校验的调度参数。"""
    try:
        descriptor = get_broker_plugin(broker_type).descriptor
        if sessions := GMSessionSettings.from_broker_options(options):
            sessions.validate_broker(broker_type)
    except (KeyError, ValueError) as exc:
        raise _field_error("broker_type", str(exc)) from exc
    try:
        return _trading.SchedulePreview(
            broker_type,
            market_settings(descriptor),
            {"cron_expr": cron_expr, "broker_options": options},
            (supplement.count, supplement.interval_minutes) if supplement else None,
        )
    except ValueError as exc:
        raise _field_error("cron_expr", str(exc)) from exc


@router.post("/schedule-preview", response_model=None)
async def schedule_preview(
    payload: Annotated[SchedulePreviewRequest, Depends(json_body(SchedulePreviewRequest))],
) -> dict[str, Any]:
    """按时间游标只读预览未来触发点及其交易日历动作。"""
    preview = preview_for(payload.broker_type, payload.cron_expr, payload.broker_options, payload.supplement)
    now = clock_now(tz=SCHEDULER_TIMEZONE)
    calendar = get_broker_plugin(payload.broker_type).descriptor.calendar
    unavailable = preview.status(_local(now)) == "unavailable"
    selected = sorted({_local(value) for value in payload.scheduled_ats}) if payload.scheduled_ats else None
    items = preview.page(_local(payload.after or now), payload.after is not None, payload.limit + 1, selected)
    has_more = selected is None and len(items) > payload.limit
    if has_more:
        items.pop()
    for item in items:
        phase = item.pop("phase")
        item["phase_label"] = (
            STOCK_SPECIAL_WINDOWS[phase]["label"]
            if payload.broker_type == "gm" and phase in STOCK_SPECIAL_WINDOWS
            else None
        )
    return {
        "timezone": str(SCHEDULER_TIMEZONE),
        "evaluated_at": now,
        "calendar": {
            "requirement": "required" if calendar else "not_required",
            "availability": ("unavailable" if unavailable else "available") if calendar else "not_required",
            "unavailable_reason": "uncovered" if unavailable else None,
            "calendar_id": calendar.calendar_id if calendar else None,
            "label": calendar.label if calendar else None,
            "coverage_start": CHINA_COVERAGE_START if calendar else None,
            "coverage_end": CHINA_COVERAGE_END if calendar else None,
        },
        "items": items,
        "next_cursor": items[-1]["scheduled_at"] if items and selected is None else None,
        "has_more": has_more,
    }


__all__ = ["SchedulePreviewRequest", "schedule_preview"]

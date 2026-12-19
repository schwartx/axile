"""按渠道声明评估轻量交易日历。"""

from __future__ import annotations

from dataclasses import dataclass
from datetime import date, datetime, timedelta
from enum import StrEnum
from typing import Literal

from axile.channels import get_channel
from axile.channels.gm_sessions import GMSessionSettings
from axile.channels.schedule_clock import SCHEDULER_TIMEZONE, ClockWindow, parse_hhmm, window_contains
from axile.common.china_futures import is_regular_night_session_transition, next_trading_day, night_start
from axile.common.china_stock import STOCK_REGULAR_WINDOWS, STOCK_SPECIAL_WINDOWS
from axile.common.serialization import copy_data
from axile.common.trade_channel import TradeChannel
from axile.common.trading_calendar import CHINA_CALENDAR_ID, is_trading_day


def schedule_windows(channel: TradeChannel | str, sessions: GMSessionSettings | None = None) -> tuple[ClockWindow, ...]:
    """按账户选择组装自动交易窗，各阶段保留独立补发边界。"""
    if str(channel) != "gm":
        if sessions is not None:
            sessions.validate_channel(str(channel))
        return tuple((w.start, w.end) for w in get_channel(str(channel)).descriptor.schedule.windows)
    choice = sessions or GMSessionSettings()
    return (
        *STOCK_REGULAR_WINDOWS,
        *((start, end) for name, (start, end, _) in STOCK_SPECIAL_WINDOWS.items() if getattr(choice, name).enabled),
    )


class CalendarDecisionStatus(StrEnum):
    """渠道在指定自然日上的交易日历状态。"""

    AVAILABLE_OPEN = "available_open"
    AVAILABLE_CLOSED = "available_closed"
    UNAVAILABLE = "unavailable"
    NOT_REQUIRED = "not_required"


class CalendarUnavailableReason(StrEnum):
    """轻量交易日历无法作出判断的原因。"""

    UNCOVERED = "uncovered"
    READ_FAILED = "read_failed"


type CalendarSkipReason = Literal[
    "CALENDAR.CLOSED", "CALENDAR.NO_NIGHT_SESSION", "CALENDAR.SESSION_CLOSED", "CALENDAR.UNAVAILABLE"
]


@dataclass(kw_only=True)
class CalendarDayDecision:
    """一次渠道交易日历判断结果。"""

    channel: str
    day: date
    status: CalendarDecisionStatus
    unavailable_reason: CalendarUnavailableReason | None = None
    calendar_id: str | None = None
    label: str | None = None
    effective_is_open: bool | None = None
    reason_code: CalendarSkipReason | None = None
    closes_at: datetime | None = None

    def allows(self, now: datetime) -> bool:
        """已经判定的窗口只在截止时间之前有效。"""
        return self.status in (CalendarDecisionStatus.AVAILABLE_OPEN, CalendarDecisionStatus.NOT_REQUIRED) and (
            self.closes_at is None or now < self.closes_at
        )


def window_end(current: datetime, windows: tuple[ClockWindow, ...]) -> datetime | None:
    """连续市场无截止时间，窗外返回当前时刻。"""
    for start, end in windows:
        finish = parse_hhmm(end)
        if window_contains(parse_hhmm(start), finish, current.time()):
            stop = datetime.combine(current.date(), finish, current.tzinfo)
            return stop if stop > current else stop + timedelta(days=1)
    return current if windows else None


def evaluate_channel_calendar_day(
    channel: TradeChannel | str,
    day: date,
) -> CalendarDayDecision:
    """判断一个渠道在单个自然日上的日历可用性。"""
    channel_name = str(channel)
    declaration = get_channel(channel_name).descriptor.calendar
    if declaration is None:
        return CalendarDayDecision(channel=channel_name, day=day, status=CalendarDecisionStatus.NOT_REQUIRED)
    try:
        is_open = is_trading_day(day) if declaration.calendar_id == CHINA_CALENDAR_ID else None
    except Exception:  # noqa: BLE001 - 由调用方按 fail-open 契约决定是否执行
        return CalendarDayDecision(
            channel=channel_name,
            day=day,
            calendar_id=declaration.calendar_id,
            label=declaration.label,
            status=CalendarDecisionStatus.UNAVAILABLE,
            unavailable_reason=CalendarUnavailableReason.READ_FAILED,
        )
    if is_open is None:
        return CalendarDayDecision(
            channel=channel_name,
            day=day,
            calendar_id=declaration.calendar_id,
            label=declaration.label,
            status=CalendarDecisionStatus.UNAVAILABLE,
            unavailable_reason=CalendarUnavailableReason.UNCOVERED,
        )
    return CalendarDayDecision(
        channel=channel_name,
        day=day,
        calendar_id=declaration.calendar_id,
        label=declaration.label,
        status=(CalendarDecisionStatus.AVAILABLE_OPEN if is_open else CalendarDecisionStatus.AVAILABLE_CLOSED),
        effective_is_open=is_open,
    )


def evaluate_channel_calendar_moment(
    channel: TradeChannel | str,
    current: datetime,
    *,
    windows: tuple[ClockWindow, ...] | None = None,
) -> CalendarDayDecision:
    """按渠道时段把一次触发映射到交易日并判断是否执行。"""
    channel_name = str(channel)
    descriptor = get_channel(channel_name).descriptor
    clock_windows = (
        windows if windows is not None else tuple((window.start, window.end) for window in descriptor.schedule.windows)
    )
    current = current.astimezone(SCHEDULER_TIMEZONE) if current.tzinfo else current.replace(tzinfo=SCHEDULER_TIMEZONE)
    end = window_end(current, clock_windows)
    decision = _moment(channel, current, descriptor, end == current)
    decision.closes_at = end
    return decision


def _moment(channel, current, descriptor, outside):
    if outside:
        # 只把「今日开市」改写成市场缝；日历不可用 / 休市日保持原判定，避免盖掉 fail-open。
        decision = evaluate_channel_calendar_day(channel, current.date())
        if decision.status is CalendarDecisionStatus.AVAILABLE_OPEN:
            return copy_data(
                decision,
                update={
                    "status": CalendarDecisionStatus.AVAILABLE_CLOSED,
                    "effective_is_open": False,
                    "reason_code": "CALENDAR.SESSION_CLOSED",
                },
            )
        return decision
    session_start = (
        night_start(current)
        if descriptor.schedule.kind == "cn_futures" and descriptor.schedule.night is not None
        else None
    )
    if session_start is None:
        decision = evaluate_channel_calendar_day(channel, current.date())
        if decision.status is CalendarDecisionStatus.AVAILABLE_CLOSED:
            return copy_data(decision, update={"reason_code": "CALENDAR.CLOSED"})
        return decision

    nominal_day = session_start + timedelta(days=1)
    start_decision = evaluate_channel_calendar_day(channel, session_start)
    if start_decision.status is CalendarDecisionStatus.NOT_REQUIRED:
        return copy_data(start_decision, update={"day": nominal_day})
    if start_decision.status is CalendarDecisionStatus.UNAVAILABLE:
        return copy_data(start_decision, update={"day": nominal_day})
    if start_decision.status is CalendarDecisionStatus.AVAILABLE_CLOSED:
        return copy_data(start_decision, update={"reason_code": "CALENDAR.NO_NIGHT_SESSION"})

    def is_open(day: date) -> bool | None:
        nonlocal candidate
        candidate = evaluate_channel_calendar_day(channel, day)
        return candidate.effective_is_open

    candidate = start_decision
    trading_day = next_trading_day(session_start, is_open)
    if candidate.status is CalendarDecisionStatus.UNAVAILABLE:
        return candidate
    if trading_day is not None:
        if is_regular_night_session_transition(session_start, trading_day):
            return candidate
        return copy_data(
            candidate,
            update={
                "status": CalendarDecisionStatus.AVAILABLE_CLOSED,
                "effective_is_open": False,
                "reason_code": "CALENDAR.NO_NIGHT_SESSION",
            },
        )

    return copy_data(
        start_decision,
        update={
            "day": nominal_day,
            "status": CalendarDecisionStatus.AVAILABLE_CLOSED,
            "effective_is_open": False,
            "reason_code": "CALENDAR.NO_NIGHT_SESSION",
        },
    )


__all__ = [
    "CalendarDayDecision",
    "CalendarDecisionStatus",
    "CalendarSkipReason",
    "CalendarUnavailableReason",
    "evaluate_channel_calendar_day",
    "evaluate_channel_calendar_moment",
]

"""按交易接口声明评估轻量交易日历。"""

from __future__ import annotations

from dataclasses import dataclass
from datetime import date, datetime, timedelta
from enum import StrEnum
from typing import Literal

from axile.brokers import get_broker_plugin
from axile.brokers.gm_sessions import GMSessionSettings
from axile.brokers.schedule_clock import SCHEDULER_TIMEZONE, ClockWindow, parse_hhmm, window_contains
from axile.common.broker_type import BrokerType
from axile.common.china_futures import is_regular_night_session_transition, next_trading_day, night_start
from axile.common.china_stock import STOCK_REGULAR_WINDOWS, STOCK_SPECIAL_WINDOWS
from axile.common.trading_calendar import CHINA_CALENDAR_ID, is_trading_day


def schedule_windows(
    broker_type: BrokerType | str, sessions: GMSessionSettings | None = None
) -> tuple[ClockWindow, ...]:
    """按账户选择组装自动交易窗，各阶段保留独立补发边界。"""
    if str(broker_type) != "gm":
        if sessions is not None:
            sessions.validate_broker(str(broker_type))
        return tuple((w.start, w.end) for w in get_broker_plugin(str(broker_type)).descriptor.schedule.windows)
    choice = sessions or GMSessionSettings()
    return (
        *STOCK_REGULAR_WINDOWS,
        *((start, end) for name, (start, end, _) in STOCK_SPECIAL_WINDOWS.items() if getattr(choice, name).enabled),
    )


class CalendarDecisionStatus(StrEnum):
    """交易接口在指定自然日上的交易日历状态。"""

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
    """一次交易接口的交易日历判断结果。"""

    broker_type: str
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


def evaluate_broker_calendar_day(
    broker_type: BrokerType | str,
    day: date,
) -> CalendarDayDecision:
    """判断一个交易接口在单个自然日上的日历可用性。"""
    broker_name = str(broker_type)
    declaration = get_broker_plugin(broker_name).descriptor.calendar
    if declaration is None:
        return CalendarDayDecision(broker_type=broker_name, day=day, status=CalendarDecisionStatus.NOT_REQUIRED)
    decision = CalendarDayDecision(
        broker_type=broker_name,
        day=day,
        calendar_id=declaration.calendar_id,
        label=declaration.label,
        status=CalendarDecisionStatus.UNAVAILABLE,
    )
    try:
        is_open = is_trading_day(day) if declaration.calendar_id == CHINA_CALENDAR_ID else None
    except Exception:  # noqa: BLE001 - 读取出错和日历没有覆盖分别记录
        decision.unavailable_reason = CalendarUnavailableReason.READ_FAILED
        return decision
    if is_open is None:
        decision.unavailable_reason = CalendarUnavailableReason.UNCOVERED
    else:
        decision.status = CalendarDecisionStatus.AVAILABLE_OPEN if is_open else CalendarDecisionStatus.AVAILABLE_CLOSED
        decision.effective_is_open = is_open
    return decision


def evaluate_broker_calendar_moment(
    broker_type: BrokerType | str,
    current: datetime,
    *,
    windows: tuple[ClockWindow, ...] | None = None,
) -> CalendarDayDecision:
    """按交易接口时段把一次触发映射到交易日并判断是否执行。"""
    broker_name = str(broker_type)
    descriptor = get_broker_plugin(broker_name).descriptor
    clock_windows = (
        windows if windows is not None else tuple((window.start, window.end) for window in descriptor.schedule.windows)
    )
    current = current.astimezone(SCHEDULER_TIMEZONE) if current.tzinfo else current.replace(tzinfo=SCHEDULER_TIMEZONE)
    end = window_end(current, clock_windows)
    decision = _moment(broker_type, current, descriptor, end == current)
    decision.closes_at = end
    return decision


def _moment(broker_type, current, descriptor, outside):
    session_start = (
        night_start(current)
        if not outside and descriptor.schedule.kind == "cn_futures" and descriptor.schedule.night is not None
        else None
    )
    if session_start is None:
        decision = evaluate_broker_calendar_day(broker_type, current.date())
        if outside and decision.status is CalendarDecisionStatus.AVAILABLE_OPEN:
            decision.status = CalendarDecisionStatus.AVAILABLE_CLOSED
            decision.effective_is_open = False
            decision.reason_code = "CALENDAR.SESSION_CLOSED"
        elif not outside and decision.status is CalendarDecisionStatus.AVAILABLE_CLOSED:
            decision.reason_code = "CALENDAR.CLOSED"
        return decision

    start = evaluate_broker_calendar_day(broker_type, session_start)
    if start.status in (CalendarDecisionStatus.NOT_REQUIRED, CalendarDecisionStatus.UNAVAILABLE):
        start.day = session_start + timedelta(days=1)
        return start
    if start.status is CalendarDecisionStatus.AVAILABLE_CLOSED:
        start.reason_code = "CALENDAR.NO_NIGHT_SESSION"
        return start

    def is_open(day: date) -> bool | None:
        nonlocal candidate
        candidate = evaluate_broker_calendar_day(broker_type, day)
        return candidate.effective_is_open

    candidate = start
    trading_day = next_trading_day(session_start, is_open)
    if candidate.status is CalendarDecisionStatus.UNAVAILABLE:
        return candidate
    if trading_day is None:
        candidate.day = session_start + timedelta(days=1)
    elif is_regular_night_session_transition(session_start, trading_day):
        return candidate
    candidate.status = CalendarDecisionStatus.AVAILABLE_CLOSED
    candidate.effective_is_open = False
    candidate.reason_code = "CALENDAR.NO_NIGHT_SESSION"
    return candidate


__all__ = [
    "CalendarDayDecision",
    "CalendarDecisionStatus",
    "CalendarSkipReason",
    "CalendarUnavailableReason",
    "evaluate_broker_calendar_day",
    "evaluate_broker_calendar_moment",
]

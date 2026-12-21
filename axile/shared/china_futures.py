"""国内期货的交易日历与估值判断，静态品种时段来自原生目录。"""

from __future__ import annotations

from collections.abc import Callable, Sequence
from dataclasses import dataclass
from datetime import date, datetime, time, timedelta
from enum import StrEnum

from axile.brokers.schedule_clock import window_contains
from axile.shared._native import _trading

contract_product = _trading.contract_product
native_contract = _trading.native_contract


def fill_offset(exchange: str, offset: str) -> str:
    """上期所、能源中心的普通平仓成交只冲减昨仓。"""
    return "CLOSEYESTERDAY" if offset == "CLOSE" and exchange in {"SHFE", "INE"} else offset


@dataclass(frozen=True)
class ProductSession:
    """一条已校验的期货品种时段记录。"""

    exchange_id: str
    product_id: str
    segment_no: int
    time_begin: time
    time_end: time

    @property
    def is_night(self) -> bool:
        """晚间开场和跨午夜时段都属于夜盘。"""
        return self.time_begin >= time(17) or self.time_end < self.time_begin

    def contains(self, clock: time) -> bool:
        """按本地时钟判断，含开场、排除收盘时刻。"""
        return window_contains(self.time_begin, self.time_end, clock)


class SessionStatus(StrEnum):
    """期货品种的时段状态，不含交易接口错误码。"""

    OPEN = "OPEN"
    CLOSED = "CLOSED"
    NO_SESSION_TABLE = "NO_SESSION_TABLE"
    CALENDAR_UNAVAILABLE = "CALENDAR_UNAVAILABLE"


_SESSIONS = {
    (exchange, code): tuple(
        ProductSession(exchange, code, index, time(*divmod(start, 60)), time(*divmod(end, 60)))
        for index, (start, end) in enumerate(windows, 1)
    )
    for exchange, code, windows in _trading.product_sessions()
}
FUTURES_PRODUCTS = tuple(_SESSIONS)


def get_product_sessions(
    exchange_id: str,
    product_id: str,
) -> tuple[ProductSession, ...]:
    """返回静态表中给定期货品种的交易时段。"""
    return _SESSIONS.get((exchange_id, product_id), ())


def decide_product_session(
    sessions: Sequence[ProductSession],
    *,
    now: datetime,
    calendar_is_open: Callable[[date], bool | None],
) -> SessionStatus:
    """按品种静态时段和交易日历判断当前时刻是否允许报单。"""
    if not sessions:
        return SessionStatus.NO_SESSION_TABLE

    current_time = now.timetz().replace(tzinfo=None)
    session = next((item for item in sessions if item.contains(current_time)), None)
    if session is None:
        return SessionStatus.CLOSED
    try:
        if session.is_night:
            return _decide_night_session(now, calendar_is_open)
        return _decision_from_calendar(calendar_is_open(now.date()))
    except Exception:  # noqa: BLE001 - 期货报单层对日历故障必须 fail-closed
        return SessionStatus.CALENDAR_UNAVAILABLE


def _decide_night_session(
    now: datetime,
    calendar_is_open: Callable[[date], bool | None],
) -> SessionStatus:
    session_start_day = night_start(now)
    if session_start_day is None:
        return SessionStatus.CLOSED
    start = _decision_from_calendar(calendar_is_open(session_start_day))
    if start is not SessionStatus.OPEN:
        return start
    trading_day = next_trading_day(session_start_day, calendar_is_open)
    if trading_day is None:
        return SessionStatus.CALENDAR_UNAVAILABLE
    if not is_regular_night_session_transition(session_start_day, trading_day):
        return SessionStatus.CLOSED
    return SessionStatus.OPEN


def next_trading_day(session_start_day: date, calendar_is_open: Callable[[date], bool | None]) -> date | None:
    """向后查找两周，缺失日期不可跳过。"""
    for offset in range(1, 15):
        candidate = session_start_day + timedelta(days=offset)
        state = calendar_is_open(candidate)
        if state is None:
            return None
        if state:
            return candidate
    return None


def valuation_session(
    sessions: Sequence[ProductSession],
    now: datetime,
    trading_day: date,
    calendar_is_open: Callable[[date], bool | None],
) -> str:
    """只供展示。夜盘开始即切换交易日，周末和长假不按自然日清零。"""
    decision = decide_product_session(sessions, now=now, calendar_is_open=calendar_is_open)
    if now.date() >= trading_day:
        night = next((item for item in sessions if item.is_night), None)
        if now.date() > trading_day or (night and now.time() >= night.time_begin):
            following = next_trading_day(trading_day, calendar_is_open)
            if following is None:
                return "unknown"
            if now.date() >= following or (night and is_regular_night_session_transition(trading_day, following)):
                return "expired"
    if decision is SessionStatus.CLOSED:
        return "closed"
    return "open" if decision is SessionStatus.OPEN else "unknown"


def _decision_from_calendar(is_open: bool | None) -> SessionStatus:
    if is_open is None:
        return SessionStatus.CALENDAR_UNAVAILABLE
    if not is_open:
        return SessionStatus.CLOSED
    return SessionStatus.OPEN


def is_regular_night_session_transition(session_start_day: date, trading_day: date) -> bool:
    """判断自然日晚盘能否归入给定的下一个交易日。"""
    if trading_day == session_start_day + timedelta(days=1):
        return True
    return session_start_day.weekday() == 4 and trading_day == session_start_day + timedelta(days=3)


def night_start(current: datetime) -> date | None:
    """返回期货夜盘所属的起始自然日，日盘时段返回 ``None``。"""
    local_time = current.timetz().replace(tzinfo=None)
    if local_time >= time(21):
        return current.date()
    if local_time < time(2, 30):
        return current.date() - timedelta(days=1)
    return None

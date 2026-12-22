"""基于 Shinny 的中国交易日历。"""

from __future__ import annotations

from datetime import date, datetime, time
from functools import cache, lru_cache
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from shinny_calendar import CalendarUtility

CHINA_CALENDAR_ID = "china"
SHINNY_COVERAGE_START = date(2003, 1, 1)


@cache
def _calendar() -> CalendarUtility:
    from shinny_calendar import CalendarUtility

    return CalendarUtility()


def trading_day(local: datetime) -> date:
    """将上海本地时刻归入交易日，夜盘沿用公共日历。"""
    return _calendar().trading_day(local)


@cache
def shinny_coverage_end() -> date:
    """节假日表之外不能仅凭工作日推断开市。"""
    return date(max(_calendar().holidays).year, 12, 31)


@lru_cache(maxsize=32)
def is_trading_day(day: date) -> bool | None:
    """中国交易日历未覆盖的日期返回未知，不按星期猜测。"""
    if not SHINNY_COVERAGE_START <= day <= shinny_coverage_end():
        return None
    return trading_day(datetime.combine(day, time.min)) == day

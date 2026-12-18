"""基于 Shinny 的中国交易日历。"""

from __future__ import annotations

from datetime import date, datetime, time
from functools import lru_cache

from shinny_calendar import CalendarUtility

CHINA_CALENDAR_ID = "china"
SHINNY_COVERAGE_START = date(2003, 1, 1)
# 节假日表之外不能仅凭工作日推断开市；随已安装的数据年度更新。
_SHINNY = CalendarUtility()
SHINNY_COVERAGE_END = date(max(_SHINNY.holidays).year, 12, 31)


@lru_cache(maxsize=32)
def is_trading_day(day: date) -> bool | None:
    """中国交易日历未覆盖的日期返回未知，不按星期猜测。"""
    if not SHINNY_COVERAGE_START <= day <= SHINNY_COVERAGE_END:
        return None
    return _SHINNY.trading_day(datetime.combine(day, time.min)) == day

"""中国交易日历。交易日按上海本地时间 20:00 切换，夜盘是否开放单独判断。"""

from axile.shared._native._trading import (
    CHINA_COVERAGE_END,
    CHINA_COVERAGE_START,
    is_trading_day,
    night_session,
    previous_trading_day,
    trading_day,
)

CHINA_CALENDAR_ID = "china"

__all__ = [
    "CHINA_CALENDAR_ID",
    "CHINA_COVERAGE_END",
    "CHINA_COVERAGE_START",
    "is_trading_day",
    "night_session",
    "previous_trading_day",
    "trading_day",
]

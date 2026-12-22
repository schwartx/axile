"""中国交易日历。交易日按上海本地时间 20:00 切换，夜盘是否开放单独判断。"""

from axile.shared._native import _trading

CHINA_CALENDAR_ID = "china"
CHINA_COVERAGE_START = _trading.CHINA_COVERAGE_START
CHINA_COVERAGE_END = _trading.CHINA_COVERAGE_END

is_trading_day = _trading.is_trading_day
night_session = _trading.night_session
previous_trading_day = _trading.previous_trading_day
trading_day = _trading.trading_day

__all__ = [
    "CHINA_CALENDAR_ID",
    "CHINA_COVERAGE_END",
    "CHINA_COVERAGE_START",
    "is_trading_day",
    "night_session",
    "previous_trading_day",
    "trading_day",
]

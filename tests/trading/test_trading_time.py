"""工作日休市或日历不完整时不能开放前一晚的夜盘。"""

from datetime import date, timedelta

from axile.executor.tq import TQExecutor


def test_no_night_session_before_holiday_or_with_missing_calendar():
    thursday = date(2026, 8, 20)
    calendar = {thursday: True, thursday + timedelta(days=4): True}
    assert TQExecutor._night_session_check(calendar, thursday).error == "CALENDAR_UNAVAILABLE"
    calendar.update({thursday + timedelta(days=i): False for i in (1, 2, 3)})
    assert TQExecutor._night_session_check(calendar, thursday).error == "CLOSED"

"""工作日休市或日历不完整时不能开放前一晚的夜盘。"""

from datetime import date

from axile.shared._native._trading import night_session


def test_no_night_session_before_holiday_or_with_missing_calendar():
    assert night_session(date(2026, 12, 31)) == (date(2027, 1, 4), False)
    assert night_session(date(2027, 12, 31)) == (date(2028, 1, 1), None)

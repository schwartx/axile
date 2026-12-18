"""工作日休市或日历不完整时不能开放前一晚的夜盘。"""

from datetime import date, datetime, timedelta

from axile.common.china_futures import SessionStatus, decide_product_session, get_product_sessions


def test_no_night_session_before_holiday_or_with_missing_calendar():
    thursday = date(2026, 8, 20)
    sessions = get_product_sessions("SHFE", "au")
    now = datetime(2026, 8, 21, 1)
    calendar = {thursday: True, thursday + timedelta(days=4): True}
    assert (
        decide_product_session(sessions, now=now, calendar_is_open=calendar.get) is SessionStatus.CALENDAR_UNAVAILABLE
    )
    calendar.update({thursday + timedelta(days=i): False for i in (1, 2, 3)})
    assert decide_product_session(sessions, now=now, calendar_is_open=calendar.get) is SessionStatus.CLOSED

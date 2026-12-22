"""工作日休市或日历不完整时不能开放前一晚的夜盘。"""

from datetime import date, datetime, timedelta

from axile.brokers.ctp.quote_time import resolve_quote_time
from axile.shared.china_futures import SessionStatus, decide_product_session, get_product_sessions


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


def test_dce_night_close_snapshot_precedes_monday_live_quotes():
    """收盘快照若落到周一晚间，会阻塞整个日盘的持仓估值。"""
    sessions = get_product_sessions("DCE", "c")
    value, _, _ = resolve_quote_time(
        "2026-12-21T23:00:00.030000+08:00", "20261221", sessions, lambda day: day.weekday() < 5
    )
    assert value == "2026-12-18T23:00:00.030000+08:00"

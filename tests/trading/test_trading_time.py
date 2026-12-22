"""工作日休市或日历不完整时不能开放前一晚的夜盘。"""

from datetime import date

from axile.brokers.ctp.quote_time import resolve_quote_time
from axile.shared.china_futures import get_product_sessions
from axile.shared.trading_calendar import night_session


def test_no_night_session_before_holiday_or_with_missing_calendar():
    assert night_session(date(2026, 12, 31)) == (date(2027, 1, 4), False)
    assert night_session(date(2027, 12, 31)) == (date(2028, 1, 1), None)


def test_dce_night_close_snapshot_precedes_monday_live_quotes():
    """收盘快照若落到周一晚间，会阻塞整个日盘的持仓估值。"""
    sessions = get_product_sessions("DCE", "c")
    value, _, _ = resolve_quote_time("2026-12-21T23:00:00.030000+08:00", "20261221", sessions)
    assert value == "2026-12-18T23:00:00.030000+08:00"

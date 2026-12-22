"""CTP 夜盘日期兼容解析；不使用接收时刻猜测交易日期。"""

from collections.abc import Callable, Sequence
from datetime import date, datetime, time, timedelta

from axile.shared.china_futures import ProductSession, get_product_sessions, is_regular_night_session_transition
from axile.shared.trading_calendar import is_trading_day


def normalize_quote_time(update_time: str, native: str, product: tuple[str, str] | None) -> dict:
    """在构造行情前还原夜盘自然时间。"""
    sessions = get_product_sessions(*product) if product else ()
    day = resolve_quote_trading_day(update_time, native, sessions, is_trading_day)
    value, status, reason = resolve_quote_time(update_time, day, sessions, is_trading_day)
    return {
        "trading_day": day,
        "update_time": value,
        "timestamp": int(datetime.fromisoformat(value).timestamp() * 1000) if value else 0,
        "event_time_status": status,
        "normalized_date": value[:10] if value else "",
        "event_time_reason": reason,
    }


def resolve_quote_trading_day(
    native_time: str,
    trading_day: str,
    sessions: Sequence[ProductSession],
    calendar_is_open: Callable[[date], bool | None],
) -> str:
    """将郑商所晚盘的自然日字段转换为交易日；无法确认时返回空值。"""
    if not native_time or not sessions or sessions[0].exchange_id != "CZCE":
        return trading_day
    parsed = datetime.fromisoformat(native_time)
    if parsed.strftime("%Y%m%d") != trading_day or parsed.time() < time(17):
        return trading_day
    if not any(session.contains(parsed.time()) for session in sessions):
        return trading_day
    # 沿用现有夜盘规则：只接受隔日或周五至周一，不跨长假推断。
    following = parsed.date() + timedelta(days=3 if parsed.weekday() == 4 else 1)
    if _previous_open_day(following, calendar_is_open) != parsed.date():
        return ""
    return following.strftime("%Y%m%d")


def resolve_quote_time(
    native_time: str,
    trading_day: str,
    sessions: Sequence[ProductSession],
    calendar_is_open: Callable[[date], bool | None],
) -> tuple[str, str, str]:
    """返回 ISO 时间、状态和原因；不确定的异常夜盘日期返回空时间。"""
    if not native_time:
        return "", "unknown", "invalid_native_time"
    parsed = datetime.fromisoformat(native_time)
    if parsed.strftime("%Y%m%d") != trading_day:
        return native_time, "native", ""
    clock = parsed.time()
    if time(3) <= clock < time(17):
        return native_time, "native", ""
    if not sessions:
        return "", "unknown", "missing_product_sessions"
    # 大商所 20:59 撮合行情也带次日交易日期。仅按夜盘开场匹配日期，保留原始报价时刻。
    if sessions[0].exchange_id == "DCE" and time(20, 59) <= clock < time(21):
        clock = time(21)
    matches = [s for s in sessions if s.is_night and s.contains(clock)]
    # 大商所收盘快照可能带毫秒。只匹配日期，报单窗口仍右开。
    if not matches and sessions[0].exchange_id == "DCE":
        matches = [s for s in sessions if s.is_night and clock.replace(microsecond=0) == s.time_end]
    if not matches:
        return native_time, "native", ""
    if len(matches) != 1:
        return "", "unknown", "ambiguous_night_session"
    start = _previous_open_day(parsed.date(), calendar_is_open)
    if start is None:
        return "", "unknown", "calendar_unavailable"
    if not is_regular_night_session_transition(start, parsed.date()):
        return "", "unknown", "non_regular_night_transition"
    natural_day = start + timedelta(days=int(clock < matches[0].time_begin))
    normalized = parsed.replace(year=natural_day.year, month=natural_day.month, day=natural_day.day)
    if normalized == parsed:
        return native_time, "native", ""
    return normalized.isoformat(), "normalized", "action_day_is_trading_day"


def _previous_open_day(day: date, calendar_is_open: Callable[[date], bool | None]) -> date | None:
    try:
        if calendar_is_open(day) is not True:
            return None
        for offset in range(1, 15):
            candidate = day - timedelta(days=offset)
            state = calendar_is_open(candidate)
            if state is True:
                return candidate
            if state is not False:
                return None
    except Exception:  # noqa: BLE001 - 日历故障不允许推断日期
        return None
    return None

"""账户图表的本地日期和日末权益读取。"""

from __future__ import annotations

import math
from datetime import date, datetime
from zoneinfo import ZoneInfo

from axile.executor.position_attributes import native_number
from axile.server.trading_calendar import CalendarDecisionStatus, evaluate_channel_calendar_moment

_TIMEZONE = ZoneInfo("Asia/Shanghai")


def local_time(value: str) -> datetime:
    """将有时区和历史无时区时间统一为上海本地时间."""
    parsed = datetime.fromisoformat(value)
    if parsed.tzinfo is None:
        return parsed
    return parsed.astimezone(_TIMEZONE).replace(tzinfo=None)


def futures_trading_day(channel: str, raw: object, observed_at: str) -> str | None:
    """优先用柜台交易日。天勤未提供时，按上海时区和夜盘交易日历判断。"""
    if isinstance(raw, str) and raw:
        try:
            return date.fromisoformat(raw).strftime("%Y%m%d")
        except ValueError:
            return None
    if channel != "tq":
        return None
    decision = evaluate_channel_calendar_moment(channel, local_time(observed_at))
    if decision.status == CalendarDecisionStatus.AVAILABLE_OPEN or decision.reason_code == "CALENDAR.SESSION_CLOSED":
        return decision.day.strftime("%Y%m%d")
    return None


def futures_daily_pnl(assets: dict, trading_day: str | None) -> dict[str, float] | None:
    """交易日盈亏以本次柜台静态权益为基准，不用自然日绩效点拼接夜盘。"""
    capital = native_number((assets.get("extra") or {}).get("static_balance"))
    equity = native_number(assets.get("total_asset"))
    if not trading_day or capital is None or capital <= 0 or equity is None:
        return None
    amount = equity - capital
    if not math.isfinite(amount / capital):
        return None
    return {"amount": amount, "capital": capital}


def _point_fields(point: dict[str, object]) -> tuple[str, float | None]:
    date = str(point.get("date") or "")
    raw = point.get("account_equity")
    if isinstance(raw, bool) or not isinstance(raw, (int, float)):
        return date, None
    value = float(raw)
    return date, value if math.isfinite(value) and value > 0 else None


def close_before(points: list[dict[str, object]], day: str) -> float | None:
    """``day`` 之前最近一日末权益；没有更早日则用基准点。"""
    last_before = None
    baseline = None
    for point in points:
        date, equity = _point_fields(point)
        if equity is None:
            continue
        # 日点 date 是日历日；基准点 date 是完整时间，原生回放保留此契约。
        if "T" in date:
            baseline = equity
            continue
        if date < day:
            last_before = equity
    return last_before if last_before is not None else baseline

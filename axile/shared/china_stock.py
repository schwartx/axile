"""中国股票原生交易阶段的时间转换和展示标签。"""

from datetime import datetime

from axile.algorithms.utils.clock import SCHEDULER_TIMEZONE as SHANGHAI
from axile.shared._native import _trading

_LABELS = {
    "opening_cancelable": "早盘集合竞价 · 可撤单",
    "opening_locked": "早盘集合竞价 · 不可撤单",
    "closing_auction": "收盘集合竞价",
    "after_hours": "盘后定价交易",
}


def _hhmm(minute: int) -> str:
    return f"{minute // 60:02d}:{minute % 60:02d}"


STOCK_REGULAR_WINDOWS = tuple((_hhmm(start), _hhmm(end)) for start, end in _trading.STOCK_REGULAR)
STOCK_SPECIAL_WINDOWS = {
    name: (_hhmm(start), _hhmm(end), _LABELS[name]) for name, start, end, _ in _trading.STOCK_SPECIAL
}
AUCTION_PHASES = frozenset(name for name, _, _, auction in _trading.STOCK_SPECIAL if auction)
can_cancel = _trading.stock_can_cancel


def stock_phase(now: datetime) -> str:
    """无时区时间按上海时间理解。"""
    local = now.astimezone(SHANGHAI) if now.tzinfo else now
    return _trading.stock_phase(local.hour * 60 + local.minute)

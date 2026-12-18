"""中国股票交易阶段，不包含账户权限。"""

from datetime import datetime
from zoneinfo import ZoneInfo

SHANGHAI = ZoneInfo("Asia/Shanghai")
STOCK_REGULAR_WINDOWS = (("09:30", "11:30"), ("13:00", "14:57"))
STOCK_SPECIAL_WINDOWS = {
    "opening_cancelable": ("09:15", "09:20", "早盘集合竞价 · 可撤单"),
    "opening_locked": ("09:20", "09:25", "早盘集合竞价 · 不可撤单"),
    "closing_auction": ("14:57", "15:00", "收盘集合竞价"),
    "after_hours": ("15:05", "15:30", "盘后定价交易"),
}
AUCTION_PHASES = frozenset(STOCK_SPECIAL_WINDOWS) - {"after_hours"}


def stock_phase(now: datetime) -> str:
    """按北京时间返回左闭右开的交易阶段。"""
    local = now.astimezone(SHANGHAI) if now.tzinfo else now.replace(tzinfo=SHANGHAI)
    clock = local.strftime("%H:%M")
    for phase, (start, end, _) in STOCK_SPECIAL_WINDOWS.items():
        if start <= clock < end:
            return phase
    if "09:25" <= clock < "09:30":
        return "opening_wait"
    for index, (start, end) in enumerate(STOCK_REGULAR_WINDOWS):
        if start <= clock < end:
            return f"continuous_{index}"
    return "closed"


def can_cancel(phase: str) -> bool:
    """仅早盘可撤阶段和连续竞价允许撤单。"""
    return phase == "opening_cancelable" or phase.startswith("continuous_")

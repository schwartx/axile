"""交易日历约束的盘前目录预热，不将午休或迟到任务当成新场次。"""

from __future__ import annotations

from datetime import datetime, timedelta
from zoneinfo import ZoneInfo

from loguru import logger

from axile.channels import get_channel
from axile.channels.schedule_clock import (
    CN_FUTURES_DAY_PREPARE,
    CN_FUTURES_NIGHT_PREPARE,
    is_overnight_window,
    parse_hhmm,
)
from axile.common.market_calendar import CalendarDecisionStatus, evaluate_channel_calendar_moment
from axile.common.trade_channel import TradeChannel
from axile.executor.algorithms.utils.clock import clock_now

_SHANGHAI = ZoneInfo("Asia/Shanghai")


def preheat_window(current: datetime | None = None) -> tuple[str, float] | None:
    """返回有效盘前场次与截止时间，恰好距开盘三分钟仍允许。"""
    now = current or clock_now(tz=_SHANGHAI)
    now = now.astimezone(_SHANGHAI) if now.tzinfo else now.replace(tzinfo=_SHANGHAI)
    windows = get_channel(TradeChannel("ctp")).descriptor.schedule.windows
    day = [parse_hhmm(w.start) for w in windows if not is_overnight_window(w.start, w.end)]
    night = [parse_hhmm(w.start) for w in windows if is_overnight_window(w.start, w.end)]
    for name, prepared, opens in (("day", CN_FUTURES_DAY_PREPARE, day), ("night", CN_FUTURES_NIGHT_PREPARE, night)):
        if not opens:
            continue
        opening = datetime.combine(now.date(), min(opens), tzinfo=_SHANGHAI)
        cutoff = opening - timedelta(minutes=3)
        begin = datetime.combine(now.date(), prepared, tzinfo=_SHANGHAI)
        if not begin <= now <= cutoff:
            continue
        decision = evaluate_channel_calendar_moment(TradeChannel("ctp"), opening)
        if decision.status is not CalendarDecisionStatus.AVAILABLE_OPEN:
            logger.info("跳过目录预热 | session={} calendar={}", name, decision.status)
            return None
        return f"{opening.date().isoformat()}:{name}", cutoff.timestamp()
    return None


def arm_catalog_preheat() -> None:
    """来源尚未登录时只登记补偿，不阻塞 API 启动。"""
    from axile.server.account_runtime.catalog import get_catalog

    window = preheat_window()
    if window is not None:
        get_catalog().arm_refresh(*window)


async def preheat_account(runtime, now):
    """在已连接账户的盘前窗口准备目录和结算资料。"""
    from axile.server.settlement_fees import sync_latest_fees

    if runtime.ready and preheat_window(now):
        await runtime.catalog.update_priority(preheat=True)
        await sync_latest_fees(runtime)

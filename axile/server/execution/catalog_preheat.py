"""交易日历约束的盘前目录预热，不将午休或迟到任务当成新场次。"""

from __future__ import annotations

from datetime import datetime, timedelta

from loguru import logger

from axile.channels.schedule_clock import (
    CN_FUTURES_DAY_PREPARE,
    CN_FUTURES_NIGHT_PREPARE,
    SCHEDULER_TIMEZONE,
    day_windows,
    overnight_windows,
    parse_hhmm,
)
from axile.common.market_calendar import CalendarDecisionStatus, evaluate_channel_calendar_moment, schedule_windows
from axile.executor.algorithms.utils.clock import clock_now


def preheat_window(current: datetime | None = None) -> tuple[str, float] | None:
    """返回有效盘前场次与截止时间，恰好距开盘三分钟仍允许。"""
    now = current or clock_now(tz=SCHEDULER_TIMEZONE)
    now = now.astimezone(SCHEDULER_TIMEZONE) if now.tzinfo else now.replace(tzinfo=SCHEDULER_TIMEZONE)
    windows = schedule_windows("ctp")
    for name, prepared, opens in (
        ("day", CN_FUTURES_DAY_PREPARE, day_windows(windows)),
        ("night", CN_FUTURES_NIGHT_PREPARE, overnight_windows(windows)),
    ):
        if not opens:
            continue
        start = min(parse_hhmm(label) for label, _ in opens)
        opening = datetime.combine(now.date(), start, tzinfo=SCHEDULER_TIMEZONE)
        cutoff = opening - timedelta(minutes=3)
        begin = datetime.combine(now.date(), prepared, tzinfo=SCHEDULER_TIMEZONE)
        if not begin <= now <= cutoff:
            continue
        decision = evaluate_channel_calendar_moment("ctp", opening, windows=windows)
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

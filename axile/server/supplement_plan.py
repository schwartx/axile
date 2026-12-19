"""预览与执行共用的独立补发计划；所有偏移相对基础计划时间。"""

from datetime import datetime, timedelta

from axile.channels.gm_sessions import GMSessionSettings
from axile.channels.schedule_clock import SCHEDULER_TIMEZONE, parse_hhmm, window_contains
from axile.common.market_calendar import CalendarDecisionStatus, evaluate_channel_calendar_moment, schedule_windows
from axile.common.trade_channel import TradeChannel
from axile.server.db.models.account_settings import SupplementSettings


def session_end(
    channel: TradeChannel | str, base: datetime, gm_sessions: GMSessionSettings | None = None
) -> datetime | None:
    """返回基础触发所在的交易窗右端点；连续交易返回空。"""
    local = base.astimezone(SCHEDULER_TIMEZONE)
    windows = schedule_windows(channel, gm_sessions)
    for start_text, end_text in windows:
        start, end = parse_hhmm(start_text), parse_hhmm(end_text)
        if window_contains(start, end, local.time()):
            finish = local.replace(hour=end.hour, minute=end.minute, second=0, microsecond=0)
            if finish <= local:
                finish += timedelta(days=1)
            return finish
    return local if windows else None


def plan_supplements(
    channel: TradeChannel | str,
    cron_expr: str,
    supplement: SupplementSettings,
    base: datetime,
    gm_sessions: GMSessionSettings | None = None,
) -> tuple[list[datetime], datetime]:
    """裁掉跨交易窗及撞上下一基础触发的步骤，同时返回需求有效期。"""
    from axile.server.cron import combine_cron_triggers, effective_triggers

    trigger = combine_cron_triggers(effective_triggers(cron_expr, channel, gm_sessions))
    next_base = trigger.get_next_fire_time(base, base)
    return plan_steps(channel, supplement, base, next_base, gm_sessions)


def plan_steps(
    channel: TradeChannel | str,
    supplement: SupplementSettings,
    base: datetime,
    next_base: datetime | None,
    gm_sessions: GMSessionSettings | None,
) -> tuple[list[datetime], datetime]:
    """计划只给出最早时间，实际间隔从上一次受理起算。"""
    boundaries = [value for value in (next_base, session_end(channel, base, gm_sessions)) if value is not None]
    expires = min(boundaries) if boundaries else base + timedelta(days=1)
    planned = [base]
    for index in range(1, supplement.count + 1):
        current = base + timedelta(minutes=index * supplement.interval_minutes)
        if current >= expires:
            break
        decision = evaluate_channel_calendar_moment(channel, current, windows=schedule_windows(channel, gm_sessions))
        if decision.status in {CalendarDecisionStatus.AVAILABLE_CLOSED, CalendarDecisionStatus.UNAVAILABLE}:
            break
        planned.append(current)
    return planned, expires

"""预览与执行共用的独立补发计划；所有偏移相对基础计划时间。"""

from datetime import datetime, timedelta

from axile.brokers.gm_sessions import GMSessionSettings
from axile.shared.broker_type import BrokerType
from axile.shared.db.models.account_settings import SupplementSettings
from axile.shared.market_calendar import evaluate_broker_calendar_moment, schedule_windows


def plan_supplements(
    broker_type: BrokerType | str,
    cron_expr: str,
    supplement: SupplementSettings,
    base: datetime,
    gm_sessions: GMSessionSettings | None = None,
) -> tuple[list[datetime], datetime]:
    """裁掉跨交易窗及撞上下一基础触发的步骤，同时返回需求有效期。"""
    from axile.shared.schedule import effective_cron

    trigger = effective_cron(cron_expr, broker_type, gm_sessions)
    next_base = trigger.next(base, exclusive=True) if trigger else None
    decision = evaluate_broker_calendar_moment(broker_type, base, windows=schedule_windows(broker_type, gm_sessions))
    return plan_steps(supplement, base, next_base, decision.closes_at if decision.allows(base) else base)


def plan_steps(
    supplement: SupplementSettings,
    base: datetime,
    next_base: datetime | None,
    closes_at: datetime | None,
) -> tuple[list[datetime], datetime]:
    """计划只给出最早时间，实际间隔从上一次受理起算。"""
    boundaries = [value for value in (next_base, closes_at) if value is not None]
    expires = min(boundaries) if boundaries else base + timedelta(days=1)
    planned = [base]
    for index in range(1, supplement.count + 1):
        current = base + timedelta(minutes=index * supplement.interval_minutes)
        if current >= expires:
            break
        planned.append(current)
    return planned, expires

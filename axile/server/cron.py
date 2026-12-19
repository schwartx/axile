"""CRON 表达式解析与账户排程触发器组装."""

from __future__ import annotations

from collections.abc import Sequence

from apscheduler.triggers.combining import OrTrigger  # type: ignore[import-not-found]
from apscheduler.triggers.cron import CronTrigger  # type: ignore[import-not-found]

from axile.channels.rebalance_signal import schedule_channel as market_channel
from axile.channels.schedule_clock import SCHEDULER_TIMEZONE
from axile.common.serialization import to_payload


def is_blank_cron_expr(cron_expr: str | None) -> bool:
    """
    判断 cron 是否视为「无排程」（仅手动 / 外接触发）.

    前端关闭「自动调仓」时会把 ``cron_expr`` 写成空串；空串合法且表示不建调度任务，
    不得再交给 :func:`parse_cron_expr`（其会抛「空表达式」）。

    Parameters
    ----------
    cron_expr : str | None
        账户上存储的表达式；``None`` 或仅空白均视为无排程。

    Returns
    -------
    bool
        为真时应跳过调度解析与建 job。
    """
    return cron_expr is None or not str(cron_expr).strip()


def parse_cron_expr(cron_expr: str) -> list[CronTrigger]:
    """
    解析一个或多个 CRON 表达式.

    Parameters
    ----------
    cron_expr : str
        使用 ``|`` 分隔的单个或多个 crontab 表达式。

    Returns
    -------
    list[CronTrigger]
        解析后的 APScheduler CRON 触发器列表。

    Raises
    ------
    ValueError
        当表达式为空或任一子表达式无法解析时抛出。
        无排程场景请先用 :func:`is_blank_cron_expr` 短路，不要调用本函数。
    """
    if is_blank_cron_expr(cron_expr):
        raise ValueError("空表达式")

    try:
        cron_parts = [ce.strip() for ce in cron_expr.split("|") if ce.strip()]
        if not cron_parts:
            raise ValueError("空表达式")
        return [CronTrigger.from_crontab(ce, timezone=SCHEDULER_TIMEZONE) for ce in cron_parts]  # type: ignore[misc]
    except ValueError:
        raise
    except Exception as exc:
        raise ValueError(f"解析CRON表达式失败: {exc}") from exc


def combine_cron_triggers(triggers: Sequence[CronTrigger]) -> OrTrigger:
    """合并预览中的独立调仓时刻。"""
    return OrTrigger(list(triggers))


def effective_triggers(cron_expr: str, channel: object, sessions=None) -> list[CronTrigger]:
    """合并普通节奏与独立 GM 阶段触发；空 Cron 始终表示关闭自动调仓。"""
    if is_blank_cron_expr(cron_expr):
        return []
    triggers = parse_cron_expr(cron_expr)
    if str(channel) == "gm" and sessions is not None:
        for value in to_payload(sessions).values():
            if value["enabled"]:
                hour, minute = value["time"].split(":")
                triggers.extend(parse_cron_expr(f"{int(minute)} {int(hour)} * * *"))
    return list({str(trigger): trigger for trigger in triggers}.values())


def compile_rules(account):
    """将五字段 Cron 编译为可传输的有序取值表，不向账户传递 Python 对象。"""
    from datetime import datetime

    from axile.channels.gm_sessions import GMSessionSettings
    from axile.common.schedule import Rule

    if not account.is_started or not account.portfolio_id or account.archived_at:
        return []
    channel = market_channel(account)
    sessions = GMSessionSettings.from_channel_options(account.channel_options)
    rules = []
    for trigger in effective_triggers(account.cron_expr, channel, sessions):
        fields = {field.name: field for field in trigger.fields}

        def allowed(name, dates, fields=fields):
            field = fields[name]
            return [field.get_value(d) for d in dates if field.get_next_value(d) == field.get_value(d)]

        rules.append(
            Rule(
                months=allowed("month", (datetime(2024, m, 1) for m in range(1, 13))),
                days=[
                    allowed("day", (datetime(year, month, d) for d in range(1, size + 1)))
                    for year, month, size in ((2023, 2, 28), (2024, 2, 29), (2024, 4, 30), (2024, 1, 31))
                ],
                weekdays=allowed("day_of_week", (datetime(2024, 1, d) for d in range(1, 8))),
                hours=allowed("hour", (datetime(2024, 1, 1, h) for h in range(24))),
                minutes=allowed("minute", (datetime(2024, 1, 1, 0, m) for m in range(60))),
            )
        )
    return rules

"""主进程系统时间检查使用的 APScheduler 适配器。"""

from apscheduler.triggers.combining import OrTrigger  # type: ignore[import-not-found]

from axile.common.cron import CronTrigger, parse_cron_expr

__all__ = ["combine_cron_triggers", "parse_cron_expr"]


def combine_cron_triggers(triggers: list[CronTrigger]) -> OrTrigger:
    """让系统调度器使用共用的五字段解析器。"""
    return OrTrigger(triggers)

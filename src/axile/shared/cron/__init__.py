"""上海时区的五字段 Cron，多条表达式以 | 分隔。

字段解析和时间推进取自 https://github.com/agronholm/apscheduler/tree/3.11.3/src/apscheduler/triggers/cron
及同版本 util.py，保留五字段入口可用的语法。MIT 许可见 LICENSE.txt。
"""

from dataclasses import dataclass, field
from datetime import datetime, timedelta

from axile.shared.cron.trigger import CronTrigger


def parse_cron_expr(cron_expr: str) -> list[CronTrigger]:
    """解析并去掉重复规则，空表达式由调用方按业务处理。"""
    parts = dict.fromkeys(part.strip() for part in cron_expr.split("|") if part.strip())
    if not parts:
        raise ValueError("空表达式")
    return [CronTrigger(part) for part in parts]


@dataclass(frozen=True)
class Cron:
    """按表达式比较计划，相同计划更新配置时保留已到期的调仓点。"""

    expression: str
    triggers: list[CronTrigger] = field(init=False, compare=False, repr=False)

    def __post_init__(self):
        """解析一次，后续唤醒复用。"""
        object.__setattr__(self, "triggers", parse_cron_expr(self.expression))

    def next(self, start: datetime, *, exclusive: bool = False) -> datetime | None:
        """取所有规则中最早的触发点，默认包含起点。"""
        previous = start if exclusive else None
        points = (trigger.get_next_fire_time(previous, start) for trigger in self.triggers)
        return min((point for point in points if point is not None), default=None)

    def latest_due(self, first: datetime, now: datetime) -> datetime:
        """从已到期的 first 起二分查找最近一次，避免长时间离线后逐分钟补跑。"""
        end = now.replace(second=0, microsecond=0)
        minute = timedelta(minutes=1)
        while first < end:
            middle = first + ((end - first) // minute + 1) // 2 * minute
            point = self.next(middle)
            if point is None or point > end:
                end = middle - minute
            else:
                first = point
        return first

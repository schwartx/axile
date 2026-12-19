"""账户与主服务共用的分钟排程，Cron 只在配置端解析。"""

from bisect import bisect_left
from calendar import monthrange
from dataclasses import dataclass
from datetime import datetime, timedelta

from axile.channels.schedule_clock import SCHEDULER_TIMEZONE


@dataclass(frozen=True)
class Rule:
    """日字段按当月长度编译，保留 last、周几和月日同时受限的语义。"""

    months: list[int]
    days: list[list[int]]
    weekdays: list[int]
    hours: list[int]
    minutes: list[int]

    def at(self, day: datetime, reverse: bool = False) -> datetime | None:
        """在当天查找不早于起点或反向不晚于起点的时刻。"""
        if day.month not in self.months or day.weekday() not in self.weekdays:
            return None
        if day.day not in self.days[monthrange(day.year, day.month)[1] - 28]:
            return None
        for hour in reversed(self.hours) if reverse else self.hours:
            if hour > day.hour if reverse else hour < day.hour:
                continue
            if reverse:
                index = bisect_left(self.minutes, day.minute + 1) if hour == day.hour else len(self.minutes)
                if index:
                    return day.replace(hour=hour, minute=self.minutes[index - 1])
            else:
                index = bisect_left(self.minutes, day.minute) if hour == day.hour else 0
                if index < len(self.minutes):
                    return day.replace(hour=hour, minute=self.minutes[index])
        return None


def next_point(rules: list[Rule], start: datetime) -> datetime | None:
    """从起点（含）向前找，按天跳转；公历每 400 年重复。"""
    if not rules:
        return None
    point = start.astimezone(SCHEDULER_TIMEZONE)
    if point.second or point.microsecond:
        point = (point + timedelta(minutes=1)).replace(second=0, microsecond=0)
    for _ in range(146098):
        candidates = [value for rule in rules if (value := rule.at(point))]
        if candidates:
            return min(candidates)
        point = (point + timedelta(days=1)).replace(hour=0, minute=0)
    return None


def latest_due(rules: list[Rule], first: datetime, now: datetime) -> datetime:
    """忙时多个到期点合为最近一次，无需逐个重放。"""
    point = now.replace(second=0, microsecond=0)
    while point.date() >= first.date():
        candidates = [value for rule in rules if (value := rule.at(point, reverse=True))]
        if candidates:
            return max(candidates)
        point = (point - timedelta(days=1)).replace(hour=23, minute=59)
    return first

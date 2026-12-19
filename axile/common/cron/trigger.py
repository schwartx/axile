"""APScheduler 3.11.3 的五字段 CronTrigger，固定上海时区。来源及 MIT 许可见同目录。"""

from datetime import UTC, datetime, timedelta

from axile.channels.schedule_clock import SCHEDULER_TIMEZONE
from axile.common.cron.fields import BaseField, DayOfMonthField, DayOfWeekField, MonthField, WeekField


def datetime_utc_add(dateval: datetime, tdelta: timedelta) -> datetime:
    """在 UTC 时间线上推进，再转换回原时区。"""
    original_tz = dateval.tzinfo
    if original_tz is None:
        return dateval + tdelta

    return (dateval.astimezone(UTC) + tdelta).astimezone(original_tz)


def datetime_ceil(dateval):
    """向上取整到秒。"""
    if dateval.microsecond > 0:
        return datetime_utc_add(dateval, timedelta(seconds=1, microseconds=-dateval.microsecond))

    return dateval


class CronTrigger:
    """保留原版的字段顺序、周一为 0 的星期编号及逐字段跳转算法。"""

    def __init__(self, expression: str):
        values = expression.split()
        if len(values) != 5:
            raise ValueError(f"Wrong number of fields; got {len(values)}, expected 5")
        minute, hour, day, month, weekday = values
        self.fields = (
            BaseField("year", "*"),
            MonthField("month", month),
            DayOfMonthField("day", day),
            WeekField("week", "*"),
            DayOfWeekField("day_of_week", weekday),
            BaseField("hour", hour),
            BaseField("minute", minute),
            BaseField("second", "0"),
        )

    def _increment_field_value(self, dateval, fieldnum):
        """高位进一，较低位重置为下界，跳过只参与匹配的字段。"""
        values = {}
        i = 0
        while i < len(self.fields):
            field = self.fields[i]
            if not field.REAL:
                if i == fieldnum:
                    fieldnum -= 1
                    i -= 1
                else:
                    i += 1
                continue

            if i < fieldnum:
                values[field.name] = field.get_value(dateval)
                i += 1
            elif i > fieldnum:
                values[field.name] = field.get_min(dateval)
                i += 1
            else:
                value = field.get_value(dateval)
                maxval = field.get_max(dateval)
                if value == maxval:
                    fieldnum -= 1
                    i -= 1
                else:
                    values[field.name] = value + 1
                    i += 1

        difference = datetime(**values) - dateval.replace(tzinfo=None)
        dateval = datetime_utc_add(dateval, difference)
        return dateval, fieldnum

    def _set_field_value(self, dateval, fieldnum, new_value):
        values = {}
        for i, field in enumerate(self.fields):
            if field.REAL:
                if i < fieldnum:
                    values[field.name] = field.get_value(dateval)
                elif i > fieldnum:
                    values[field.name] = field.get_min(dateval)
                else:
                    values[field.name] = new_value

        return datetime(**values, tzinfo=SCHEDULER_TIMEZONE, fold=dateval.fold)

    def get_next_fire_time(self, previous_fire_time: datetime | None, now: datetime) -> datetime | None:
        """从当前时刻（含）或上一次触发之后查找，沿用上游补跑语义。"""
        if previous_fire_time:
            start_date = min(
                now.astimezone(UTC),
                datetime_utc_add(previous_fire_time, timedelta(microseconds=1)).astimezone(UTC),
            ).astimezone(SCHEDULER_TIMEZONE)
            if start_date == previous_fire_time:
                start_date = datetime_utc_add(start_date, timedelta(microseconds=1))
        else:
            start_date = now

        fieldnum = 0
        next_date = datetime_ceil(start_date).astimezone(SCHEDULER_TIMEZONE)
        while 0 <= fieldnum < len(self.fields):
            field = self.fields[fieldnum]
            curr_value = field.get_value(next_date)
            next_value = field.get_next_value(next_date)

            if next_value is None:
                # No valid value was found
                next_date, fieldnum = self._increment_field_value(next_date, fieldnum - 1)
            elif next_value > curr_value:
                # A valid, but higher than the starting value, was found
                if field.REAL:
                    next_date = self._set_field_value(next_date, fieldnum, next_value)
                    fieldnum += 1
                else:
                    next_date, fieldnum = self._increment_field_value(next_date, fieldnum)
            else:
                # A valid value was found, no changes necessary
                fieldnum += 1

        return next_date if fieldnum >= 0 else None

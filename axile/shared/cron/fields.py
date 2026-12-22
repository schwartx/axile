# Adapted from APScheduler 3.11.3 (MIT), see LICENSE.txt.
"""Cron 时间字段。"""

import re
from calendar import monthrange

from axile.shared.cron.expressions import (
    AllExpression,
    LastDayOfMonthExpression,
    MonthRangeExpression,
    RangeExpression,
    WeekdayRangeExpression,
)

MIN_VALUES = {
    "year": 1970,
    "month": 1,
    "day": 1,
    "week": 1,
    "day_of_week": 0,
    "hour": 0,
    "minute": 0,
    "second": 0,
}
MAX_VALUES = {
    "year": 9999,
    "month": 12,
    "day": 31,
    "week": 53,
    "day_of_week": 6,
    "hour": 23,
    "minute": 59,
    "second": 59,
}
SEPARATOR = re.compile(" *, *")


class BaseField:
    """将逗号分隔的表达式作为同一字段的多个候选值。"""

    REAL = True
    COMPILERS = [AllExpression, RangeExpression]

    def __init__(self, name, exprs):
        self.name = name
        self.compile_expressions(exprs)

    def get_min(self, dateval):
        """返回字段下界。"""
        return MIN_VALUES[self.name]

    def get_max(self, dateval):
        """返回该日期下的字段上界。"""
        return MAX_VALUES[self.name]

    def get_value(self, dateval):
        """读取当前日期的字段值。"""
        return getattr(dateval, self.name)

    def get_next_value(self, dateval):
        """返回不小于当前值的最小匹配值。"""
        smallest = None
        for expr in self.expressions:
            value = expr.get_next_value(dateval, self)
            if smallest is None or (value is not None and value < smallest):
                smallest = value

        return smallest

    def compile_expressions(self, exprs):
        """拆分并解析字段中的各项。"""
        self.expressions = []

        # Split a comma-separated expression list, if any
        for expr in SEPARATOR.split(str(exprs).strip()):
            self.compile_expression(expr)

    def compile_expression(self, expr):
        """选择匹配的表达式并校验范围。"""
        for compiler in self.COMPILERS:
            match = compiler.value_re.match(expr)
            if match:
                compiled_expr = compiler(**match.groupdict())

                try:
                    compiled_expr.validate_range(self.name)
                except ValueError as e:
                    raise ValueError(f"Error validating expression {expr!r}: {e}") from None

                self.expressions.append(compiled_expr)
                return

        raise ValueError(f'Unrecognized expression "{expr}" for field "{self.name}"')


class WeekField(BaseField):
    """ISO 周数，只参与匹配。"""

    REAL = False

    def get_value(self, dateval):
        """读取当前日期的字段值。"""
        return dateval.isocalendar()[1]


class DayOfMonthField(BaseField):
    """按实际月份限定日期上界。"""

    COMPILERS = BaseField.COMPILERS + [LastDayOfMonthExpression]

    def get_max(self, dateval):
        """返回该日期下的字段上界。"""
        return monthrange(dateval.year, dateval.month)[1]


class DayOfWeekField(BaseField):
    """星期只参与匹配，周一为零。"""

    REAL = False
    COMPILERS = BaseField.COMPILERS + [WeekdayRangeExpression]

    def get_value(self, dateval):
        """读取当前日期的字段值。"""
        return dateval.weekday()


class MonthField(BaseField):
    """月份支持数字及英文缩写。"""

    COMPILERS = BaseField.COMPILERS + [MonthRangeExpression]

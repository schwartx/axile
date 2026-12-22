"""交易接口声明与原生市场规则之间的数据转换。"""

from dataclasses import dataclass
from datetime import date
from enum import StrEnum

from axile.brokers import BrokerDescriptor, get_broker_plugin
from axile.shared.trading_calendar import CHINA_CALENDAR_ID, is_trading_day


def market_settings(descriptor: BrokerDescriptor) -> dict:
    """账户启动与只读预览使用同一份市场声明。"""
    schedule = descriptor.schedule
    calendar = descriptor.calendar
    return {
        "session": schedule.kind,
        "windows": [[window.start, window.end] for window in schedule.windows],
        "calendar": calendar.calendar_id if calendar else None,
        "label": calendar.label if calendar else None,
        "night": schedule.kind == "cn_futures" and schedule.night is not None,
    }


class CalendarDecisionStatus(StrEnum):
    """交易接口在指定自然日上的交易日历状态。"""

    AVAILABLE_OPEN = "available_open"
    AVAILABLE_CLOSED = "available_closed"
    UNAVAILABLE = "unavailable"
    NOT_REQUIRED = "not_required"


@dataclass(kw_only=True)
class CalendarDayDecision:
    """绩效分析与结算单查询需要的单日状态。"""

    status: CalendarDecisionStatus
    calendar_id: str | None = None
    label: str | None = None


def evaluate_broker_calendar_day(broker_type: str, day: date) -> CalendarDayDecision:
    """按交易接口声明查询交易日，不将未知日期视为休市。"""
    calendar = get_broker_plugin(broker_type).descriptor.calendar
    if calendar is None:
        return CalendarDayDecision(status=CalendarDecisionStatus.NOT_REQUIRED)
    open_day = is_trading_day(day) if calendar.calendar_id == CHINA_CALENDAR_ID else None
    status = {
        True: CalendarDecisionStatus.AVAILABLE_OPEN,
        False: CalendarDecisionStatus.AVAILABLE_CLOSED,
        None: CalendarDecisionStatus.UNAVAILABLE,
    }[open_day]
    return CalendarDayDecision(status=status, calendar_id=calendar.calendar_id, label=calendar.label)

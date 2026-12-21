"""柜台请求与连接恢复错误。"""

from datetime import datetime

from axile.brokers.connection_presentation import connection_problem
from axile.brokers.connection_state import ConnectionObservation


def _session_problem(label, summary, facts):
    """会话失效后需要创建新实例，阅读弹窗不会自动重连。"""
    return connection_problem(
        label,
        summary,
        facts={**facts, "会话状态": "已失效，需重建"},
        facts_title="会话信息",
        steps_title="重建会话",
        steps=("检查前置服务、网络和会话交易日信息。", "处理故障后创建新实例重新连接；发起连接本身不会确认恢复。"),
    )


class CtpRequestError(RuntimeError):
    """CTP 原生请求失败。"""

    def __init__(
        self,
        message: str,
        *,
        return_code: int | None = None,
        execution_error: str | None = None,
        error_id: int | None = None,
        broker_message: str | None = None,
        reason_code: str | None = None,
    ) -> None:
        super().__init__(message)
        self.return_code = return_code
        self.execution_error = execution_error
        self.error_id = error_id
        self.broker_message = broker_message
        self.reason_code = reason_code
        self.not_initialized = reason_code == "CTP_NOT_INITIALIZED"


class CtpSessionRecoveryRequired(CtpRequestError):
    """当前 CTP 会话失效，必须由宿主重建并重新核对。"""

    requires_session_recovery = True


class CtpTraderFrontDisconnected(CtpSessionRecoveryRequired):
    """交易前置报告链路断开，保留 SDK 原因码。"""

    trader_disconnected = True


def post_close_trader_disconnect(observation: ConnectionObservation) -> bool:
    """只标记已确认收盘的交易前置断线，执行中的通知仍由存储判断。"""
    if (observation.error or {}).get("exception_type") != CtpTraderFrontDisconnected.__name__:
        return False
    from axile.brokers.schedule_clock import (
        CN_FUTURES_DAY_PREPARE,
        CN_FUTURES_NIGHT_PREPARE,
        SCHEDULER_TIMEZONE,
        day_windows,
        overnight_windows,
        parse_hhmm,
    )
    from axile.shared.market_calendar import CalendarDecisionStatus, evaluate_broker_calendar_day, schedule_windows

    local = datetime.fromisoformat(observation.observed_at).astimezone(SCHEDULER_TIMEZONE)
    windows = schedule_windows("ctp")
    day_close = max(parse_hhmm(end) for _, end in day_windows(windows))
    night_close = max(parse_hhmm(end) for _, end in overnight_windows(windows))
    # 从盘前准备到整场收盘均需在线，包括日盘午休。
    clock = local.time()
    if not (night_close <= clock < CN_FUTURES_DAY_PREPARE or day_close <= clock < CN_FUTURES_NIGHT_PREPARE):
        return False
    return evaluate_broker_calendar_day("ctp", local.date()).status in {
        CalendarDecisionStatus.AVAILABLE_OPEN,
        CalendarDecisionStatus.AVAILABLE_CLOSED,
    }

"""账户连接实例身份、历史记录与会话收尾。"""

from __future__ import annotations

import hashlib
import json
import math
import traceback
from dataclasses import asdict, dataclass
from datetime import datetime
from uuid import uuid4

from loguru import logger

from axile.executor.connection_state import (
    CONNECTION_ERROR_SCOPE,
    ConnectionObservation,
)
from axile.server.native_store import native_operation, native_operation_sync


class AccountConnectionUnavailable(ConnectionError):
    """连接暂不可用；只读调用不得据此重新登录或重放交易请求。"""

    error_scope = CONNECTION_ERROR_SCOPE

    def __init__(self, message: str, *, cause: BaseException | None = None, retry_after: float = 0) -> None:
        super().__init__(message)
        self.execution_error = message
        self.retry_after = max(0, math.ceil(retry_after))
        self.technical_detail = str(cause) if cause is not None else message
        self.formatted_traceback = "".join(traceback.format_exception(cause)) if cause is not None else None


def connection_config_key(channel: object, config: object) -> str:
    """比较规范化连接配置；签名不公开，也不写日志。"""
    value = json.dumps([str(channel), config], sort_keys=True, ensure_ascii=False, default=str)
    return hashlib.sha256(value.encode()).hexdigest()


@dataclass(frozen=True)
class ConnectionBinding:
    """一个配置版本下最新获准上报的运行时实例。"""

    account_id: int
    config_key: str
    instance_id: str
    manually_disconnected: bool = False


def begin_connection_instance(account: object) -> ConnectionBinding | None:
    """注册最新实例，拒绝使用过期配置的调用方；重连不提前清除旧异常。"""
    account_id = getattr(account, "id", None)
    if account_id is None:
        return None
    key = connection_config_key(getattr(account, "trade_channel"), getattr(account, "account_config"))
    try:
        result = native_operation_sync(
            "connection_begin", {"account_id": account_id, "config_key": key, "instance_id": uuid4().hex}
        )
        return ConnectionBinding(**result) if result is not None else None
    except Exception:
        logger.exception("账户连接实例注册失败，不改变原始操作")
        return None


def _post_close_trader_disconnect(observation: ConnectionObservation) -> bool:
    if (observation.error or {}).get("exception_type") != "CtpTraderFrontDisconnected":
        return False
    from axile.channels.schedule_clock import (
        CN_FUTURES_DAY_PREPARE,
        CN_FUTURES_NIGHT_PREPARE,
        day_windows,
        overnight_windows,
        parse_hhmm,
    )
    from axile.server.cron import SCHEDULER_TIMEZONE
    from axile.server.trading_calendar import CalendarDecisionStatus, evaluate_channel_calendar_day, schedule_windows

    local = datetime.fromisoformat(observation.observed_at).astimezone(SCHEDULER_TIMEZONE)
    windows = schedule_windows("ctp")
    day_close = max(parse_hhmm(end) for _, end in day_windows(windows))
    night_close = max(parse_hhmm(end) for _, end in overnight_windows(windows))
    # 从盘前准备到整场收盘均需在线，包括日盘午休。
    clock = local.time()
    if not (night_close <= clock < CN_FUTURES_DAY_PREPARE or day_close <= clock < CN_FUTURES_NIGHT_PREPARE):
        return False
    return evaluate_channel_calendar_day("ctp", local.date()).status in {
        CalendarDecisionStatus.AVAILABLE_OPEN,
        CalendarDecisionStatus.AVAILABLE_CLOSED,
    }


def record_connection_observation(
    binding: ConnectionBinding | None,
    sequence: int,
    observation: ConnectionObservation,
    *,
    history: dict[str, object] | None = None,
) -> None:
    """只覆盖当前配置及实例的更新观察；正常时同时删除旧错误。"""
    if binding is None:
        return
    try:
        result = native_operation_sync(
            "connection_observe",
            {
                "binding": asdict(binding),
                "sequence": sequence,
                "observation": asdict(observation),
                "history": history,
                "post_close_trader_disconnect": _post_close_trader_disconnect(observation),
            },
        )
        if result["applied"]:
            from axile.server.connection_events import connection_hub

            connection_hub.changed(binding.account_id)
    except Exception:
        logger.exception("账户连接状态保存失败，不覆盖原始操作错误")


async def recover_connection_sessions() -> None:
    """服务重启撤销旧实例的写回权限，保留历史和主动断开意愿。"""
    from axile.server.connection_runtime import clear_sessions

    clear_sessions()
    await native_operation("connection_recover", {})


def end_connection_instance(
    binding: ConnectionBinding | None, message: str, error: BaseException | None = None
) -> None:
    """终止当前实例并撤销迟到响应；IPC 故障作为连接历史保留。"""
    if binding is None:
        return
    from axile.executor.algorithms.utils.clock import clock_now_iso
    from axile.server.connection_runtime import end_session
    from axile.server.error_details import exception_details

    end_session(binding, message, failed=error is not None)
    try:
        failure = (
            {"observed_at": clock_now_iso(), "message": message, "error": exception_details(error)}
            if error is not None
            else None
        )
        result = native_operation_sync("connection_end", {"binding": asdict(binding), "last_failure": failure})
        if result["applied"]:
            from axile.server.connection_events import connection_hub

            connection_hub.changed(binding.account_id)
    except Exception:
        logger.exception("账户会话结束状态保存失败 account_id={}", binding.account_id)

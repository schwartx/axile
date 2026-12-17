"""构造执行记录。暂存只冻结事实，终态事务提交后才唤醒通知。"""

from __future__ import annotations

from typing import Any
from uuid import uuid4

from loguru import logger

from axile.domain.execution import ExecutionTerminateMode
from axile.executor.algorithms.utils.clock import clock_async_sleep
from axile.executor.termination import TERMINATION_TRIGGER_OPERATOR, TERMINATION_TRIGGER_TIMEOUT, ExecutionTerminated
from axile.server._native import _core
from axile.server._native._trading import record_conclusion
from axile.server.business_facts.summary_refs import raise_business_fact_error
from axile.server.db.models.base import now_str
from axile.server.execution.receipts import Receipt
from axile.server.native_store import native_operation, native_operation_sync


def _record(account_id, execution_id, result, success, created_at):
    return {
        "account_id": account_id,
        "execution_id": execution_id,
        "raw_result": result,
        "is_success": int(success),
        "created_at": created_at,
        "input_id": str(uuid4()),
        "result_input_id": str(uuid4()),
    }


def stage_execute_result_sync(*, account_id: int, execution_id: str, result: dict[str, object]) -> None:
    """保留交易事实，额度和执行上下文收尾后再提交终态。"""
    request = _record(account_id, execution_id, result, bool(result.get("success")), now_str())
    request["stage_only"] = True
    native_operation_sync("persist_execution_state", request)


async def _persist_execute_record(
    *,
    account_id: int,
    execution_id: str | None,
    raw_result: dict[str, object],
    is_success: int,
    raw_input: dict[str, object] | None = None,
    asset_snapshot_id: int | None = None,
    timeout_notification: dict[str, object] | None = None,
) -> dict[str, Any]:
    """同一份请求只在写锁竞争时重试，终态、补发和 Outbox 由 Rust 同事务提交。"""
    from axile.server.execution.notification_outbox import wake_notifications

    request = _record(account_id, execution_id, raw_result, is_success, now_str())
    request["raw_input"] = raw_input
    if asset_snapshot_id is not None:
        request["asset_snapshot_id"] = asset_snapshot_id
    if timeout_notification is not None:
        request["timeout_notification"] = timeout_notification
    retrying = False
    while True:
        try:
            stored = await native_operation("persist_execution_state", request)
            break
        except _core.NativeError as error:
            if execution_id is None or error.args[:1] != ("EXECUTION_WRITE_BUSY",):
                raise_business_fact_error(error)
            if not retrying:
                logger.warning(
                    "执行结果写入被 SQLite 锁阻塞，将重试 account_id={} execution_id={}：{}",
                    account_id,
                    execution_id,
                    error.args[1],
                )
                retrying = True
            await clock_async_sleep(1.0)
    wake_notifications(stored["account_id"])
    return stored


async def finish(
    account_id: int,
    execution_id: str,
    result: dict[str, object],
    *,
    error: str | None = None,
    raw_input: dict[str, object] | None = None,
    asset_snapshot_id: int | None = None,
):
    """执行返回或抛错都由原生规则判定结论，包括休市跳过和部分成功。"""
    result = dict(result)
    skipped = record_conclusion(result, error is None, False, error or "")
    if error is not None:
        logger.log("INFO" if skipped else "ERROR", "{}", error)
    return await _persist_execute_record(
        account_id=account_id,
        execution_id=execution_id,
        raw_input=raw_input,
        raw_result=result,
        is_success=int(error is None),
        asset_snapshot_id=asset_snapshot_id,
    )


def _termination(
    row: Receipt,
    reason: str | None,
    mode: str,
    now: str,
    *,
    feedback: ExecutionTerminated | None = None,
    interrupted: bool = False,
) -> dict[str, Any]:
    result = {}
    record_conclusion(result, False, True, "")
    cancel = mode == ExecutionTerminateMode.CANCEL_PENDING.value
    attempted = feedback.cancel_attempted if feedback else False
    result["execution_kind"] = row.kind.value
    result["termination"] = {
        "reason": reason,
        "mode": mode,
        "trigger": feedback.trigger if feedback else TERMINATION_TRIGGER_OPERATOR,
        "requested_at": row.cancel_requested_at or now,
        "acked_at": feedback.acked_at if feedback else None,
        "finished_at": now,
        "cancel_attempted": cancel if attempted is None else attempted,
        "cancel_failed_order_ids": feedback.cancel_failed_order_ids if feedback else [],
        "forced": feedback.forced if feedback else interrupted,
        "cancel_unconfirmed": feedback.cancel_unconfirmed if feedback else interrupted and cancel,
        "cancel_details": feedback.cancel_details if feedback else {},
        "cancel_outcomes": feedback.cancel_outcomes if feedback else {},
    }
    return result


def cancelled_record(row: Receipt, reason: str | None, mode: ExecutionTerminateMode, now: str):
    """排队取消或清仓替换时，跟随受理事务写入，不单独提交。"""
    result = _termination(row, reason, mode.value, now)
    return _record(row.account_id, row.execution_id, result, False, now)


async def finish_termination(row: Receipt, feedback: ExecutionTerminated | None = None, *, account=None):
    """执行线程的反馈优先。进程中断没有撤单反馈，不能推断已经撤单。"""
    reason = feedback.reason if feedback and feedback.reason is not None else row.cancel_reason
    mode = (feedback.mode if feedback else None) or (row.terminate_mode or ExecutionTerminateMode.GRACEFUL).value
    result = _termination(row, reason, mode, now_str(), feedback=feedback, interrupted=feedback is None)
    alert = None
    if feedback and feedback.trigger == TERMINATION_TRIGGER_TIMEOUT:
        from axile.common.config import settings
        from axile.common.notification_context import EXECUTION_TIMEOUT_EVENT
        from axile.server.error_notifications import build_system_notification_context

        if settings.system_execution_notification_mode != "default" or settings.exe_err_feishu_key:
            alert = build_system_notification_context(
                RuntimeError(f"执行被总超时终止（execution_id={row.execution_id}）：{reason}"),
                account,
                event_type=EXECUTION_TIMEOUT_EVENT,
                execution_id=row.execution_id,
            )
    return await _persist_execute_record(
        account_id=row.account_id,
        execution_id=row.execution_id,
        raw_result=result,
        is_success=0,
        timeout_notification=alert,
    )

"""执行生命周期与后台任务编排."""

import asyncio
from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from typing import Any

import loguru

from axile.domain.execution import (
    ExecutionKind,
    ExecutionTaskStatus,
    ExecutionTerminateMode,
)
from axile.executor.termination import (
    TERMINATION_TRIGGER_TIMEOUT,
    ExecutionTerminated,
)
from axile.server.db.models import (
    now_str,
)
from axile.server.error_details import exception_details
from axile.server.error_notifications import send_feishu_error
from axile.server.execution.intents import (
    IntentNotRunnable,
    IntentSnapshot,
    SubmitResult,
    get_intent,
    submit_intent,
)
from axile.server.execution.records import append_terminated_execute_record
from axile.server.repositories import get_account_snapshot

type ExecutionRunner = Callable[[str], Awaitable[dict[str, Any]]]

_TIMEOUT_ALERT_BUDGET_SECONDS = 5.0
"""总超时告警的发送预算（秒）。.

Notes
-----
告警发生在终止收尾里，而账户的运行位要等收尾返回才释放，所以这里的耗时会直接推迟
下一次调度。取值与单个外网探测的超时同量级：够一个健康服务应答，又不至于让整条
串行探测链把运行位拖住几十秒。
"""


@dataclass(frozen=True, slots=True)
class _TerminationSnapshot:
    """收敛 execution terminated 异常中的关键字段。"""

    reason: str | None
    mode: str | None
    acked_at: str | None
    cancel_failed_order_ids: list[str]
    trigger: str
    forced: bool
    cancel_attempted: bool | None
    cancel_unconfirmed: bool
    cancel_details: dict[str, str]
    cancel_outcomes: dict[str, dict[str, object]]


def _resolve_termination_snapshot(
    exc: ExecutionTerminated,
    current_state: IntentSnapshot | None,
) -> _TerminationSnapshot:
    """从终止异常与持久化请求合并退出原因。"""
    state_mode = (
        None if current_state is None or current_state.terminate_mode is None else current_state.terminate_mode.value
    )
    return _TerminationSnapshot(
        reason=exc.reason if exc.reason is not None else None if current_state is None else current_state.cancel_reason,
        mode=exc.mode if exc.mode is not None else state_mode,
        acked_at=exc.acked_at,
        cancel_failed_order_ids=exc.cancel_failed_order_ids,
        trigger=exc.trigger,
        forced=exc.forced,
        cancel_attempted=exc.cancel_attempted,
        cancel_unconfirmed=exc.cancel_unconfirmed,
        cancel_details=exc.cancel_details,
        cancel_outcomes=exc.cancel_outcomes,
    )


async def _notify_timeout_termination_if_needed(
    account_id: int,
    execution_id: str,
    termination: _TerminationSnapshot,
) -> None:
    """
    在执行被总超时兜底截断时发出告警.

    Parameters
    ----------
    account_id : int
        当前 execution 所属账户 ID。
    execution_id : str
        当前 execution 标识。
    termination : _TerminationSnapshot
        已规范化的终止元信息。

    Returns
    -------
    None
        该函数仅发送通知，不返回结果。

    Notes
    -----
    人工终止不通知：发起的人本来就知道。总超时正相反——它恰恰是「没人知道」的那种，
    而终止在前端被归为「提前收尾」而非失败，一个每次都超时的账户看上去会毫无异常。
    通知失败不影响终止收尾本身。
    """
    if termination.trigger != TERMINATION_TRIGGER_TIMEOUT:
        return

    try:
        from axile.common.config import settings

        account = await get_account_snapshot(account_id)
        if account is None:
            return
        await send_feishu_error(
            RuntimeError(f"执行被总超时终止（execution_id={execution_id}）：{termination.reason}"),
            account,
            settings.exe_err_feishu_key,
            event_type="execution_timeout",
            execution_id=execution_id,
        )
    except Exception as exc:  # noqa: BLE001
        loguru.logger.warning(f"总超时告警发送失败 execution_id={execution_id}: {exc}")


async def _record_terminated_execution(
    *,
    account_id: int,
    execution_id: str,
    execution_kind: ExecutionKind,
    requested_at: str,
    finished_at: str,
    termination: _TerminationSnapshot,
) -> dict[str, Any]:
    """
    持久化终止记录并按需发送超时告警.

    Parameters
    ----------
    account_id : int
        当前 execution 所属账户 ID。
    execution_id : str
        当前 execution 标识。
    execution_kind : ExecutionKind
        当前执行类型。
    requested_at : str
        terminate 请求生效时间。
    finished_at : str
        终止完成时间。
    termination : _TerminationSnapshot
        已规范化的终止元信息。

    Returns
    -------
    dict[str, Any]
        持久化后的 terminated 执行记录。
    """
    record = await append_terminated_execute_record(
        account_id=account_id,
        execution_id=execution_id,
        execution_kind=execution_kind,
        reason=termination.reason,
        mode=termination.mode or ExecutionTerminateMode.GRACEFUL.value,
        requested_at=requested_at,
        acked_at=termination.acked_at,
        finished_at=finished_at,
        cancel_attempted=(
            termination.cancel_attempted
            if termination.cancel_attempted is not None
            else bool(termination.mode == ExecutionTerminateMode.CANCEL_PENDING.value)
        ),
        cancel_failed_order_ids=termination.cancel_failed_order_ids,
        trigger=termination.trigger,
        forced=termination.forced,
        cancel_unconfirmed=termination.cancel_unconfirmed,
        cancel_details=termination.cancel_details,
        cancel_outcomes=termination.cancel_outcomes,
    )
    if record["status"] != ExecutionTaskStatus.TERMINATED:
        return record
    try:
        await asyncio.wait_for(
            _notify_timeout_termination_if_needed(account_id, execution_id, termination),
            timeout=_TIMEOUT_ALERT_BUDGET_SECONDS,
        )
    except TimeoutError:
        loguru.logger.warning(f"总超时告警发送超时，已放弃 execution_id={execution_id}")
    return record


async def _run_execution_task(
    *, account_id: int, execution_id: str, execution_kind: ExecutionKind, runner: ExecutionRunner
):
    """组合准备期间也能被清仓替换或终止，执行前重新核对持久化身份。"""
    intent = await get_intent(execution_id)
    if not intent or intent.account_id != account_id or intent.status != ExecutionTaskStatus.QUEUED:
        return
    try:
        await runner(execution_id)
    except IntentNotRunnable:
        return
    except ExecutionTerminated as exc:
        current = await get_intent(execution_id)
        finished_at = now_str()
        await _record_terminated_execution(
            account_id=account_id,
            execution_id=execution_id,
            execution_kind=execution_kind,
            requested_at=(current.cancel_requested_at if current else None) or finished_at,
            finished_at=finished_at,
            termination=_resolve_termination_snapshot(exc, current),
        )
    except Exception as exc:
        from axile.server.execution.records import append_error_execute_record

        await append_error_execute_record(
            account_id=account_id, msg=str(exc), execution_id=execution_id, raw_result=exception_details(exc), error=exc
        )


async def run_queued_execution(intent: IntentSnapshot, trading) -> None:
    """执行一张已入队的调仓或清仓任务，共用完成、失败与终止收尾。"""
    from axile.server.execution import clear_positions, rebalance

    async def runner(execution_id: str) -> dict[str, Any]:
        if intent.kind == ExecutionKind.CLEAR_POSITIONS:
            account = await get_account_snapshot(intent.account_id)
            if account is None:
                raise ValueError("清仓账户不存在")
            return await clear_positions._run_clear_positions(
                trading,
                account,
                execution_id=execution_id,
                algorithm=intent.payload or None,
            )
        return await rebalance._run_account_rebalance(
            trading,
            intent.account_id,
            execution_id=execution_id,
            trigger_source=intent.trigger_source,
        )

    await _run_execution_task(
        account_id=intent.account_id,
        execution_id=intent.execution_id,
        execution_kind=intent.kind,
        runner=runner,
    )


async def enqueue_execute_trade(account_id: int, trigger_source: str = "manual") -> SubmitResult:
    """
    为账户提交一张调仓 intent.

    Parameters
    ----------
    account_id : int
        目标账户 ID。
    trigger_source : str, optional
        触发来源标识，默认值为 ``"manual"``。

    Returns
    -------
    SubmitResult
        准入结果（新建或合并）。

    Raises
    ------
    ValueError
        当目标账户不存在时抛出。
    AccountExecutionAlreadyRunningError
        当冲突表拒绝本次调仓时抛出。
    """
    return await submit_intent(account_id, ExecutionKind.REBALANCE, trigger_source)


async def enqueue_empty_positions(
    account_id: int,
    algorithm: dict[str, object] | None = None,
) -> SubmitResult:
    """
    为账户提交一张清仓 intent.

    Parameters
    ----------
    account_id : int
        目标账户 ID。
    algorithm : dict[str, object] | None, optional
        显式指定的清仓算法配置；为空时使用账户级默认配置。

    Returns
    -------
    SubmitResult
        准入结果（新建、合并或替换排队中的调仓）。

    Raises
    ------
    ValueError
        当目标账户不存在时抛出。
    AccountExecutionAlreadyRunningError
        当冲突表拒绝本次清仓时抛出。
    """
    return await submit_intent(
        account_id,
        ExecutionKind.CLEAR_POSITIONS,
        "empty_positions",
        payload=None if algorithm is None else dict(algorithm),
    )

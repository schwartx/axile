"""每账户独立受理、执行和排队。RPC 生命周期不控制交易。"""

from __future__ import annotations

import asyncio
import json
import os
from uuid import uuid4

from loguru import logger

from axile.channels.gm_sessions import GMSessionSettings
from axile.common.serialization import from_payload, to_payload
from axile.domain.execution import ExecutionKind, ExecutionTerminateMode
from axile.domain.execution import ExecutionTaskStatus as Status
from axile.executor.termination import (
    TERMINATION_TRIGGER_TIMEOUT,
    ExecutionSignal,
    ExecutionTerminated,
    ExecutionTerminationController,
)
from axile.server._native import _core
from axile.server._native._trading import record_conclusion
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.runtime import AccountRuntime
from axile.server.account_runtime.state import encode
from axile.server.account_runtime.transport import Busy
from axile.server.connection_state import AccountConnectionUnavailable
from axile.server.db.models import now_str
from axile.server.error_details import exception_details
from axile.server.execution import receipts, supplements
from axile.server.execution.execution_algorithms import resolve_execution_algorithm_name
from axile.server.execution.records import append_error_execute_record, append_terminated_execute_record
from axile.server.native_store import native_operation
from axile.server.repositories import get_account_snapshot


class CancelledBeforeStart(Exception):
    """准备期间被替换、取消或失去补发需求。"""


async def recover_interrupted(account_id):
    """只在旧进程退出后收尾，任何未执行的请求也不自动重发。"""
    for row in await receipts.open_receipts(account_id):
        if row.status == Status.TERMINATING:
            mode = row.terminate_mode or ExecutionTerminateMode.GRACEFUL
            await append_terminated_execute_record(
                account_id=account_id,
                execution_id=row.execution_id,
                execution_kind=row.kind,
                requested_at=row.cancel_requested_at or now_str(),
                finished_at=now_str(),
                acked_at=None,
                reason=row.cancel_reason,
                mode=mode.value,
                forced=True,
                cancel_attempted=False,
                cancel_unconfirmed=mode == ExecutionTerminateMode.CANCEL_PENDING,
                cancel_failed_order_ids=[],
            )
        else:
            reason = "上次执行中断，未自动续跑"
            await append_error_execute_record(
                account_id=account_id,
                execution_id=row.execution_id,
                msg=reason,
                raw_result={
                    "status": "FAILED",
                    "task_status": "FAILED",
                    "error": reason,
                    "interrupt_reason": "process_interrupted",
                    "outcome": "error",
                    "outcome_reason": "process_interrupted",
                    "execution_kind": row.kind.value,
                },
            )


async def recover_executions_on_startup():
    """独占账户后仅收尾，不从库里恢复命令。"""
    from pathlib import Path

    from axile.server.account_runtime.process import _exclusive
    from axile.server.core.db import database_path

    for key in {row.account_id for row in await receipts.open_receipts()}:
        with _exclusive(Path(database_path()).resolve(), key):
            await recover_interrupted(key)


def _kind(request):
    return ExecutionKind.CLEAR_POSITIONS if isinstance(request, pb.ClearPositionsRequest) else ExecutionKind.REBALANCE


def _algorithm(account, request):
    kind = _kind(request)
    trigger_source = request.trigger_source if kind == ExecutionKind.REBALANCE else "empty_positions"
    payload = (
        json.loads(request.algorithm_json) if kind == ExecutionKind.CLEAR_POSITIONS and request.algorithm_json else {}
    )
    if str(account.trade_channel) == "gm" and kind == ExecutionKind.REBALANCE:
        from axile.channels.gm_sessions import (
            AUCTION_PHASES,
            SHANGHAI,
            check_gm_operation,
            gm_phase,
            gm_session_context,
        )
        from axile.executor.algorithms.utils.clock import clock_now

        sessions = GMSessionSettings.from_channel_options(account.channel_options) or GMSessionSettings()
        now = clock_now(tz=SHANGHAI)
        context = json.loads(request.session_json) if request.session_json else None
        phase = gm_phase(now)
        if (
            context is not None
            or trigger_source == "scheduler"
            or (phase in AUCTION_PHASES and getattr(sessions, phase).enabled)
        ):
            context = context or gm_session_context(to_payload(sessions), now)
            check_gm_operation(now, context=context)
            request.session_json = encode(context)
    algorithm = resolve_execution_algorithm_name(
        account,
        kind,
        algorithm_override=payload if kind == ExecutionKind.CLEAR_POSITIONS and payload else None,
    )
    if kind == ExecutionKind.REBALANCE and (account.algorithm_schedule or account.product_algorithms):
        algorithm = None  # 等待阶段尚未选定，不能把默认算法显示成实际算法。
    return algorithm


def _cancel_record(row, reason, mode, now):
    result = {}
    record_conclusion(result, False, True, "")
    result["execution_kind"] = row.kind.value
    result["termination"] = {
        "reason": reason,
        "mode": mode.value,
        "trigger": "operator",
        "requested_at": now,
        "acked_at": None,
        "finished_at": now,
        "cancel_attempted": False,
        "cancel_failed_order_ids": [],
        "forced": False,
        "cancel_unconfirmed": False,
        "cancel_details": {},
        "cancel_outcomes": {},
    }
    return {
        "account_id": row.account_id,
        "execution_id": row.execution_id,
        "raw_result": result,
        "is_success": 0,
        "created_at": now,
        "input_id": uuid4().hex,
        "result_input_id": uuid4().hex,
    }


async def cancel_receipt(row, reason, mode):
    """排队取消和终止记录同事务。开跑后的终态由交易线程提交。"""
    if row.status not in (Status.QUEUED, Status.RUNNING):
        return row
    now = now_str()
    result = await native_operation(
        "execution_cancel_requested",
        {
            "execution_id": row.execution_id,
            "now": now,
            "reason": reason,
            "mode": mode.value,
            "record": _cancel_record(row, reason, mode, now) if row.status == Status.QUEUED else None,
        },
    )
    return from_payload(receipts.Receipt, result)


async def _save_acceptance(runtime, request, queued, merge):
    clear = isinstance(request, pb.ClearPositionsRequest)
    step = None if clear else request.supplement_step_id or None
    account = runtime.account
    now = now_str()
    data = {
        "account_id": runtime.account_id,
        "instance_id": runtime.state.binding.instance_id,
        "execution_id": queued.execution_id if merge else request.execution_id,
        "kind": _kind(request),
        "created_at": now,
        "channel": account.trade_channel,
        "trigger_source": "empty_positions" if clear else request.trigger_source,
        "supplement_step_id": step,
    }
    if step:
        data.update(
            supplements.calendar_context(
                str(account.trade_channel), GMSessionSettings.from_channel_options(account.channel_options)
            )
        )
    if merge:
        data["merged_id"] = request.execution_id
    else:
        data["algorithm"] = _algorithm(account, request)
        if queued:
            data["replacement"] = _cancel_record(queued, "superseded_by_clear", ExecutionTerminateMode.GRACEFUL, now)
    return await native_operation("execution_accepted", data)


def _launch(runtime, request):
    runtime.command = request
    runtime.state.begin(request.execution_id, _kind(request))
    runtime.execution = asyncio.create_task(_run(runtime, request))


async def accept(runtime: AccountRuntime, request):
    """账户内决定冲突和合并。受理证据提交后才返回，等待任务只保留原始请求。"""
    async with runtime.admission:
        if runtime.closing or runtime.retired:
            raise Busy("账户正在退出")
        previous = await receipts.receipt(request.execution_id, runtime.account_id)
        if previous:
            if previous.account_id != runtime.account_id or previous.kind != _kind(request):
                raise ValueError("执行身份冲突")
            return pb.ExecutionAccepted(
                execution_id=previous.execution_id,
                outcome=pb.ExecutionAccepted.CREATED
                if previous.execution_id == request.execution_id
                else pb.ExecutionAccepted.COALESCED,
            )
        await runtime.current()
        try:
            return await _admit(runtime, request)
        except _core.NativeError as exc:
            if exc.args[:1] == ("SUPPLEMENT_NOT_RUNNABLE",):
                return pb.ExecutionAccepted(outcome=pb.ExecutionAccepted.EXPIRED)
            raise


async def _admit(runtime, request):
    clear = ExecutionKind.CLEAR_POSITIONS
    kind = _kind(request)
    current = runtime.command
    started = current and runtime.state.progress.status in ("RUNNING", "TERMINATING")
    if started and (kind == clear or _kind(current) == clear):
        return pb.ExecutionAccepted(outcome=pb.ExecutionAccepted.BUSY)
    while True:
        waiting = runtime.pending or (current if not started else None)
        queued = await receipts.receipt(waiting.execution_id) if waiting else None
        if queued and queued.status != Status.QUEUED:
            if waiting is runtime.pending:
                runtime.pending = None
                continue
            queued = None
        if queued and queued.kind == clear and kind != clear:
            return pb.ExecutionAccepted(outcome=pb.ExecutionAccepted.BUSY)
        merge = queued is not None and queued.kind == kind
        if await _save_acceptance(runtime, request, queued, merge):
            break
        # 仅补发任务可能在受理事务前被主进程撤销，重新核实后决定。
    if merge and queued is not None:
        return pb.ExecutionAccepted(execution_id=queued.execution_id, outcome=pb.ExecutionAccepted.COALESCED)
    if runtime.execution:
        runtime.pending = request
    else:
        _launch(runtime, request)
    return pb.ExecutionAccepted(execution_id=request.execution_id)


async def begin(runtime, execution_id, *, algorithm=None):
    """组合准备期间仍可取消。实际交易前核验当前实例和补发步骤。"""
    async with runtime.admission:
        if runtime.command.execution_id != execution_id or runtime.closing or not runtime.ready:
            raise AccountConnectionUnavailable("账户未就绪")
        context = (
            supplements.calendar_context(
                str(runtime.account.trade_channel),
                GMSessionSettings.from_channel_options(runtime.account.channel_options),
            )
            if runtime.account.supplement
            else supplements.calendar_context(None)
        )
        if not await native_operation(
            "execution_started",
            {
                "execution_id": execution_id,
                "account_id": runtime.account_id,
                "instance_id": runtime.state.binding.instance_id,
                "algorithm": algorithm,
                "started_at": now_str(),
                **context,
            },
        ):
            raise CancelledBeforeStart
        runtime.state.progress.status = Status.RUNNING.value
        runtime.state.changed.set()


async def _run(runtime, request):
    key = request.execution_id
    try:
        await asyncio.wait_for(runtime.quota.wait_ready(), 10)
        await runtime.connect()
        async with runtime.slot:
            account = await runtime.current()
            if not runtime.ready:
                raise AccountConnectionUnavailable("执行前必须完成账户核对")
            row = await receipts.receipt(key)
            if row is None:
                raise RuntimeError("找不到已受理的执行")
            if row.status != Status.QUEUED:
                return
            runtime.controller = ExecutionTerminationController(ExecutionSignal())
            try:
                await _execute(runtime, request, row, account)
            finally:
                if runtime.executor is not None:
                    if runtime.executor.get_control_session() is not None:
                        await asyncio.to_thread(runtime._finish)
                    runtime.executor.ledger.end_execution()
    except Exception as exc:
        try:
            row = await receipts.receipt(key)
            if row is None or row.status in (Status.QUEUED, Status.RUNNING, Status.TERMINATING):
                await append_error_execute_record(
                    account_id=runtime.account_id,
                    msg=str(exc),
                    execution_id=key,
                    raw_result=exception_details(exc),
                    error=exc,
                )
        except Exception:
            runtime.retired = True
            logger.exception("执行事务未能收尾 execution_id={}", key)
    finally:
        async with runtime.admission:
            if runtime.termination_timer:
                runtime.termination_timer.cancel()
                runtime.termination_timer = None
            runtime.controller = None
            runtime.command = runtime.execution = None
            runtime.state.finish(key)
            if runtime.pending and not runtime.retired and not runtime.closing:
                pending, runtime.pending = runtime.pending, None
                _launch(runtime, pending)


async def _execute(runtime, request, row, account):
    from axile.server.execution import clear_positions, rebalance

    try:
        if row.kind == ExecutionKind.CLEAR_POSITIONS:
            await clear_positions._run_clear_positions(
                runtime,
                account,
                execution_id=row.execution_id,
                algorithm=json.loads(request.algorithm_json) if request.algorithm_json else None,
            )
        else:
            await rebalance._run_account_rebalance(
                runtime, runtime.account_id, execution_id=row.execution_id, trigger_source=request.trigger_source
            )
    except CancelledBeforeStart:
        return
    except ExecutionTerminated as exc:
        await _record_termination(row, exc)


async def terminate(runtime: AccountRuntime, request):
    """先提交终止请求再触发同步交易线程。"""
    mode = ExecutionTerminateMode(pb.TerminateRequest.Mode.Name(request.mode).lower())
    reason = request.reason if request.HasField("reason") else None
    cancelled = False
    primary = None
    async with runtime.admission:
        if request.HasField("execution_id"):
            row = await receipts.receipt(request.execution_id, runtime.account_id)
            if not row or row.account_id != runtime.account_id:
                raise LookupError("账户没有此执行")
            selected = [row]
        else:
            cancelled = await supplements.cancel_groups_locked(runtime.account_id, reason or "terminated")
            selected = await receipts.active_slots(runtime.account_id)
        for row in selected:
            if row is None:
                continue
            state = await cancel_receipt(row, reason, mode)
            if runtime.pending and runtime.pending.execution_id == state.execution_id:
                runtime.pending = None
            if state.status == Status.TERMINATING:
                _interrupt(runtime, state)
            primary = primary or state
    runtime.state.changed.set()
    return pb.Termination(
        execution_id=primary.execution_id if primary else None,
        status=primary.status.value if primary else None,
        supplements_cancelled=cancelled,
    )


def _interrupt(runtime: AccountRuntime, row):
    if runtime.state.progress.execution_id != row.execution_id or runtime.termination_timer:
        return
    controller = runtime.controller
    assert controller is not None
    controller.reason_provider = lambda: row.cancel_reason
    controller.mode_provider = lambda: row.terminate_mode.value
    controller.cancel_event.set()
    runtime.state.progress.status = Status.TERMINATING.value
    runtime.termination_timer = asyncio.get_running_loop().call_later(5, os._exit, 125)


async def _record_termination(row: receipts.Receipt, exc: ExecutionTerminated) -> None:
    """优先记录执行线程的撤单反馈，缺失的终止参数取自持久化请求。"""
    current = await receipts.receipt(row.execution_id)
    reason = exc.reason if exc.reason is not None else (current.cancel_reason if current else None)
    mode = exc.mode
    if mode is None and current and current.terminate_mode:
        mode = current.terminate_mode.value
    finished_at = now_str()
    record = await append_terminated_execute_record(
        account_id=row.account_id,
        execution_id=row.execution_id,
        execution_kind=row.kind,
        reason=reason,
        mode=mode or ExecutionTerminateMode.GRACEFUL.value,
        requested_at=(current.cancel_requested_at if current else None) or finished_at,
        acked_at=exc.acked_at,
        finished_at=finished_at,
        cancel_attempted=exc.cancel_attempted
        if exc.cancel_attempted is not None
        else mode == ExecutionTerminateMode.CANCEL_PENDING.value,
        cancel_failed_order_ids=exc.cancel_failed_order_ids,
        trigger=exc.trigger,
        forced=exc.forced,
        cancel_unconfirmed=exc.cancel_unconfirmed,
        cancel_details=exc.cancel_details,
        cancel_outcomes=exc.cancel_outcomes,
    )
    if record["status"] != Status.TERMINATED or exc.trigger != TERMINATION_TRIGGER_TIMEOUT:
        return

    from axile.common.config import settings
    from axile.server.error_notifications import send_feishu_error

    # 告警占用账户执行槽，限制等待时间。
    try:
        async with asyncio.timeout(5):
            account = await get_account_snapshot(row.account_id)
            if account is not None:
                await send_feishu_error(
                    RuntimeError(f"执行被总超时终止（execution_id={row.execution_id}）：{reason}"),
                    account,
                    settings.exe_err_feishu_key,
                    event_type="execution_timeout",
                    execution_id=row.execution_id,
                )
    except TimeoutError:
        logger.warning("总超时告警发送超时，已放弃 execution_id={}", row.execution_id)
    except Exception as error:
        logger.warning("总超时告警发送失败 execution_id={}: {}", row.execution_id, error)

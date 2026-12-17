"""每账户独立受理、执行和排队。RPC 生命周期不控制交易。"""

from __future__ import annotations

import asyncio
import json
import os
from functools import partial
from uuid import uuid4

from loguru import logger

from axile.channels.gm_sessions import GMSessionSettings
from axile.common.serialization import from_payload, to_payload
from axile.domain.execution import ExecutionKind, ExecutionTerminateMode
from axile.domain.execution import ExecutionTaskStatus as Status
from axile.executor.algorithms.exceptions import execution_error_message
from axile.executor.connection_state import connection_observer_scope
from axile.executor.execution import execute
from axile.executor.feishu_notifications import notify_execution
from axile.executor.session_closed import session_closed_scope
from axile.executor.termination import (
    TERMINATION_TRIGGER_TIMEOUT,
    ExecutionTerminated,
    ExecutionTerminationController,
)
from axile.server._native import _core
from axile.server._native._trading import record_conclusion
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.connection import require_ready
from axile.server.account_runtime.replay import begin_replay_execution, end_replay_execution
from axile.server.account_runtime.runtime import AccountRuntime, bounded
from axile.server.account_runtime.transport import Busy
from axile.server.channel_capabilities import missing_packages
from axile.server.connection_state import AccountConnectionUnavailable
from axile.server.core.log_config import execution_log_context
from axile.server.db.models import now_str
from axile.server.error_details import exception_details
from axile.server.execution import receipts, supplements
from axile.server.execution.execution_algorithms import resolve_execution_algorithm_name
from axile.server.execution.input_persistence import (
    execution_input_facts,
    persist_post_execute_assets_sync,
    persist_pre_execute_input_sync,
)
from axile.server.execution.notification_assets import load_notification_snapshot
from axile.server.execution.records import (
    append_error_execute_record,
    append_success_execute_record,
    append_terminated_execute_record,
    stage_execute_result_sync,
)
from axile.server.native_store import native_call, native_operation
from axile.server.repositories import get_account_snapshot
from axile.server.target_weight_snapshots import append_target_weight_snapshot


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


def request_kind(request):
    """按提交消息区分调仓与清仓。"""
    return ExecutionKind.CLEAR_POSITIONS if isinstance(request, pb.ClearPositionsRequest) else ExecutionKind.REBALANCE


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
        "kind": request_kind(request),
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
        if clear:
            override = json.loads(request.algorithm_json) if request.algorithm_json else None
            data["algorithm"] = resolve_execution_algorithm_name(account, ExecutionKind.CLEAR_POSITIONS, override)
        else:
            from axile.server.execution.rebalance import admission_algorithm

            data["algorithm"] = admission_algorithm(account, request)
        if queued:
            data["replacement"] = _cancel_record(queued, "superseded_by_clear", ExecutionTerminateMode.GRACEFUL, now)
    return await native_operation("execution_accepted", data)


def _launch(runtime, request):
    runtime.command = request
    runtime.state.begin(request.execution_id, request_kind(request))
    runtime.execution = asyncio.create_task(_run(runtime, request))


async def accept(runtime: AccountRuntime, request):
    """账户内决定冲突和合并。受理证据提交后才返回，等待任务只保留原始请求。"""
    async with runtime.admission:
        if runtime.closing or runtime.retired:
            raise Busy("账户正在退出")
        previous = await receipts.receipt(request.execution_id, runtime.account_id)
        if previous:
            if previous.account_id != runtime.account_id or previous.kind != request_kind(request):
                raise ValueError("执行身份冲突")
            return pb.ExecutionAccepted(
                execution_id=previous.execution_id,
                outcome=pb.ExecutionAccepted.CREATED
                if previous.execution_id == request.execution_id
                else pb.ExecutionAccepted.COALESCED,
            )
        await runtime.current()
        clear = ExecutionKind.CLEAR_POSITIONS
        kind = request_kind(request)
        current = runtime.command
        started = current and runtime.state.progress.status in ("RUNNING", "TERMINATING")
        if started and (kind == clear or request_kind(current) == clear):
            return pb.ExecutionAccepted(outcome=pb.ExecutionAccepted.BUSY)
        while True:
            waiting = runtime.pending or (current if not started else None)
            queued = await _waiting(runtime, waiting)
            if queued and queued.kind == clear and kind != clear:
                return pb.ExecutionAccepted(outcome=pb.ExecutionAccepted.BUSY)
            merge = queued is not None and queued.kind == kind
            try:
                if await _save_acceptance(runtime, request, queued, merge):
                    break
            except _core.NativeError as exc:
                if exc.args[:1] == ("SUPPLEMENT_NOT_RUNNABLE",):
                    return pb.ExecutionAccepted(outcome=pb.ExecutionAccepted.EXPIRED)
                raise
            # 仅补发任务可能在受理事务前被主进程撤销，重新核实后决定。
        if merge and queued is not None:
            return pb.ExecutionAccepted(execution_id=queued.execution_id, outcome=pb.ExecutionAccepted.COALESCED)
        if runtime.execution:
            runtime.pending = request
            runtime.state.changed.set()
        else:
            _launch(runtime, request)
        return pb.ExecutionAccepted(execution_id=request.execution_id)


async def _waiting(runtime, waiting):
    if waiting is None:
        return None
    queued = await receipts.receipt(waiting.execution_id)
    if queued and queued.status == Status.QUEUED:
        return queued
    if waiting is runtime.pending:
        runtime.pending = None
    return None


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


def trading_executor(runtime, account, execution_id, *, trigger_source, algorithm=None):
    """首次访问柜台时绑定本轮交易。组合计算后复核连接，只补齐实际下单信息。"""
    with runtime.resource_lock:
        executor = require_ready(runtime, account)
        guard = executor.get_control_session()
        if guard is not None:
            if guard.execution_id != execution_id or executor.account_execution_id != execution_id:
                raise RuntimeError("上一额度会话尚未提交")
            executor.execution_context.update(algorithm=algorithm, trigger_source=trigger_source)
            return executor

        executor.ledger.prepare_execution(execution_id)
        executor.set_execution_context(
            execution_id=execution_id, account_id=account.id, algorithm=algorithm, trigger_source=trigger_source
        )
        executor.set_termination_controller(runtime.controller)
        executor.set_progress_observer(partial(runtime.state.report, execution_id))
        executor.set_control_session(executor.resident_quota.open(account, execution_id))
        return executor


def _end_execution(runtime, executor):
    with runtime.resource_lock:
        try:
            executor.resident_quota.finish()
        finally:
            executor.set_progress_observer(None)
            executor.set_termination_controller(None)
            executor.set_execution_context(execution_id=None, account_id=None, algorithm=None)
            executor.ledger.end_execution()


def _trade_sync(runtime, request, account, algorithm, trade, evidence, notification):
    execution_id = request.execution_id
    clear = isinstance(request, pb.ClearPositionsRequest)
    executor = trading_executor(
        runtime,
        account,
        execution_id,
        trigger_source="empty_positions" if clear else request.trigger_source,
        algorithm=algorithm,
    )
    runtime.state.report(execution_id, "snapshot")
    identity = {"account_id": account.id, "execution_id": execution_id}

    def freeze(standard, initial):
        assets = to_payload(initial, mode="json")
        symbols = tuple(row["symbol"] for row in assets["positions"]) if clear else tuple(standard.curr_target)
        begin_replay_execution(runtime, execution_id, symbols)
        persist_pre_execute_input_sync(
            **identity, payload=execution_input_facts(standard, evidence), before_account_assets=assets
        )

    reason = "failed"
    try:
        if clear:
            output = executor.empty_positions(freeze=freeze, **trade)
        else:
            output = execute(executor, trade, freeze=freeze)
        if output.inputs is not None and output.inputs.server_notification:
            output = notify_execution(executor, output, notification)
        result = to_payload(output, mode="json", exclude={"inputs"})
        reason = str(output.status)
        if session_closed_scope(result) != "all":
            runtime.state.report(execution_id, "settling")
        persist_post_execute_assets_sync(**identity, payload=result)
        stage_execute_result_sync(**identity, result=result)
        return result, None if output.success else output.get_error_message() or "执行未成功完成"
    except ExecutionTerminated as exc:
        reason = "terminated"
        if exc.raw_result is not None:
            stage_execute_result_sync(**identity, result={**exc.raw_result, "outcome": reason})
        raise
    finally:
        end_replay_execution(runtime, reason)


async def _record_failure(runtime, key, trade, evidence, action, exc):
    from axile.server.execution.rebalance import PortfolioCalculationError

    try:
        row = await receipts.receipt(key)
        if row is None or row.status in (Status.QUEUED, Status.RUNNING, Status.TERMINATING):
            original = (
                exc.__cause__
                if isinstance(exc, PortfolioCalculationError) and isinstance(exc.__cause__, Exception)
                else exc
            )
            msg = execution_error_message(exc, action + "执行") if trade is not None else str(exc)
            logger.opt(exception=exc).error("账户 {} 执行 {} 失败 {}", runtime.account_id, key, msg)
            await append_error_execute_record(
                account_id=runtime.account_id,
                raw_input=execution_input_facts(trade, evidence) if trade is not None else None,
                msg=msg,
                execution_id=key,
                raw_result=exception_details(original),
                error=original,
            )
    except Exception:
        runtime.retired = True
        logger.exception("执行事务未能收尾 execution_id={}", key)


async def _run(runtime, request):
    from axile.server.execution import clear_positions, rebalance

    key = request.execution_id
    trade = None
    evidence = {}
    snapshot = None
    clear = isinstance(request, pb.ClearPositionsRequest)
    action = "清仓" if clear else "调仓"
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
            executor = runtime.executor
            runtime.controller = ExecutionTerminationController()
            log_context = execution_log_context(
                account_id=runtime.account_id,
                account_name=account.name,
                channel=account.trade_channel,
                execution_id=key,
            )
            termination = None
            with logger.contextualize(**log_context), connection_observer_scope(runtime.state.observe):
                try:
                    logger.info("{}开始", action)
                    if missing_packages(account.trade_channel):
                        raise ValueError(f"请先安装 {str(account.trade_channel).upper()} 对应的依赖")
                    if clear:
                        trade = await clear_positions.prepare_clear_positions(
                            account, json.loads(request.algorithm_json) if request.algorithm_json else None
                        )
                        algorithm = resolve_execution_algorithm_name(account, row.kind, trade["algorithm"])
                        timeout = None
                    else:
                        trade, evidence, snapshot = await rebalance.prepare_rebalance(runtime, account, request)
                        timeout = trade.execution_timeout
                        algorithm = resolve_execution_algorithm_name(
                            account, row.kind, None if account.product_algorithms else trade.algorithm
                        )
                    notification = await load_notification_snapshot(account, evidence.get("last_target"))
                    await begin(runtime, key, algorithm=algorithm)
                    if snapshot:
                        await append_target_weight_snapshot(**snapshot)
                    closed = None if clear else await rebalance.closed_session_result(account, trade)
                    if closed is None:
                        result, error = await bounded(
                            _trade_sync,
                            runtime,
                            request,
                            account,
                            algorithm,
                            trade,
                            evidence,
                            notification,
                            seconds=timeout + 60 if timeout and timeout > 0 else 600,
                        )
                except ExecutionTerminated as exc:
                    termination = exc
                finally:
                    if executor.account_execution_id == key:
                        await native_call(_end_execution, runtime, executor)

                if termination is not None:
                    await _record_termination(row, termination)
                    return
                if closed is not None:
                    result, asset_id = closed
                    await append_success_execute_record(
                        account,
                        execution_input_facts(trade, evidence),
                        result,
                        key,
                        execution_kind=row.kind,
                        asset_snapshot_id=asset_id,
                    )
                    return
                result["execution_kind"] = row.kind.value
                if error is None:
                    record = await append_success_execute_record(account, None, result, key)
                else:
                    record = await append_error_execute_record(
                        account_id=account.id, raw_result=result, msg=error, execution_id=key
                    )
                logger.info("{}完成 record_id={} success={}", action, record["record_id"], record["is_success"])
    except CancelledBeforeStart:
        return
    except Exception as exc:
        await _record_failure(runtime, key, trade, evidence, action, exc)
    finally:
        await _release(runtime, key)


async def _release(runtime, key):
    """在同一把准入锁内清理本次执行并启动等待命令。"""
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

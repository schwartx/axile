"""每账户独立受理、执行和排队。RPC 生命周期不控制交易。"""

from __future__ import annotations

import asyncio
import os

from loguru import logger

from axile.channels.gm_sessions import GMSessionSettings
from axile.common.serialization import to_payload
from axile.domain.execution import ExecutionKind, ExecutionTerminateMode
from axile.domain.execution import ExecutionTaskStatus as Status
from axile.executor.algorithms.exceptions import execution_error_message
from axile.executor.termination import (
    ExecutionTerminated,
    ExecutionTerminationController,
)
from axile.server._native import _core
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.runtime import Account, bounded
from axile.server.account_runtime.transport import Busy
from axile.server.channel_capabilities import missing_packages
from axile.server.connection_state import AccountConnectionUnavailable
from axile.server.core.log_config import execution_log_context
from axile.server.db.models import now_str
from axile.server.error_details import exception_details
from axile.server.execution import receipts, records, supplements
from axile.server.execution.inputs import clear_algorithm, execution_policy, recovery_facts
from axile.server.execution.notification_data import load_notification_snapshot
from axile.server.native_store import native_call, native_operation
from axile.server.target_weight_snapshots import append_target_weight_snapshot


class CancelledBeforeStart(Exception):
    """准备期间被替换、取消或失去补发需求。"""


def request_kind(request):
    """按提交消息区分调仓与清仓。"""
    return ExecutionKind.CLEAR_POSITIONS if isinstance(request, pb.ClearPositionsRequest) else ExecutionKind.REBALANCE


async def _save_acceptance(runtime, request, queued, merge):
    clear = isinstance(request, pb.ClearPositionsRequest)
    step = None if clear else request.supplement_step_id or None
    account = runtime.config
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
            data["algorithm"] = str(clear_algorithm(account).get("method", "SINGLE-MAKER"))
        else:
            from axile.server.execution.rebalance import admission_algorithm

            data["algorithm"] = admission_algorithm(account, request)
        if queued:
            data["replacement"] = records.cancelled_record(
                queued, "superseded_by_clear", ExecutionTerminateMode.GRACEFUL, now
            )
    return await native_operation("execution_accepted", data)


def _launch(runtime, request):
    runtime.command = request
    runtime.state.begin(request.execution_id, request_kind(request))
    runtime.task = asyncio.create_task(_run(runtime, request))


async def accept(runtime: Account, request):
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
        if runtime.task:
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
                str(runtime.config.trade_channel),
                GMSessionSettings.from_channel_options(runtime.config.channel_options),
            )
            if runtime.config.supplement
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


async def _record_failure(runtime, key, facts, action, exc):
    from axile.server.execution.rebalance import PortfolioCalculationError

    try:
        row = await receipts.receipt(key)
        if row and row.status not in (Status.QUEUED, Status.RUNNING, Status.TERMINATING):
            return
        original = (
            exc.__cause__
            if isinstance(exc, PortfolioCalculationError) and isinstance(exc.__cause__, Exception)
            else exc
        )
        msg = execution_error_message(exc, action + "执行") if facts is not None else str(exc)
        logger.opt(exception=exc).error("账户 {} 执行 {} 失败 {}", runtime.account_id, key, msg)
        await records.finish(
            runtime.account_id,
            key,
            exception_details(original),
            error=msg,
            raw_input=facts,
        )
    except Exception:
        runtime.retired = True
        logger.exception("执行事务未能收尾 execution_id={}", key)


async def _run(runtime, request):
    from axile.server.execution import rebalance

    key = request.execution_id
    facts = None
    evidence = {}
    snapshot = None
    clear = isinstance(request, pb.ClearPositionsRequest)
    action = "清仓" if clear else "调仓"
    try:
        await asyncio.wait_for(runtime.quota.wait_ready(), 10)
        await runtime.ensure_connected()
        async with runtime.slot:
            account = await runtime.current()
            if not runtime.ready:
                raise AccountConnectionUnavailable("执行前必须完成账户核对")
            row = await receipts.receipt(key)
            if row is None:
                raise RuntimeError("找不到已受理的执行")
            if row.status != Status.QUEUED:
                return
            executor = runtime.broker
            runtime.controller = ExecutionTerminationController()
            log_context = execution_log_context(
                account_id=runtime.account_id,
                account_name=account.name,
                channel=account.trade_channel,
                execution_id=key,
            )
            termination = None
            with logger.contextualize(**log_context):
                try:
                    logger.info("{}开始", action)
                    if missing_packages(account.trade_channel):
                        raise ValueError(f"请先安装 {str(account.trade_channel).upper()} 对应的依赖")
                    if clear:
                        policy = execution_policy(account, clear_algorithm(account), clear=True)
                        target = None
                        if account.execution_notification_code:
                            evidence["server_notification"] = True
                    else:
                        target, snapshot, raw = await rebalance.calculate_target(runtime, account, key)
                        policy, evidence = await rebalance.prepare_rebalance(account, request, raw)
                        if snapshot:
                            evidence["require_portfolio_positions"] = True
                    evidence.update({k: v for k, v in (await recovery_facts(account)).items() if v})
                    facts = evidence
                    timeout = None if clear else policy.execution_timeout
                    notification = await load_notification_snapshot(account, evidence.get("last_target"))
                    await begin(runtime, key, algorithm=policy.method_label)
                    if snapshot:
                        await append_target_weight_snapshot(**snapshot)
                    if target is not None:
                        runtime.update_target(target)
                    runtime.policy = policy
                    closed = None if clear or snapshot else await rebalance.closed_session_result(account, target)
                    if closed is None:
                        staged = await bounded(
                            runtime.execute,
                            row,
                            evidence,
                            notification,
                            seconds=timeout + 60 if timeout and timeout > 0 else 600,
                        )
                except ExecutionTerminated as exc:
                    termination = exc
                finally:
                    if executor.account_execution_id == key:
                        await native_call(runtime.end_execution, executor)

                if termination is not None:
                    current = await receipts.receipt(key) or row
                    await records.finish_termination(current, termination, account=account)
                    return
                if closed is None:
                    record = await records.finish_staged(row, staged)
                else:
                    result, asset_id = closed
                    result["execution_kind"] = row.kind.value
                    record = await records.finish(
                        row.account_id,
                        key,
                        result,
                        raw_input=records.input_facts(target, policy, {}, account) | facts,
                        asset_snapshot_id=asset_id,
                    )
                logger.info("{}完成 record_id={} success={}", action, record["record_id"], record["is_success"])
    except CancelledBeforeStart:
        return
    except Exception as exc:
        if facts is not None:
            facts = (
                records.input_facts(target, policy, {}, account) if target else to_payload(policy, mode="json")
            ) | facts
        await _record_failure(runtime, key, facts, action, exc)
    finally:
        await _release(runtime, key)


async def _release(runtime, key):
    """在同一把准入锁内清理本次执行并启动等待命令。"""
    async with runtime.admission:
        if runtime.termination_timer:
            runtime.termination_timer.cancel()
            runtime.termination_timer = None
        runtime.controller = None
        runtime.command = runtime.task = None
        runtime.state.finish(key)
        if runtime.pending and not runtime.retired and not runtime.closing:
            pending, runtime.pending = runtime.pending, None
            _launch(runtime, pending)


async def terminate(runtime: Account, request):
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
            state = await records.cancel_receipt(row, reason, mode)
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


def _interrupt(runtime: Account, row):
    if runtime.state.progress.execution_id != row.execution_id or runtime.termination_timer:
        return
    controller = runtime.controller
    assert controller is not None
    controller.reason = row.cancel_reason
    controller.mode = row.terminate_mode.value
    controller.cancel_event.set()
    runtime.state.progress.status = Status.TERMINATING.value
    runtime.termination_timer = asyncio.get_running_loop().call_later(5, os._exit, 125)

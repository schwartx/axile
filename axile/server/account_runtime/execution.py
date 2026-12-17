"""执行意图只由 Storage 准入。RPC 观察者不拥有账户任务。"""

from __future__ import annotations

import asyncio
import os

from loguru import logger

from axile.domain.execution import ExecutionKind, ExecutionTerminateMode
from axile.domain.execution import ExecutionTaskStatus as Status
from axile.executor.termination import (
    TERMINATION_TRIGGER_TIMEOUT,
    ExecutionSignal,
    ExecutionTerminated,
    ExecutionTerminationController,
)
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.runtime import AccountRuntime
from axile.server.account_runtime.trading import Trading
from axile.server.db.models import now_str
from axile.server.error_details import exception_details
from axile.server.execution import intents, supplements
from axile.server.execution.records import append_error_execute_record, append_terminated_execute_record
from axile.server.execution.resident_connection import AccountConnectionUnavailable
from axile.server.native_store import native_operation
from axile.server.repositories import get_account_snapshot


async def _append_interrupted_record(intent: intents.IntentSnapshot) -> None:
    """幂等补写进程中断的终态，不重复结算 intent 或通知。"""
    from axile.server.execution.intents import PROCESS_INTERRUPTED_REASON

    await append_error_execute_record(
        account_id=intent.account_id,
        msg=PROCESS_INTERRUPTED_REASON,
        raw_result={
            "status": "FAILED",
            "error": PROCESS_INTERRUPTED_REASON,
            "interrupt_reason": "process_interrupted",
            "outcome": "error",
            "outcome_reason": PROCESS_INTERRUPTED_REASON,
            "task_status": Status.FAILED.value,
            "execution_kind": intent.kind.value,
        },
        execution_id=intent.execution_id,
    )


async def recover_interrupted(account_id):
    """持有独占账户锁时结算旧实例，不重发已经认领的任务。"""
    running, queued = await intents.load_active_intents(account_id)
    if queued and queued.accepted_by:
        await _append_interrupted_record(queued)
    if running and running.status == Status.TERMINATING:
        mode = running.terminate_mode or ExecutionTerminateMode.GRACEFUL
        await append_terminated_execute_record(
            account_id=account_id,
            execution_id=running.execution_id,
            execution_kind=running.kind,
            requested_at=running.cancel_requested_at or now_str(),
            finished_at=now_str(),
            acked_at=None,
            reason=running.cancel_reason,
            mode=mode.value,
            forced=True,
            cancel_attempted=False,
            cancel_unconfirmed=mode == ExecutionTerminateMode.CANCEL_PENDING,
            cancel_failed_order_ids=[],
        )
    elif running:
        await _append_interrupted_record(running)
    for intent in await intents.list_interrupted_intents_without_record():
        if intent.account_id == account_id:
            await _append_interrupted_record(intent)


async def recover_intents_on_startup():
    """独占账户后再收敛已受理意图，其余队列仅唤醒。"""
    from pathlib import Path

    from axile.server.account_runtime.process import _exclusive
    from axile.server.core.db import database_path

    rows = await intents.active_intents()
    repair = await intents.list_interrupted_intents_without_record()
    keys = {row.account_id for row in rows if row.status != Status.QUEUED or row.accepted_by}
    for key in keys | {row.account_id for row in repair}:
        with _exclusive(Path(database_path()).resolve(), key):
            await recover_interrupted(key)
    for intent in rows:
        if intent.status != Status.QUEUED or intent.accepted_by:
            continue
        if await get_account_snapshot(intent.account_id) is None:
            await intents.mark_intent_finished(intent.execution_id, Status.FAILED, error="账户不存在")
            continue
        await intents.sync_account_live(intent.account_id)
        intents._wake(intent.account_id)


class Executions:
    """运行槽覆盖组合计算、下单、结果提交和清理。"""

    def __init__(self, runtime: AccountRuntime):
        self.runtime = runtime
        self.trading = Trading(runtime)
        self.wakeup = asyncio.Event()
        self._termination_timer = None

    async def _intent(self, execution_id):
        intent = await intents.get_intent(execution_id)
        if intent is None or intent.account_id != self.runtime.account_id:
            raise LookupError("账户没有此执行意图")
        return intent

    async def consume(self):
        """先扫描再等待。启动、重复唤醒及丢失唤醒都按同一持久化准入规则处理。"""
        runtime = self.runtime
        await runtime.quota.wait_ready()
        while True:
            self.wakeup.clear()
            try:
                running, queued = await intents.load_active_intents(runtime.account_id)
                if queued and not running and not runtime.closing and not runtime.retired:
                    runtime.state.begin(queued)
                    runtime.execution = asyncio.create_task(self._run(queued))
                    try:
                        await runtime.execution
                    finally:
                        runtime.execution = None
                    continue
            except Exception:
                logger.exception("账户消费执行意图失败 account_id={}", runtime.account_id)
            try:
                await asyncio.wait_for(self.wakeup.wait(), 5)
            except TimeoutError:
                pass

    async def _run(self, intent):
        runtime = self.runtime
        key = intent.execution_id
        try:
            try:
                await runtime.connect()
                if not runtime.ready:
                    raise AccountConnectionUnavailable("执行前必须完成账户核对")
            except Exception as exc:
                current = await self._intent(key)
                if current.status == Status.QUEUED and not current.accepted_by:
                    await append_error_execute_record(
                        account_id=runtime.account_id, msg=str(exc), execution_id=key, error=exc
                    )
                return
            async with runtime.slot:
                await runtime.current()
                if not await native_operation(
                    "intent_accept", {"execution_id": key, "instance_id": runtime.state.binding.instance_id}
                ):
                    if (await self._intent(key)).status == Status.QUEUED:
                        runtime.retired = True
                    return
                self.trading.controller = ExecutionTerminationController(ExecutionSignal())
                try:
                    await run_queued_execution(intent, self.trading)
                finally:
                    if runtime.executor is not None:
                        if runtime.executor.get_control_session() is not None:
                            await asyncio.to_thread(runtime._finish)
                        runtime.executor.ledger.end_execution()
        except Exception:
            runtime.retired = True
            logger.exception("执行事务未能收尾 execution_id={}", key)
        finally:
            if self._termination_timer:
                self._termination_timer.cancel()
                self._termination_timer = None
            runtime.state.finish(key)

    async def terminate(self, request):
        """持久化终止意图后才发出终止信号。"""
        account_id = self.runtime.account_id
        mode = ExecutionTerminateMode(pb.TerminateRequest.Mode.Name(request.mode).lower())
        reason = request.reason if request.HasField("reason") else None
        cancelled = False
        primary = None
        async with supplements.account_lock(account_id):
            if request.HasField("execution_id"):
                selected = [await self._intent(request.execution_id)]
            else:
                cancelled = await supplements.cancel_groups_locked(account_id, reason or "terminated")
                selected = await intents.load_active_intents(account_id)
            for intent in selected:
                if intent is None:
                    continue
                state = await intents.terminate(intent, reason, mode) if intent.status in intents.ACTIVE else intent
                if state and state.status == Status.TERMINATING:
                    self._interrupt(state)
                primary = primary or state
        self.runtime.state.changed.set()
        return pb.Termination(
            execution_id=primary.execution_id if primary else None,
            status=primary.status.value if primary else None,
            supplements_cancelled=cancelled,
        )

    def _interrupt(self, intent):
        if self.runtime.state.progress.execution_id != intent.execution_id or self._termination_timer:
            return
        controller = self.trading.controller
        controller.reason_provider = lambda: intent.cancel_reason
        controller.mode_provider = lambda: intent.terminate_mode.value
        controller.cancel_event.set()
        self.runtime.state.progress.status = Status.TERMINATING.value
        self._termination_timer = asyncio.get_running_loop().call_later(5, os._exit, 125)


async def run_queued_execution(intent: intents.IntentSnapshot, trading: Trading) -> None:
    """准备期间可能被清仓替换或终止，执行前重读当前意图。"""
    from axile.server.execution import clear_positions, rebalance

    key, account_id = intent.execution_id, intent.account_id
    current = await intents.get_intent(key)
    if not current or current.account_id != account_id or current.status != Status.QUEUED:
        return
    try:
        if current.kind == ExecutionKind.CLEAR_POSITIONS:
            account = await get_account_snapshot(account_id)
            if account is None:
                raise ValueError("清仓账户不存在")
            await clear_positions._run_clear_positions(
                trading, account, execution_id=key, algorithm=current.payload or None
            )
        else:
            await rebalance._run_account_rebalance(
                trading, account_id, execution_id=key, trigger_source=current.trigger_source
            )
    except intents.IntentNotRunnable:
        return
    except ExecutionTerminated as exc:
        await _record_termination(current, exc)
    except Exception as exc:
        await append_error_execute_record(
            account_id=account_id, msg=str(exc), execution_id=key, raw_result=exception_details(exc), error=exc
        )


async def _record_termination(intent: intents.IntentSnapshot, exc: ExecutionTerminated) -> None:
    """优先记录执行线程的撤单反馈，缺失的终止参数取自持久化请求。"""
    current = await intents.get_intent(intent.execution_id)
    reason = exc.reason if exc.reason is not None else (current.cancel_reason if current else None)
    mode = exc.mode
    if mode is None and current and current.terminate_mode:
        mode = current.terminate_mode.value
    finished_at = now_str()
    record = await append_terminated_execute_record(
        account_id=intent.account_id,
        execution_id=intent.execution_id,
        execution_kind=intent.kind,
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
            account = await get_account_snapshot(intent.account_id)
            if account is not None:
                await send_feishu_error(
                    RuntimeError(f"执行被总超时终止（execution_id={intent.execution_id}）：{reason}"),
                    account,
                    settings.exe_err_feishu_key,
                    event_type="execution_timeout",
                    execution_id=intent.execution_id,
                )
    except TimeoutError:
        logger.warning("总超时告警发送超时，已放弃 execution_id={}", intent.execution_id)
    except Exception as error:
        logger.warning("总超时告警发送失败 execution_id={}: {}", intent.execution_id, error)

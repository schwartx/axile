"""执行意图只由 Storage 准入。RPC 观察者不拥有账户任务。"""

from __future__ import annotations

import asyncio
import os

from loguru import logger

from axile.domain.execution import ExecutionTaskStatus as Status
from axile.domain.execution import ExecutionTerminateMode
from axile.executor.algorithms.utils.clock import clock_async_sleep
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.runtime import AccountRuntime
from axile.server.account_runtime.state import encode
from axile.server.account_runtime.trading import Trading
from axile.server.account_runtime.transport import Busy
from axile.server.db.models import now_str
from axile.server.execution import intents, registry, supplements
from axile.server.execution.records import append_terminated_execute_record
from axile.server.execution.resident_connection import AccountConnectionUnavailable
from axile.server.native_store import native_operation

ACTIVE = (Status.QUEUED, Status.RUNNING, Status.TERMINATING)


async def persisted(account_id, execution_id):
    """只返回该账户的已提交事实，含未完成的意图。"""
    result = await native_operation("execution_read", {"op": "status", "execution_id": execution_id})
    if not result or result["account_id"] != account_id:
        raise LookupError("账户没有此执行记录")
    return pb.ExecutionResult(
        execution_id=execution_id, status=result["status"], record_id=result["record_id"], status_json=encode(result)
    )


async def recover_interrupted(account_id):
    """调用者已获得独占账户锁。未确认的交易只核对、绝不重发。"""
    from axile.server.execution import dispatcher

    running, queued = await intents.load_active_intents(account_id)
    if queued and queued.accepted_by:
        await dispatcher._append_interrupted_record(queued)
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
        await dispatcher._append_interrupted_record(running)
    for intent in await intents.list_interrupted_intents_without_record():
        if intent.account_id == account_id:
            await dispatcher._append_interrupted_record(intent)


class Executions:
    """运行槽覆盖组合计算、下单、结果提交和清理。"""

    def __init__(self, runtime: AccountRuntime):
        self.runtime = runtime
        self.trading = Trading(runtime)
        self.admission = asyncio.Lock()
        self._termination_timer = None

    async def _intent(self, execution_id):
        intent = await intents.get_intent(execution_id)
        if intent is None or intent.account_id != self.runtime.account_id:
            raise LookupError("账户没有此执行意图")
        return intent

    async def accept(self, execution_id, kind):
        """从已有队列接手一笔任务，重复受理只返回原有状态。"""
        runtime = self.runtime
        async with self.admission:
            intent = await self._intent(execution_id)
            if intent.kind != kind:
                raise ValueError("执行类型与意图不符")
            if intent.status == Status.QUEUED and runtime.execution is None:
                await runtime.current()
                if not runtime.ready:
                    raise AccountConnectionUnavailable("执行前必须完成账户核对")
                if not await native_operation(
                    "intent_accept",
                    {
                        "execution_id": execution_id,
                        "instance_id": runtime.state.binding.instance_id,
                    },
                ):
                    current = await self._intent(execution_id)
                    if current.status == Status.QUEUED:
                        raise Busy("执行意图已被认领或账户会话已变化")
                    return pb.Accepted(execution_id=execution_id, status=current.status.value)
                runtime.state.begin(execution_id)
                runtime.execution = asyncio.create_task(self._run(intent), name=f"account-{execution_id}")
            elif intent.status == Status.QUEUED and execution_id != runtime.state.progress.execution_id:
                raise Busy("账户已有执行，保留当前排队意图")
            return pb.Accepted(execution_id=execution_id, status=intent.status.value)

    async def _run(self, intent):
        from axile.server.execution import dispatcher

        runtime = self.runtime
        async with runtime.slot:
            try:
                while True:
                    try:
                        await dispatcher._run_claimed_intent(intent, self.trading)
                        break
                    except intents.IntentNotRunnable as exc:
                        if not exc.retry:
                            break
                        await clock_async_sleep(0.4)
            except Exception:
                # 生命周期已处理普通交易失败。事务异常时保留原始事实，禁止同进程开下一笔。
                runtime.retired = True
                logger.exception("执行事务未能收尾 execution_id={}", intent.execution_id)
            finally:
                if self._termination_timer:
                    self._termination_timer.cancel()
                    self._termination_timer = None
                if runtime.executor is not None:
                    await asyncio.to_thread(runtime._finish)
                    runtime.executor.ledger.end_execution()
                runtime.state.finish(intent.execution_id)
                runtime.execution = None

    async def wait(self, execution_id):
        """取消、超时只中断观察，不影响交易线程。"""
        runtime = self.runtime
        if execution_id == runtime.state.progress.execution_id and runtime.execution:
            await asyncio.shield(runtime.execution)
        return await persisted(runtime.account_id, execution_id)

    async def terminate(self, request):
        """持久化终止意图后才发出终止信号。"""
        account_id = self.runtime.account_id
        mode = ExecutionTerminateMode(pb.TerminateRequest.Mode.Name(request.mode).lower())
        reason = request.reason if request.HasField("reason") else None
        cancelled = False
        async with supplements.account_lock(account_id):
            if request.HasField("execution_id"):
                intent = await self._intent(request.execution_id)
                if intent.status not in ACTIVE:
                    return pb.Termination(execution_id=intent.execution_id, status=intent.status.value)
                state = await registry._terminate_one_execution(intent, reason=reason, mode=mode)
            else:
                cancelled = await supplements.cancel_groups_locked(account_id, reason or "terminated")
                state = await registry.terminate_running_account_execution(account_id, reason=reason, mode=mode)
        if state and state.status == Status.TERMINATING and self.runtime.execution and not self._termination_timer:
            self._termination_timer = asyncio.get_running_loop().call_later(5, os._exit, 125)
        self.runtime.state.changed.set()
        return pb.Termination(
            execution_id=state.execution_id if state else None,
            status=state.status.value if state else None,
            supplements_cancelled=cancelled,
        )

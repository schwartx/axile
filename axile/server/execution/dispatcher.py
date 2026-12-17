"""每账户一个 dispatcher：认领 QUEUED intent 并串行跑完."""

from __future__ import annotations

import asyncio
from threading import Lock

import grpc
import loguru

from axile.domain.execution import ExecutionKind, ExecutionTaskStatus
from axile.executor.algorithms.utils.clock import clock_async_sleep
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.execution import ACTIVE, persisted
from axile.server.db.models import now_str
from axile.server.execution.intents import (
    IntentSnapshot,
    ensure_memory_from_intent,
    get_intent,
    load_active_intents,
    mark_intent_finished,
    sync_account_live,
)
from axile.server.execution.registry import (
    clear_queued_execution,
    clear_running_execution,
)
from axile.server.repositories import get_account_snapshot

_dispatch_tasks: dict[int, asyncio.Task[None]] = {}
_dispatch_guard = Lock()


def wake_account_dispatcher(account_id: int) -> None:
    """若该账户尚无 dispatcher 协程，则启动一个."""
    try:
        loop = asyncio.get_running_loop()
    except RuntimeError:
        loguru.logger.warning(f"无事件循环，无法唤醒 dispatcher account_id={account_id}")
        return

    with _dispatch_guard:
        current = _dispatch_tasks.get(account_id)
        if current is not None and not current.done():
            return
        _dispatch_tasks[account_id] = loop.create_task(
            _dispatch_account(account_id),
            name=f"axile-dispatch-{account_id}",
        )


async def _dispatch_account(account_id: int) -> None:
    """从已有意图派发 ID。观察阶段一直占用主服务的资产及目标刷新互斥槽。"""
    from axile.server.execution.notification_outbox import wake_notifications
    from axile.server.execution.registry import discard_queued_task, try_register_running_execution

    try:
        while True:
            running, queued = await load_active_intents(account_id)
            intent = running or queued
            if intent is None:
                from axile.server.execution.supplements import reap_cancelled_queue

                await reap_cancelled_queue(account_id)
                sync_account_live(account_id)
                return
            if not try_register_running_execution(account_id, intent.execution_id):
                await clock_async_sleep(0.4)
                continue
            try:
                result = await _dispatch(intent)
                if result.status not in ACTIVE:
                    discard_queued_task(account_id, intent.execution_id)
                    wake_notifications(account_id)
                else:
                    await clock_async_sleep(0.4)
            except Exception:
                loguru.logger.exception("账户派发中断，保留原始意图 account_id={}", account_id)
                await clock_async_sleep(2)
            finally:
                clear_running_execution(account_id, intent.execution_id)
    finally:
        with _dispatch_guard:
            _dispatch_tasks.pop(account_id, None)
        if not asyncio.current_task().cancelling():
            running, queued = await load_active_intents(account_id)
            if running or queued:
                wake_account_dispatcher(account_id)


async def _dispatch(intent):
    from axile.server.account_runtime.host import get_host
    from axile.server.account_runtime.transport import rpc
    from axile.server.execution.records import append_error_execute_record

    account_id = intent.account_id
    host = get_host()
    handle = await host.supervisor.get(account_id)
    if intent.status != ExecutionTaskStatus.QUEUED or intent.accepted_by:
        return await _observe(handle, intent.execution_id)
    account = await get_account_snapshot(account_id)
    host.views.configure(handle, account.is_started, now_str())
    try:
        await rpc(handle.stub.Connect, pb.ConnectRequest(), timeout=None)
    except Exception as exc:
        current = await get_intent(intent.execution_id)
        if current and current.status == ExecutionTaskStatus.QUEUED and not current.accepted_by:
            await append_error_execute_record(
                account_id=account_id, msg=str(exc), execution_id=intent.execution_id, error=exc
            )
        return await persisted(account_id, intent.execution_id)
    method = handle.stub.ClearPositions if intent.kind == ExecutionKind.CLEAR_POSITIONS else handle.stub.Execute
    try:
        await method(pb.Execution(execution_id=intent.execution_id), timeout=5)
    except grpc.aio.AioRpcError as exc:
        # 受理回包丢失只能观察原执行。持久化认领阻止同一任务在不同进程重复开跑。
        if exc.code() in (grpc.StatusCode.INVALID_ARGUMENT, grpc.StatusCode.FAILED_PRECONDITION):
            current = await get_intent(intent.execution_id)
            if current and current.status == ExecutionTaskStatus.QUEUED and not current.accepted_by:
                await append_error_execute_record(
                    account_id=account_id, msg=exc.details(), execution_id=intent.execution_id
                )
    return await _observe(handle, intent.execution_id)


async def _observe(handle, execution_id):
    from axile.server.account_runtime.host import get_host

    account_id = handle.binding.account_id
    request = pb.Execution(execution_id=execution_id)
    while handle.alive():
        try:
            return await handle.stub.WaitExecution(request, timeout=5)
        except grpc.aio.AioRpcError:
            result = await persisted(account_id, execution_id)
            if result.status not in ACTIVE:
                return result
            await clock_async_sleep(0.2)
    await asyncio.shield(handle.stopped)
    result = await persisted(account_id, execution_id)
    if result.status in ACTIVE:
        await get_host().supervisor.get(account_id)
        result = await persisted(account_id, execution_id)
    return result


async def wait_for_execution(account_id, execution_id):
    """等待者可独立取消或重新订阅。"""
    from axile.server.account_runtime.host import get_host

    result = await persisted(account_id, execution_id)
    while result.status in ACTIVE:
        handle = await get_host().supervisor.get(account_id)
        result = await _observe(handle, execution_id)
        if result.status in ACTIVE:
            await clock_async_sleep(0.2)
    return result


async def _run_claimed_intent(intent: IntentSnapshot, trading) -> None:
    """跑一张已排队的票（子 task，终止 QUEUED 时可单独取消）."""
    from axile.server.execution import lifecycle as execution_lifecycle

    task = asyncio.create_task(
        execution_lifecycle.run_queued_execution(intent, trading), name=f"axile-exec-{intent.execution_id}"
    )

    await asyncio.wait({task})
    if task.cancelled():
        await mark_intent_finished(
            intent.execution_id,
            ExecutionTaskStatus.TERMINATED,
            finished_at=now_str(),
        )
    else:
        task.result()
    sync_account_live(intent.account_id)


async def _append_interrupted_record(intent: IntentSnapshot) -> None:
    """幂等补写进程中断的终态，不重复结算 intent 或通知。"""
    from axile.server.execution.intents import PROCESS_INTERRUPTED_REASON
    from axile.server.execution.records import append_error_execute_record

    await append_error_execute_record(
        account_id=intent.account_id,
        msg=PROCESS_INTERRUPTED_REASON,
        raw_result={
            "status": "FAILED",
            "error": PROCESS_INTERRUPTED_REASON,
            "interrupt_reason": "process_interrupted",
            "outcome": "error",
            "outcome_reason": PROCESS_INTERRUPTED_REASON,
            "task_status": ExecutionTaskStatus.FAILED.value,
            "execution_kind": intent.kind.value,
        },
        execution_id=intent.execution_id,
    )


async def recover_intents_on_startup() -> None:
    """启动时中断 RUNNING/TERMINATING，修复中断终态并续跑 QUEUED."""
    from axile.server.execution.intents import (
        list_intents_by_status,
        list_interrupted_intents_without_record,
    )

    interrupted = await list_intents_by_status(
        ExecutionTaskStatus.RUNNING,
        ExecutionTaskStatus.TERMINATING,
    )
    for intent in interrupted:
        loguru.logger.warning(f"启动中断遗留 execution_id={intent.execution_id} account_id={intent.account_id}")
        await _append_interrupted_record(intent)
        clear_running_execution(intent.account_id, intent.execution_id)
        clear_queued_execution(intent.account_id, intent.execution_id)

    for intent in await list_interrupted_intents_without_record():
        await _append_interrupted_record(intent)
        clear_running_execution(intent.account_id, intent.execution_id)
        clear_queued_execution(intent.account_id, intent.execution_id)

    queued = await list_intents_by_status(ExecutionTaskStatus.QUEUED)
    accounts: set[int] = set()
    for intent in queued:
        if intent.accepted_by:
            await _append_interrupted_record(intent)
            continue
        account = await get_account_snapshot(intent.account_id)
        if account is None:
            await mark_intent_finished(
                intent.execution_id,
                ExecutionTaskStatus.FAILED,
                error="账户不存在",
            )
            continue
        ensure_memory_from_intent(intent, status=ExecutionTaskStatus.QUEUED)
        accounts.add(intent.account_id)
        sync_account_live(intent.account_id)
    for account_id in accounts:
        wake_account_dispatcher(account_id)


async def shutdown_dispatchers(*, grace_seconds: float = 2.0) -> None:
    """关停时取消在途 dispatcher/执行 task（best-effort）."""
    from axile.server.account_runtime.host import get_host

    tasks = list(_dispatch_tasks.values())
    for task in tasks:
        task.cancel()
    await asyncio.gather(*tasks, return_exceptions=True)
    calls = []
    for key, handle in list(get_host().supervisor.processes.items()):
        running, queued = await load_active_intents(key)
        active = running or (queued if queued and queued.accepted_by else None)
        if handle.alive() and active:
            calls.append(
                handle.stub.Terminate(
                    pb.TerminateRequest(execution_id=active.execution_id, reason="server_shutdown"),
                    timeout=grace_seconds,
                )
            )
    await asyncio.gather(*calls, return_exceptions=True)

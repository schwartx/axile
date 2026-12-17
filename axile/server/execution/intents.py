"""执行意图准入：冲突表、落库与状态 CAS."""

from __future__ import annotations

from dataclasses import dataclass
from typing import Any, Literal, cast

from axile.channels.gm_sessions import GMSessionSettings
from axile.channels.rebalance_signal import SIGNAL_CHANNEL
from axile.common.serialization import from_payload, to_payload
from axile.domain.execution import ExecutionKind, ExecutionTaskStatus, ExecutionTerminateMode
from axile.server._native import _core
from axile.server.business_facts.summary_refs import raise_business_fact_error
from axile.server.db.models import new_execution_id, now_str
from axile.server.db.models.account import AccountContext, AccountSnapshot
from axile.server.execution.execution_algorithms import resolve_execution_algorithm_name
from axile.server.execution.live import live_hub
from axile.server.native_store import native_operation

PROCESS_INTERRUPTED_REASON = "上次执行中断，未自动续跑"
SUPERSEDED_BY_CLEAR = "superseded_by_clear"

ACTIVE = (ExecutionTaskStatus.QUEUED, ExecutionTaskStatus.RUNNING, ExecutionTaskStatus.TERMINATING)


class AccountExecutionAlreadyRunningError(RuntimeError):
    """清仓与当前账户任务冲突。"""


class IntentNotRunnable(RuntimeError):
    """任务已取消或失去准入资格。"""


@dataclass(frozen=True)
class IntentSnapshot:
    """会话关闭后仍可使用的 intent 快照."""

    execution_id: str
    account_id: int
    kind: ExecutionKind
    trigger_source: str
    status: ExecutionTaskStatus
    payload: dict[str, Any]
    cancel_requested_at: str | None
    cancel_reason: str | None
    terminate_mode: ExecutionTerminateMode | None
    accepted_by: str | None = None


@dataclass(frozen=True)
class SubmitResult:
    """一次 submit_intent 的准入结果."""

    outcome: Literal["created", "coalesced", "skipped_busy"]
    execution_id: str | None
    account_id: int


def _snapshot(row: dict[str, Any]) -> IntentSnapshot:
    payload = dict(row["payload"])
    owner = payload.pop("_accepted_by", None)
    return from_payload(IntentSnapshot, {**row, "payload": payload, "accepted_by": owner})


async def _require_account(account_id: int) -> AccountSnapshot:
    from axile.server.repositories import get_account_snapshot

    account = await get_account_snapshot(account_id)
    if account is None:
        raise ValueError(f"无法执行任务 账户id: {account_id} 不存在")
    return account


async def get_intent(execution_id: str) -> IntentSnapshot | None:
    """按 execution_id 读取一张 intent."""
    row = await native_operation("intent_get", {"execution_id": execution_id})
    return None if row is None else _snapshot(row)


async def load_active_intents(account_id: int) -> tuple[IntentSnapshot | None, IntentSnapshot | None]:
    """返回账户当前 (running_or_terminating, queued)."""
    rows = await native_operation("intent_active", {"account_id": account_id})
    return (
        None if rows["running"] is None else _snapshot(rows["running"]),
        None if rows["queued"] is None else _snapshot(rows["queued"]),
    )


async def active_intents() -> list[IntentSnapshot]:
    """批量读取运行和排队任务."""
    rows = await native_operation("intent_list", {"statuses": ACTIVE})
    return [_snapshot(row) for row in rows]


async def list_interrupted_intents_without_record() -> list[IntentSnapshot]:
    """读取历史中断留下的缺失终态；修复只补结果，不重复结算通知。"""
    rows = await native_operation("intent_recovery", {})
    return [_snapshot(row) for row in rows["repair"]]


async def _intent_operation(name: str, request: dict[str, object]) -> Any:
    try:
        return await native_operation(name, request)
    except _core.NativeError as error:
        if error.args[:1] == ("ACCOUNT_CONFLICT",):
            from fastapi import HTTPException

            raise HTTPException(status_code=409, detail=error.args[1]) from error
        if error.args[:1] == ("SUPPLEMENT_NOT_RUNNABLE",):
            from axile.server.execution.supplements import SupplementNotRunnable

            raise SupplementNotRunnable(str(error.args[1])) from error
        raise_business_fact_error(error)


async def cas_intent_status(
    execution_id: str,
    expected: ExecutionTaskStatus,
    target: ExecutionTaskStatus,
    **fields: object,
) -> bool:
    """仅当当前状态为 expected 时更新 intent，返回是否成功."""
    result = await _intent_operation(
        "intent_cas",
        {"execution_id": execution_id, "expected": expected, "target": target, "fields": fields, "now": now_str()},
    )
    return bool(result["changed"])


async def mark_intent_finished(
    execution_id: str,
    status: ExecutionTaskStatus,
    *,
    error: str | None = None,
    finished_at: str | None = None,
) -> None:
    """将 intent 标为终态（幂等：已终态则忽略）."""
    finished = finished_at or now_str()
    result = await _intent_operation(
        "intent_finish",
        {"execution_id": execution_id, "status": status, "error": error, "finished_at": finished, "now": finished},
    )
    if not result["changed"]:
        return
    from axile.server.execution.notification_outbox import wake_notifications

    wake_notifications(result["intent"]["account_id"])


async def get_execution_status(execution_id: str):
    """从同一持久化快照读取执行意图或已提交结果。"""
    return await native_operation("execution_read", {"op": "status", "execution_id": execution_id})


async def busy(account_id: int) -> bool:
    """包含准备中与终止中的执行。"""
    return any(await load_active_intents(account_id))


async def sync_account_live(account_id: int):
    """只将持久化槽位投影到现有 SSE，进度由账户提供。"""
    running, queued = await load_active_intents(account_id)
    current = running or queued
    if current is None:
        live_hub.clear_live_account(account_id)
        return
    pending = queued if running else None
    live_hub.publish_slots(
        account_id=account_id,
        execution_id=current.execution_id,
        kind=current.kind.value,
        status=current.status.value.lower(),
        phase=None if running else "queued",
        pending_execution_id=pending.execution_id if pending else None,
        pending_kind=pending.kind.value if pending else None,
    )


async def _insert_intent(
    *,
    account: AccountContext,
    kind: ExecutionKind,
    trigger_source: str,
    payload: dict[str, object],
) -> IntentSnapshot:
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
        context = cast("dict[str, Any] | None", payload.get("gm_session"))
        phase = gm_phase(now)
        if (
            context is not None
            or trigger_source == "scheduler"
            or (phase in AUCTION_PHASES and getattr(sessions, phase).enabled)
        ):
            context = context or gm_session_context(to_payload(sessions), now)
            check_gm_operation(now, context=context)
            payload = {**payload, "gm_session": context}
    algorithm = resolve_execution_algorithm_name(
        account,
        kind,
        algorithm_override=payload if kind == ExecutionKind.CLEAR_POSITIONS and payload else None,
    )
    if kind == ExecutionKind.REBALANCE and (account.algorithm_schedule or account.product_algorithms):
        algorithm = None  # 等待阶段尚未选定，不能把默认算法显示成实际算法。
    row = await _intent_operation(
        "intent_insert",
        {
            "execution_id": new_execution_id(),
            "account_id": account.id,
            "kind": kind,
            "trigger_source": trigger_source,
            "channel": account.trade_channel,
            "algorithm": algorithm,
            "payload": payload,
            "created_at": now_str(),
            **_request_context(account, payload),
        },
    )
    return _snapshot(row)


def _request_context(account: AccountContext, payload: dict[str, object]) -> dict[str, object]:
    from axile.server.execution.supplements import calendar_context

    return (
        calendar_context(str(account.trade_channel), GMSessionSettings.from_channel_options(account.channel_options))
        if payload.get("supplement_step_id") is not None
        else calendar_context(None)
    )


async def terminate(intent: IntentSnapshot, reason: str | None, mode: ExecutionTerminateMode):
    """先提交终止意愿。排队任务直接写终态，运行任务由账户执行线程收尾。"""
    from axile.server.execution.records import append_terminated_execute_record

    if intent.status == ExecutionTaskStatus.TERMINATING:
        return intent
    queued = intent.status == ExecutionTaskStatus.QUEUED
    now = now_str()
    changed = await cas_intent_status(
        intent.execution_id,
        intent.status,
        ExecutionTaskStatus.TERMINATED if queued else ExecutionTaskStatus.TERMINATING,
        cancel_requested_at=now,
        cancel_reason=reason,
        terminate_mode=mode.value,
        finished_at=now if queued else None,
    )
    if not changed:
        return None
    if queued:
        await append_terminated_execute_record(
            account_id=intent.account_id,
            execution_id=intent.execution_id,
            execution_kind=intent.kind,
            reason=reason,
            mode=mode.value,
            requested_at=now,
            acked_at=None,
            finished_at=now,
            cancel_attempted=False,
            cancel_failed_order_ids=[],
        )
    return await get_intent(intent.execution_id)


async def submit_intent(
    account_id: int,
    kind: ExecutionKind,
    trigger_source: str,
    *,
    payload: dict[str, object] | None = None,
    on_conflict: Literal["raise", "skip"] = "raise",
) -> SubmitResult:
    """每账户最多一个运行任务和一个排队任务。跨进程竞争由 Storage CAS 决定。"""
    from axile.server.execution.supplements import account_lock

    async with account_lock(account_id):
        account = await _require_account(account_id)
        if account.trade_channel == SIGNAL_CHANNEL:
            raise ValueError("调仓信号账户不支持交易执行")
        while True:
            try:
                result = await _submit_intent(account, kind, trigger_source, payload or {})
                if result:
                    break
            except AccountExecutionAlreadyRunningError:
                if on_conflict == "skip":
                    return SubmitResult("skipped_busy", None, account_id)
                raise
            except _core.NativeError as exc:
                if exc.args[:1] != ("INTENT_CONFLICT",):
                    raise
    _wake(account_id)
    await sync_account_live(account_id)
    return result


async def _submit_intent(account, kind, trigger_source, payload):
    account_id = account.id
    running, queued = await load_active_intents(account_id)
    clear = ExecutionKind.CLEAR_POSITIONS
    if (running and (running.kind == clear or kind == clear)) or (queued and queued.kind == clear and kind != clear):
        raise AccountExecutionAlreadyRunningError(f"账户 {account_id} 已有调仓任务在执行中")
    if queued and queued.kind == kind:
        await _intent_operation(
            "intent_coalesce",
            {
                "execution_id": queued.execution_id,
                "account_id": account_id,
                "payload": payload,
                **_request_context(account, payload),
            },
        )
        return SubmitResult("coalesced", queued.execution_id, account_id)
    if queued and not await terminate(queued, SUPERSEDED_BY_CLEAR, ExecutionTerminateMode.GRACEFUL):
        return None
    created = await _insert_intent(account=account, kind=kind, trigger_source=trigger_source, payload=payload)
    return SubmitResult("created", created.execution_id, account_id)


def _wake(account_id: int):
    from axile.server.account_runtime.supervisor import get_supervisor

    get_supervisor().wake(account_id)


async def promote_intent_to_running(execution_id: str, account_id: int, *, algorithm: str | None = None) -> None:
    """实际下单前复核补发需求，取消先于 CAS 时禁止执行。"""
    from axile.server.execution.supplement_notifications import validate_execution_requests
    from axile.server.execution.supplements import account_lock

    async with account_lock(account_id):
        if not await validate_execution_requests(execution_id):
            await mark_intent_finished(execution_id, ExecutionTaskStatus.TERMINATED)
            raise IntentNotRunnable("补发需求已取消或过期")
        if not await cas_intent_status(
            execution_id,
            ExecutionTaskStatus.QUEUED,
            ExecutionTaskStatus.RUNNING,
            started_at=now_str(),
            **({"algorithm": algorithm} if algorithm is not None else {}),
        ):
            raise IntentNotRunnable(f"intent {execution_id} 未能从 QUEUED 推进到 RUNNING")

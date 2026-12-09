"""执行生命周期重构后的回归测试。"""

from __future__ import annotations

import asyncio
from types import SimpleNamespace
from unittest.mock import AsyncMock

import pytest

from axile.common.serialization import from_payload, to_payload
from axile.common.trade_channel import TradeChannel
from axile.domain.execution import ExecutionKind, ExecutionTaskStatus, ExecutionTerminateMode
from axile.executor.termination import ExecutionTerminated
from axile.server.db.models.account import AccountSnapshot
from axile.server.execution import clear_positions, intents, rebalance, records
from axile.server.execution import lifecycle as execution_lifecycle
from axile.server.execution import registry as execution_registry
from axile.server.execution.intents import IntentSnapshot
from tests.unit.server._business_facts_test_support import seed_account
from tests.unit.server._execution_test_support import build_account
from tests.unit.server._native_read_views import execution_receipt


async def _terminate_task(monkeypatch, state, exc):
    finished = AsyncMock()
    monkeypatch.setattr(execution_lifecycle, "mark_intent_finished", finished)
    monkeypatch.setattr(execution_lifecycle, "sync_account_live", lambda _account_id: None)

    async def runner(_execution_id):
        raise exc

    await execution_lifecycle._run_execution_task(
        account_id=state.account_id,
        execution_id=state.execution_id,
        execution_kind=state.execution_kind,
        runner=runner,
    )
    finished.assert_not_awaited()
    assert execution_registry.get_running_execution_id(state.account_id) is None
    assert execution_registry.get_queued_execution_id(state.account_id) is None


@pytest.mark.parametrize("kind", list(ExecutionKind))
def test_queued_execution_terminated_persists_record_and_updates_state(monkeypatch, kind) -> None:
    """调仓与清仓 terminate 共用收尾逻辑，并同步更新状态与事件。"""
    execution_id = "exec-queued-terminated-1"
    state = execution_registry.ExecutionTaskState(
        execution_id=execution_id,
        account_id=1,
        execution_kind=kind,
        status=ExecutionTaskStatus.RUNNING,
        created_at="2026-03-27T10:00:00",
        cancel_requested_at="2026-03-27T10:00:01",
        channel=TradeChannel("ctp"),
        algorithm="SINGLE-MAKER",
    )
    outcomes = {"ag2612:old": {"request_status": "restricted", "terminal": False, "query_error": None}}
    captured: dict[str, object] = {"events": []}
    execution_registry.set_execution_task_state(execution_id, state)

    async def fake_append_terminated_execute_record(**kwargs: object) -> dict:
        captured["record_kwargs"] = kwargs
        return execution_receipt(account_id=1, is_success=0, record_id=321, status="TERMINATED")

    async def fake_append_execution_event(**kwargs: object) -> None:
        events = captured["events"]
        assert isinstance(events, list)
        events.append(kwargs)

    monkeypatch.setattr(execution_lifecycle, "append_terminated_execute_record", fake_append_terminated_execute_record)
    monkeypatch.setattr(execution_lifecycle, "append_execution_event", fake_append_execution_event)
    monkeypatch.setattr(execution_lifecycle, "now_str", lambda: "2026-03-27T10:00:05")

    try:
        asyncio.run(
            _terminate_task(
                monkeypatch,
                state,
                ExecutionTerminated(
                    reason="manual stop",
                    mode=ExecutionTerminateMode.GRACEFUL.value,
                    acked_at="2026-03-27T10:00:03",
                    cancel_failed_order_ids=["order-1"],
                    cancel_outcomes=outcomes,
                ),
            )
        )
        current_state = state
    finally:
        execution_registry._execution_tasks.pop(execution_id, None)

    assert captured["record_kwargs"] == {
        "account_id": 1,
        "execution_id": execution_id,
        "execution_kind": kind,
        "reason": "manual stop",
        "mode": ExecutionTerminateMode.GRACEFUL.value,
        "requested_at": "2026-03-27T10:00:01",
        "acked_at": "2026-03-27T10:00:03",
        "finished_at": "2026-03-27T10:00:05",
        "cancel_attempted": False,
        "cancel_failed_order_ids": ["order-1"],
        # 人工终止的默认来源；超时终止会在同一位置落 "timeout"。
        "trigger": "operator",
        "forced": False,
        "cancel_unconfirmed": False,
        "cancel_details": {},
        "cancel_outcomes": outcomes,
    }
    assert captured["events"] == [
        {
            "execution_id": execution_id,
            "account_id": 1,
            "channel": TradeChannel("ctp"),
            "algorithm": "SINGLE-MAKER",
            "event_type": execution_lifecycle.ExecutionEventType.EXECUTION_TERMINATED,
            "status": execution_lifecycle.ExecutionEventStatus.WARNING,
            "reason_family": execution_lifecycle.ExecutionReasonFamily.SYSTEM,
            "reason_code": "COMMON.EXECUTION_TERMINATED",
            "details": {
                "termination": {
                    "reason": "manual stop",
                    "mode": ExecutionTerminateMode.GRACEFUL.value,
                    "trigger": "operator",
                    "execution_kind": kind.value,
                    "cancel_failed_order_ids": ["order-1"],
                    "forced": False,
                    "cancel_unconfirmed": False,
                    "cancel_details": {},
                    "cancel_outcomes": outcomes,
                }
            },
        }
    ]
    assert current_state is not None
    assert current_state.status == ExecutionTaskStatus.TERMINATED
    assert current_state.finished_at == "2026-03-27T10:00:05"
    assert current_state.record_id == 321
    assert current_state.is_success == 0


@pytest.mark.parametrize("kind", list(ExecutionKind))
def test_run_execution_task_uses_state_termination_fallbacks(monkeypatch, kind) -> None:
    """后台 terminate 分支应回退到内存状态中的 reason/mode。"""
    execution_id = "exec-queued-terminated-1"
    state = execution_registry.ExecutionTaskState(
        execution_id=execution_id,
        account_id=1,
        execution_kind=kind,
        status=ExecutionTaskStatus.QUEUED,
        created_at="2026-03-27T11:00:00",
        cancel_requested_at="2026-03-27T11:00:01",
        cancel_reason="risk stop",
        terminate_mode=ExecutionTerminateMode.CANCEL_PENDING,
        channel=TradeChannel("ctp"),
        algorithm="SINGLE-MAKER",
    )
    captured: dict[str, object] = {"events": []}
    execution_registry.set_execution_task_state(execution_id, state)
    execution_registry.try_register_running_execution(1, execution_id)

    async def fake_append_terminated_execute_record(**kwargs: object) -> dict:
        captured["record_kwargs"] = kwargs
        return execution_receipt(account_id=1, is_success=0, record_id=654, status="TERMINATED")

    async def fake_append_execution_event(**kwargs: object) -> None:
        events = captured["events"]
        assert isinstance(events, list)
        events.append(kwargs)

    async def fake_runner(_tracked_execution_id: str) -> SimpleNamespace:
        raise ExecutionTerminated(
            reason=None,
            mode=None,
            acked_at="2026-03-27T11:00:02",
            cancel_failed_order_ids=["order-9"],
        )

    async def fake_mark(*_a: object, **_k: object) -> None:
        return None

    monkeypatch.setattr(execution_lifecycle, "append_terminated_execute_record", fake_append_terminated_execute_record)
    monkeypatch.setattr(execution_lifecycle, "append_execution_event", fake_append_execution_event)
    monkeypatch.setattr(execution_lifecycle, "mark_intent_finished", fake_mark)
    monkeypatch.setattr(execution_lifecycle, "sync_account_live", lambda *_a, **_k: None)
    monkeypatch.setattr(execution_lifecycle, "now_str", lambda: "2026-03-27T11:00:05")

    try:
        asyncio.run(
            execution_lifecycle._run_execution_task(
                account_id=1,
                execution_id=execution_id,
                execution_kind=kind,
                runner=fake_runner,
            )
        )
        current_state = execution_registry.get_execution_task_state(execution_id)
    finally:
        execution_registry._execution_tasks.pop(execution_id, None)
        execution_registry.clear_running_execution(1, execution_id)

    assert captured["record_kwargs"] == {
        "account_id": 1,
        "execution_id": execution_id,
        "execution_kind": kind,
        "reason": "risk stop",
        "mode": ExecutionTerminateMode.CANCEL_PENDING.value,
        "requested_at": "2026-03-27T11:00:01",
        "acked_at": "2026-03-27T11:00:02",
        "finished_at": "2026-03-27T11:00:05",
        "cancel_attempted": True,
        "cancel_failed_order_ids": ["order-9"],
        "trigger": "operator",
        "forced": False,
        "cancel_unconfirmed": False,
        "cancel_details": {},
        "cancel_outcomes": {},
    }
    assert captured["events"] == [
        {
            "execution_id": execution_id,
            "account_id": 1,
            "channel": TradeChannel("ctp"),
            "algorithm": "SINGLE-MAKER",
            "event_type": execution_lifecycle.ExecutionEventType.EXECUTION_TERMINATED,
            "status": execution_lifecycle.ExecutionEventStatus.WARNING,
            "reason_family": execution_lifecycle.ExecutionReasonFamily.SYSTEM,
            "reason_code": "COMMON.EXECUTION_TERMINATED",
            "details": {
                "termination": {
                    "reason": "risk stop",
                    "mode": ExecutionTerminateMode.CANCEL_PENDING.value,
                    "trigger": "operator",
                    "execution_kind": kind.value,
                    "cancel_failed_order_ids": ["order-9"],
                    "forced": False,
                    "cancel_unconfirmed": False,
                    "cancel_details": {},
                    "cancel_outcomes": {},
                }
            },
        }
    ]
    assert current_state is not None
    assert current_state.status == ExecutionTaskStatus.TERMINATED
    assert current_state.finished_at == "2026-03-27T11:00:05"
    assert current_state.record_id == 654
    assert current_state.is_success == 0


def test_enqueue_empty_positions_delegates_to_submit_intent(monkeypatch) -> None:
    """清仓入队应走 submit_intent，不再直接占渠道锁。"""
    captured: dict[str, object] = {}

    async def fake_submit(
        account_id: int,
        kind: ExecutionKind,
        trigger_source: str,
        payload: dict[str, object] | None = None,
        on_conflict: str = "raise",
    ) -> execution_lifecycle.SubmitResult:
        captured["args"] = (account_id, kind, trigger_source, payload, on_conflict)
        return execution_lifecycle.SubmitResult(outcome="created", execution_id="exec-clear-1", account_id=account_id)

    monkeypatch.setattr(execution_lifecycle, "submit_intent", fake_submit)
    result = asyncio.run(execution_lifecycle.enqueue_empty_positions(71, algorithm={"method": "SINGLE-MAKER"}))
    assert result.execution_id == "exec-clear-1"
    assert captured["args"] == (
        71,
        ExecutionKind.CLEAR_POSITIONS,
        "empty_positions",
        {"method": "SINGLE-MAKER"},
        "raise",
    )


@pytest.mark.parametrize("kind", list(ExecutionKind))
def test_run_execution_task_uses_saved_result_without_finishing_twice(monkeypatch, kind) -> None:
    """后台任务按保存的记录收尾，不重复写 intent。"""
    execution_id = "exec-intent-finish-1"
    state = execution_registry.ExecutionTaskState(
        execution_id=execution_id,
        account_id=1,
        execution_kind=kind,
        status=ExecutionTaskStatus.QUEUED,
        created_at="2026-03-27T12:00:00",
        channel=TradeChannel("ctp"),
        algorithm="SINGLE-MAKER",
    )
    execution_registry.set_execution_task_state(execution_id, state)
    finished = AsyncMock()

    async def fake_runner(_tracked: str) -> SimpleNamespace:
        return execution_receipt(account_id=1, is_success=1, record_id=9, output_status="SUCCEEDED", status="SUCCEEDED")

    monkeypatch.setattr(execution_lifecycle, "mark_intent_finished", finished)
    monkeypatch.setattr(execution_lifecycle, "sync_account_live", lambda *_a, **_k: None)
    monkeypatch.setattr(execution_lifecycle, "now_str", lambda: "2026-03-27T12:00:05")

    try:
        asyncio.run(
            execution_lifecycle._run_execution_task(
                account_id=1,
                execution_id=execution_id,
                execution_kind=kind,
                runner=fake_runner,
            )
        )
    finally:
        execution_registry._execution_tasks.pop(execution_id, None)

    assert state.status == ExecutionTaskStatus.SUCCEEDED
    assert state.record_id == 9
    finished.assert_not_awaited()


@pytest.mark.parametrize("write_locked", [False, True], ids=["normal", "result-write-locked"])
def test_queue_serializes_coalesced_rebalances_and_clear(native_database, monkeypatch, write_locked) -> None:
    """调仓结果落库后推进队列，包括写锁冲突后的重试。"""
    from axile.server.execution import clear_positions, dispatcher, intents

    monkeypatch.setattr("axile.server.core.db.database_path", lambda: str(native_database))
    monkeypatch.setattr(intents, "_wake", lambda _account_id: None)
    waiting, release = asyncio.Event(), asyncio.Event()
    executed = []
    write_attempts = []
    native_operation = records.native_operation

    async def write_record(name, request):
        if name == "persist_execution_state" and request["execution_id"] == executed[0]:
            write_attempts.append(request.copy())
            if len(write_attempts) == 1:
                raise records._core.NativeError("EXECUTION_WRITE_BUSY", "database is locked")
        return await native_operation(name, request)

    async def wait_to_retry(seconds):
        assert seconds == 1.0
        waiting.set()
        await release.wait()

    if write_locked:
        monkeypatch.setattr(records, "native_operation", write_record)
        monkeypatch.setattr(records, "clock_async_sleep", wait_to_retry)

    finished = AsyncMock(wraps=execution_lifecycle.mark_intent_finished)
    monkeypatch.setattr(execution_lifecycle, "mark_intent_finished", finished)
    algorithm = {"method": "SINGLE-MAKER", "params": {"max_wait_seconds": 30}}

    async def complete(execution_id):
        return await records._persist_execute_record(
            account_id=1,
            execution_id=execution_id,
            raw_input={},
            raw_result={"status": "SUCCEEDED", "orders": [], "trades": []},
            is_success=1,
        )

    async def run_rebalance(account_id, execution_id, trigger_source):
        assert account_id == 1 and trigger_source == "manual"
        await intents.promote_intent_to_running(execution_id, account_id)
        assert execution_registry.get_running_execution_id(1) == execution_id
        executed.append(execution_id)
        if not write_locked:
            waiting.set()
            await release.wait()
        return await complete(execution_id)

    async def run_clear(account, execution_id, algorithm):
        assert account.id == 1 and algorithm == {"method": "SINGLE-MAKER", "params": {"max_wait_seconds": 30}}
        await intents.promote_intent_to_running(execution_id, account.id)
        executed.append(execution_id)
        return await complete(execution_id)

    monkeypatch.setattr(rebalance, "_run_account_rebalance", run_rebalance)
    monkeypatch.setattr(clear_positions, "_run_clear_positions", run_clear)

    async def run():
        await records.native_operation(
            "account_create",
            {"account": to_payload(build_account(portfolio_id=None), mode="json"), "now": "2026-10-24T10:00:00+08:00"},
        )
        first = await execution_lifecycle.enqueue_execute_trade(1)
        task = asyncio.create_task(dispatcher._dispatch_account(1))
        try:
            await asyncio.wait_for(waiting.wait(), timeout=2)
            second = await execution_lifecycle.enqueue_execute_trade(1)
            duplicate = await execution_lifecycle.enqueue_execute_trade(1)
            assert second.outcome == "created" and duplicate.outcome == "coalesced"
            assert first.execution_id != second.execution_id == duplicate.execution_id
            assert executed == [first.execution_id]
            if write_locked:
                running = await intents.get_intent(first.execution_id)
                queued = await intents.get_intent(second.execution_id)
                assert running.status == ExecutionTaskStatus.RUNNING
                assert queued.status == ExecutionTaskStatus.QUEUED
        finally:
            release.set()
            await asyncio.wait_for(task, timeout=2)

        clear = await execution_lifecycle.enqueue_empty_positions(1, algorithm=algorithm)
        await dispatcher._dispatch_account(1)
        assert executed == [first.execution_id, second.execution_id, clear.execution_id]
        if write_locked:
            first_write, retry_write = write_attempts
            assert first_write == retry_write
        finished.assert_not_awaited()
        for execution_id in executed:
            intent = await intents.get_intent(execution_id)
            assert intent.status == ExecutionTaskStatus.SUCCEEDED
        assert execution_registry.get_running_execution_id(1) is None
        assert execution_registry.get_queued_execution_id(1) is None

    try:
        asyncio.run(run())
    finally:
        for execution_id in executed:
            execution_registry.clear_running_execution(1, execution_id)
            execution_registry.clear_queued_execution(1, execution_id)
            execution_registry._execution_tasks.pop(execution_id, None)


def test_run_execution_task_rehydrates_queued_intent_without_memory(monkeypatch) -> None:
    """内存缺失但 intent 仍是 QUEUED 时应补水合再跑，而不是直接标终止。"""
    execution_id = "exec-rehydrate-queued-1"
    snapshot = IntentSnapshot(
        execution_id=execution_id,
        account_id=1,
        kind=ExecutionKind.REBALANCE,
        trigger_source="manual",
        status=ExecutionTaskStatus.QUEUED,
        channel=TradeChannel("ctp"),
        algorithm="SINGLE-MAKER",
        payload={},
        created_at="2026-03-27T12:00:00",
        started_at=None,
        finished_at=None,
        error=None,
        cancel_requested_at=None,
        cancel_reason=None,
        terminate_mode=None,
    )
    ran: dict[str, str] = {}
    finished = AsyncMock()

    async def fake_get_intent(eid: str) -> IntentSnapshot:
        assert eid == execution_id
        return snapshot

    async def fake_runner(tracked: str) -> SimpleNamespace:
        ran["id"] = tracked
        assert execution_registry.get_execution_task_state(tracked) is not None
        return execution_receipt(account_id=1, is_success=1, record_id=1, output_status="SUCCEEDED", status="SUCCEEDED")

    monkeypatch.setattr(execution_lifecycle, "get_intent", fake_get_intent)
    monkeypatch.setattr(execution_lifecycle, "mark_intent_finished", finished)
    monkeypatch.setattr(execution_lifecycle, "sync_account_live", lambda *_a, **_k: None)

    try:
        asyncio.run(
            execution_lifecycle._run_execution_task(
                account_id=1,
                execution_id=execution_id,
                execution_kind=ExecutionKind.REBALANCE,
                runner=fake_runner,
            )
        )
        assert ran["id"] == execution_id
        assert execution_registry.get_execution_task_state(execution_id).status == ExecutionTaskStatus.SUCCEEDED
        finished.assert_not_awaited()
    finally:
        execution_registry.clear_queued_execution(1, execution_id)
        execution_registry._execution_tasks.pop(execution_id, None)


def test_run_execution_task_missing_memory_skips_terminal_intent(monkeypatch) -> None:
    """内存缺失且 intent 已终态时不应再跑 runner。"""
    execution_id = "exec-missing-terminal-1"
    snapshot = IntentSnapshot(
        execution_id=execution_id,
        account_id=1,
        kind=ExecutionKind.REBALANCE,
        trigger_source="manual",
        status=ExecutionTaskStatus.TERMINATED,
        channel=TradeChannel("ctp"),
        algorithm="SINGLE-MAKER",
        payload={},
        created_at="2026-03-27T12:00:00",
        started_at=None,
        finished_at="2026-03-27T12:00:01",
        error=None,
        cancel_requested_at=None,
        cancel_reason=None,
        terminate_mode=None,
    )
    ran = False

    async def fake_get_intent(eid: str) -> IntentSnapshot:
        assert eid == execution_id
        return snapshot

    async def fake_runner(_tracked: str) -> SimpleNamespace:
        nonlocal ran
        ran = True
        return execution_receipt(account_id=1, is_success=1, record_id=1, status="SUCCEEDED")

    monkeypatch.setattr(execution_lifecycle, "get_intent", fake_get_intent)
    monkeypatch.setattr(execution_lifecycle, "sync_account_live", lambda *_a, **_k: None)

    asyncio.run(
        execution_lifecycle._run_execution_task(
            account_id=1,
            execution_id=execution_id,
            execution_kind=ExecutionKind.REBALANCE,
            runner=fake_runner,
        )
    )
    assert ran is False


def test_run_execution_task_retry_keeps_queued_slot(monkeypatch) -> None:
    """渠道锁占用时应保留 QUEUED 槽，好让终止仍能找到这张票."""
    execution_id = "exec-retry-queued-1"
    state = execution_registry.ExecutionTaskState(
        execution_id=execution_id,
        account_id=1,
        execution_kind=ExecutionKind.REBALANCE,
        status=ExecutionTaskStatus.QUEUED,
        created_at="2026-03-27T12:00:00",
        channel=TradeChannel("ctp"),
        algorithm="SINGLE-MAKER",
    )
    execution_registry.set_execution_task_state(execution_id, state)
    execution_registry.set_queued_execution(1, execution_id)

    async def fake_runner(_tracked: str) -> SimpleNamespace:
        raise execution_lifecycle.IntentNotRunnable("账户渠道锁占用中", retry=True)

    monkeypatch.setattr(execution_lifecycle, "sync_account_live", lambda *_a, **_k: None)

    try:
        with pytest.raises(execution_lifecycle.IntentNotRunnable):
            asyncio.run(
                execution_lifecycle._run_execution_task(
                    account_id=1,
                    execution_id=execution_id,
                    execution_kind=ExecutionKind.REBALANCE,
                    runner=fake_runner,
                )
            )
        assert execution_registry.get_queued_execution_id(1) == execution_id
        assert execution_registry.get_execution_task_state(execution_id) is not None
    finally:
        execution_registry.clear_queued_execution(1, execution_id)
        execution_registry._execution_tasks.pop(execution_id, None)


@pytest.mark.parametrize("kind", list(ExecutionKind))
def test_timeout_termination_is_distinguishable_from_operator(monkeypatch, kind) -> None:
    """总超时终止必须在落库与审计里与人工终止区分开（trigger=timeout）。"""
    execution_id = "exec-queued-terminated-timeout"
    state = execution_registry.ExecutionTaskState(
        execution_id=execution_id,
        account_id=1,
        execution_kind=kind,
        status=ExecutionTaskStatus.RUNNING,
        created_at="2026-07-27T10:00:00",
        channel=TradeChannel("ctp"),
        algorithm="SINGLE-MAKER",
    )
    captured: dict[str, object] = {"events": []}
    execution_registry.set_execution_task_state(execution_id, state)

    async def fake_append_terminated_execute_record(**kwargs: object) -> dict:
        captured["record_kwargs"] = kwargs
        return execution_receipt(account_id=1, is_success=0, record_id=777, status="TERMINATED")

    async def fake_append_execution_event(**kwargs: object) -> None:
        events = captured["events"]
        assert isinstance(events, list)
        events.append(kwargs)

    monkeypatch.setattr(execution_lifecycle, "append_terminated_execute_record", fake_append_terminated_execute_record)
    monkeypatch.setattr(execution_lifecycle, "append_execution_event", fake_append_execution_event)
    monkeypatch.setattr(execution_lifecycle, "now_str", lambda: "2026-07-27T10:03:00")

    try:
        asyncio.run(
            _terminate_task(
                monkeypatch,
                state,
                ExecutionTerminated(
                    reason="执行总超时（180s）",
                    mode=ExecutionTerminateMode.CANCEL_PENDING.value,
                    acked_at="2026-07-27T10:03:00",
                    trigger="timeout",
                ),
            )
        )
    finally:
        execution_registry._execution_tasks.pop(execution_id, None)

    record_kwargs = captured["record_kwargs"]
    assert isinstance(record_kwargs, dict)
    assert record_kwargs["trigger"] == "timeout"
    # 超时同样按 cancel_pending 收尾，因此 mode 不能用来区分二者。
    assert record_kwargs["mode"] == ExecutionTerminateMode.CANCEL_PENDING.value
    assert record_kwargs["cancel_attempted"] is True

    events = captured["events"]
    assert isinstance(events, list)
    assert events[0]["details"]["termination"]["trigger"] == "timeout"


def test_worker_backend_terminated_response_round_trips_trigger() -> None:
    """worker 进程内触发的超时，需经跨进程响应还原为 trigger=timeout 的异常。"""
    from axile.server.execution.worker_backend.manager import WorkerBackendManager
    from axile.server.execution.worker_backend.protocol import WorkerBackendResponse
    from axile.server.execution.worker_backend.worker_responses import _build_terminated_response

    response = _build_terminated_response(
        request_id="req-1",
        account=SimpleNamespace(trade_channel=TradeChannel("gm")),  # type: ignore[arg-type]
        exc=ExecutionTerminated(
            reason="执行总超时（180s）",
            mode=ExecutionTerminateMode.CANCEL_PENDING.value,
            acked_at="2026-07-27T10:03:00",
            trigger="timeout",
            cancel_details={"600000.SH:old": "当前不可撤单"},
        ),
    )
    assert isinstance(response, WorkerBackendResponse)
    assert response.trigger == "timeout"

    with pytest.raises(ExecutionTerminated) as exc_info:
        WorkerBackendManager._handle_response(response)

    assert exc_info.value.cancel_details == {"600000.SH:old": "当前不可撤单"}
    assert exc_info.value.trigger == "timeout"
    assert exc_info.value.mode == ExecutionTerminateMode.CANCEL_PENDING.value


def test_worker_backend_terminated_response_defaults_trigger_to_operator() -> None:
    """缺省 trigger 的历史响应应按人工终止兜底，避免误标成超时。"""
    from axile.server.execution.worker_backend.manager import WorkerBackendManager
    from axile.server.execution.worker_backend.protocol import WorkerBackendResponse

    response = WorkerBackendResponse(
        request_id="req-2",
        kind="terminated",
        channel_type=TradeChannel("gm"),
        reason="manual stop",
        mode=ExecutionTerminateMode.GRACEFUL.value,
    )

    with pytest.raises(ExecutionTerminated) as exc_info:
        WorkerBackendManager._handle_response(response)

    assert exc_info.value.trigger == "operator"


@pytest.mark.parametrize("kind", list(ExecutionKind))
@pytest.mark.parametrize("trigger", ["timeout", "operator"])
def test_timeout_termination_sends_alert(monkeypatch, kind, trigger) -> None:
    """两种执行都只对总超时告警，人工终止不重复通知。"""
    execution_id = f"exec-alert-{kind.value}-{trigger}"
    state = execution_registry.ExecutionTaskState(
        execution_id=execution_id,
        account_id=1,
        execution_kind=kind,
        status=ExecutionTaskStatus.RUNNING,
        created_at="2026-07-27T10:00:00",
        channel=TradeChannel("ctp"),
        algorithm="SINGLE-MAKER",
    )
    execution_registry.set_execution_task_state(execution_id, state)
    sent = AsyncMock()
    monkeypatch.setattr(
        execution_lifecycle,
        "append_terminated_execute_record",
        AsyncMock(return_value=execution_receipt(account_id=1, is_success=0, record_id=888, status="TERMINATED")),
    )
    monkeypatch.setattr(execution_lifecycle, "append_execution_event", AsyncMock())
    monkeypatch.setattr(execution_lifecycle, "send_feishu_error", sent)
    monkeypatch.setattr(
        execution_lifecycle,
        "get_account_snapshot",
        AsyncMock(return_value=from_payload(AccountSnapshot, to_payload(build_account()))),
    )
    monkeypatch.setattr(execution_lifecycle, "now_str", lambda: "2026-07-27T10:03:00")

    try:
        asyncio.run(
            _terminate_task(
                monkeypatch,
                state,
                ExecutionTerminated(
                    reason="执行总超时（180s）" if trigger == "timeout" else "manual stop",
                    mode=ExecutionTerminateMode.CANCEL_PENDING.value,
                    trigger=trigger,
                ),
            )
        )
        assert sent.await_count == (1 if trigger == "timeout" else 0)
        if trigger == "timeout":
            assert "总超时" in str(sent.await_args.args[0])
    finally:
        execution_registry._execution_tasks.pop(execution_id, None)


def test_queued_execution_copies_blocked_output_error(monkeypatch: pytest.MonkeyPatch) -> None:
    """业务失败没有异常，完成态也必须把 output.error / status 写进轮询载荷。"""
    execution_id = "exec-blocked-queued-1"
    state = execution_registry.ExecutionTaskState(
        execution_id=execution_id,
        account_id=1,
        execution_kind=ExecutionKind.REBALANCE,
        status=ExecutionTaskStatus.RUNNING,
        created_at="2026-08-26T20:34:24",
    )
    execution_registry.set_execution_task_state(execution_id, state)
    record = execution_receipt(
        account_id=1,
        is_success=0,
        record_id=6,
        error="5 个品种因交易时段不可执行",
        output_status="BLOCKED",
        outcome="blocked",
        status="FAILED",
    )

    record["outcome_symbols"] = ["ag2612", "m2701"]

    finished = AsyncMock()
    monkeypatch.setattr(execution_lifecycle, "mark_intent_finished", finished)
    monkeypatch.setattr(execution_lifecycle, "sync_account_live", lambda _account_id: None)

    async def runner(_execution_id):
        return record

    try:
        asyncio.run(
            execution_lifecycle._run_execution_task(
                account_id=1, execution_id=execution_id, execution_kind=ExecutionKind.REBALANCE, runner=runner
            )
        )
        current = state
    finally:
        execution_registry._execution_tasks.pop(execution_id, None)

    assert current is not None
    assert current.status == ExecutionTaskStatus.FAILED
    assert current.is_success == 0
    assert current.error == "5 个品种因交易时段不可执行"
    assert current.output_status == "BLOCKED"
    assert current.outcome == "blocked"
    assert current.outcome_symbols == ["ag2612", "m2701"]
    assert current.record_id == 6
    finished.assert_not_awaited()


def test_mark_execution_finished_copies_saved_record_status_and_error() -> None:
    """worker 收尾沿用已保存记录的终态与展示错误。"""
    execution_id = "exec-worker-blocked-1"
    state = execution_registry.ExecutionTaskState(
        execution_id=execution_id,
        account_id=1,
        execution_kind=ExecutionKind.REBALANCE,
        status=ExecutionTaskStatus.RUNNING,
        created_at="2026-08-26T20:34:24",
    )
    execution_registry.set_execution_task_state(execution_id, state)
    record = execution_receipt(
        account_id=1, is_success=0, record_id=8, error="当前不在交易时间", output_status="BLOCKED", status="FAILED"
    )

    try:
        execution_lifecycle._mark_execution_finished(
            execution_id,
            finished_at="2026-08-26T20:34:30",
            record=record,
        )
        blocked = execution_registry.get_execution_task_state(execution_id)
        assert blocked is not None
        assert blocked.status == ExecutionTaskStatus.FAILED
        assert blocked.record_id == record["record_id"]
        assert blocked.error == "当前不在交易时间"
        assert blocked.output_status == "BLOCKED"
    finally:
        execution_registry._execution_tasks.pop(execution_id, None)


@pytest.mark.parametrize("kind", [ExecutionKind.REBALANCE, ExecutionKind.CLEAR_POSITIONS])
def test_worker_failure_persists_once_through_task_lifecycle(native_database, monkeypatch, kind):
    """底层与任务收尾保留各自异常语义，同一失败只提交一次原生记录。"""
    seed_account(native_database)
    monkeypatch.setattr("axile.server.core.db.database_path", lambda: str(native_database))
    execution_id = f"failed-{kind.value}"
    account = from_payload(AccountSnapshot, to_payload(build_account(id=1)))
    failure = RuntimeError("worker exploded")
    worker = SimpleNamespace(
        execute_trade=AsyncMock(side_effect=failure), empty_positions=AsyncMock(side_effect=failure)
    )
    monkeypatch.setattr(rebalance, "get_worker_backend_manager", lambda: worker)
    monkeypatch.setattr(clear_positions, "get_worker_backend_manager", lambda: worker)
    monkeypatch.setattr(clear_positions, "trade_channel_check", AsyncMock())
    monkeypatch.setattr(intents, "promote_intent_to_running", AsyncMock())
    native = AsyncMock(wraps=records.native_operation)
    monkeypatch.setattr(records, "native_operation", native)
    finished = AsyncMock()
    monkeypatch.setattr(execution_lifecycle, "mark_intent_finished", finished)
    monkeypatch.setattr(execution_lifecycle, "sync_account_live", lambda _account_id: None)
    state = execution_registry.ExecutionTaskState(
        execution_id=execution_id,
        account_id=1,
        execution_kind=kind,
        status=ExecutionTaskStatus.QUEUED,
        created_at="2026-10-23T10:00:00",
    )
    execution_registry.set_execution_task_state(execution_id, state)

    async def runner(_execution_id):
        if kind == ExecutionKind.REBALANCE:
            return await rebalance.trade(
                account,
                {"A": 0.1},
                execution_id=execution_id,
                trigger_source="manual",
            )
        return await clear_positions._run_clear_positions(account, execution_id=execution_id)

    try:
        asyncio.run(
            execution_lifecycle._run_execution_task(
                account_id=1, execution_id=execution_id, execution_kind=kind, runner=runner
            )
        )
        assert native.await_count == 1
        name, request = native.await_args.args
        assert name == "persist_execution_state"
        assert request["raw_result"]["technical_detail"] == "worker exploded"
        assert "RuntimeError: worker exploded" in request["raw_result"]["traceback"]
        if kind == ExecutionKind.REBALANCE:
            assert request["raw_input"]["curr_target"] == {"A": 0.1}
        else:
            assert request["raw_input"] is None
        expected_error = (
            "调仓执行失败，具体原因未确认" if kind == ExecutionKind.REBALANCE else "清仓执行失败，具体原因未确认"
        )
        assert state.status == ExecutionTaskStatus.FAILED
        assert state.error == expected_error
        finished.assert_not_awaited()
    finally:
        execution_registry._execution_tasks.pop(execution_id, None)


@pytest.mark.parametrize("kind", [ExecutionKind.REBALANCE, ExecutionKind.CLEAR_POSITIONS])
@pytest.mark.parametrize("phase", ["promotion", "termination"])
def test_direct_worker_entry_preserves_promotion_and_termination_boundaries(monkeypatch, kind, phase):
    """认领失败不能派发，worker 已确认的终止不能被入口记成失败或二次归档。"""
    module = rebalance if kind == ExecutionKind.REBALANCE else clear_positions
    account = from_payload(AccountSnapshot, to_payload(build_account()))
    error = (
        RuntimeError("intent no longer runnable")
        if phase == "promotion"
        else ExecutionTerminated(reason="operator", mode="cancel_pending", cancel_failed_order_ids=["pending"])
    )
    promote = AsyncMock(side_effect=error if phase == "promotion" else None)
    dispatch = AsyncMock(side_effect=error)
    failed = AsyncMock()
    archived = AsyncMock()
    events = AsyncMock()
    monkeypatch.setattr(intents, "promote_intent_to_running", promote)
    monkeypatch.setattr(module, "load_notification_snapshot", AsyncMock(return_value=None))
    monkeypatch.setattr(rebalance, "_load_last_target_snapshot", AsyncMock(return_value={}))
    monkeypatch.setattr(clear_positions, "trade_channel_check", AsyncMock())
    monkeypatch.setattr(clear_positions, "append_execution_event", events)
    monkeypatch.setattr(
        module, "get_worker_backend_manager", lambda: SimpleNamespace(execute_trade=dispatch, empty_positions=dispatch)
    )
    monkeypatch.setattr(module, "append_error_execute_record", failed)
    monkeypatch.setattr(module, "append_execute_record_from_output", archived)

    with pytest.raises(type(error)) as raised:
        asyncio.run(
            rebalance.trade(account, {"A": 0.1}, execution_id="boundary")
            if kind == ExecutionKind.REBALANCE
            else clear_positions._run_clear_positions(account, execution_id="boundary")
        )
    assert raised.value is error
    promote.assert_awaited_once_with(
        "boundary", account.id, **({"algorithm": "SINGLE-MAKER"} if kind == ExecutionKind.REBALANCE else {})
    )
    assert dispatch.await_count == (0 if phase == "promotion" else 1)
    failed.assert_not_awaited()
    archived.assert_not_awaited()
    events.assert_not_awaited()

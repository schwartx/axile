"""执行意图准入冲突表与 CAS。"""

from __future__ import annotations

import asyncio
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager
from datetime import datetime
from types import SimpleNamespace

import pytest
from sqlalchemy.exc import IntegrityError
from sqlalchemy.ext.asyncio import AsyncSession, async_sessionmaker, create_async_engine
from sqlmodel import SQLModel

from axile.channels.gm_sessions import SHANGHAI, GMSessionSettings, check_gm_operation, gm_session_context
from axile.common.trade_channel import TradeChannel
from axile.domain.execution import ExecutionKind, ExecutionTaskStatus, ExecutionTerminateMode
from axile.server.db.models import Account
from axile.server.execution import intents as intents_module
from axile.server.execution import registry as execution_registry
from axile.server.execution.intents import (
    IntentSnapshot,
    SubmitResult,
    cas_intent_status,
    get_intent,
    submit_intent,
)
from axile.server.execution.live import live_hub
from axile.server.execution.registry import (
    AccountExecutionAlreadyRunningError,
    clear_queued_execution,
    clear_running_execution,
    get_execution_task_state,
    get_queued_execution_id,
    try_register_running_execution,
)


def _account(*, account_id: int = 1) -> Account:
    return Account(
        id=account_id,
        name="intent-test",
        market="期货",
        trade_channel=TradeChannel.CTP,
        account_control_preset="default",
        account_config={"api_key": "k", "secret_key": "s", "is_testnet": True},
        is_started=True,
        cron_expr="*/15 * * * *",
        remark=None,
        brokerage="ctp",
        weight_precision=0.001,
        long_leverage=1.0,
        short_leverage=1.0,
        algorithm={"method": "SINGLE-MAKER"},
        empty_positions_algorithm=None,
        trade_rules={},
        forbidden_symbols=[],
        risk_symbols=[],
        feishu_key=None,
        write_empty_record=0,
    )


@asynccontextmanager
async def _intent_db(monkeypatch: pytest.MonkeyPatch) -> AsyncIterator[async_sessionmaker[AsyncSession]]:
    engine = create_async_engine("sqlite+aiosqlite:///:memory:")
    try:
        async with engine.begin() as conn:
            await conn.run_sync(SQLModel.metadata.create_all)
        factory = async_sessionmaker(engine, expire_on_commit=False)
        monkeypatch.setattr(intents_module, "SessionLocal", factory)
        monkeypatch.setattr(intents_module, "_wake", lambda _account_id: None)
        async with factory() as session:
            session.add(_account())
            await session.commit()
        yield factory
    finally:
        await engine.dispose()
        clear_queued_execution(1, get_queued_execution_id(1) or "")
        clear_running_execution(1, "x")


def test_submit_intent_creates_queued_rebalance(monkeypatch: pytest.MonkeyPatch) -> None:
    async def _run() -> tuple[SubmitResult, str | None]:
        async with _intent_db(monkeypatch):
            result = await submit_intent(1, ExecutionKind.REBALANCE, "manual")
            return result, get_queued_execution_id(1)

    result, queued_id = asyncio.run(_run())
    assert result.outcome == "created"
    assert result.execution_id
    assert queued_id == result.execution_id


@pytest.mark.parametrize("cross_boundary", [False, True])
@pytest.mark.parametrize("trigger_source", ["scheduler", "manual"])
def test_gm_intent_keeps_original_phase_and_settings(monkeypatch, cross_boundary, trigger_source):
    planned = datetime(2026, 9, 1, 9, 19, tzinfo=SHANGHAI)
    settings = GMSessionSettings(
        opening_cancelable={"enabled": True, "time": "09:15"},
        opening_locked={"enabled": True, "time": "09:20"},
    )
    context = gm_session_context(settings.model_dump(), planned)
    now = planned.replace(minute=20) if cross_boundary else planned
    monkeypatch.setattr("axile.executor.algorithms.utils.clock.clock_now", lambda **_: now)

    async def run():
        async with _intent_db(monkeypatch) as factory:
            async with factory() as session:
                account = await session.get(Account, 1)
                account.sqlmodel_update({"trade_channel": TradeChannel.GM, "gm_sessions": settings})
                await session.commit()
            if cross_boundary:
                with pytest.raises(ValueError, match="所属交易阶段已结束"):
                    await submit_intent(1, ExecutionKind.REBALANCE, trigger_source, payload={"gm_session": context})
                assert get_queued_execution_id(1) is None
                return
            result = await submit_intent(1, ExecutionKind.REBALANCE, trigger_source, payload={"gm_session": context})
            async with factory() as session:
                account = await session.get(Account, 1)
                account.sqlmodel_update({"gm_sessions": GMSessionSettings()})
                await session.commit()
            saved = await get_intent(result.execution_id)
            assert saved.payload["gm_session"] == context
            assert saved.payload["gm_session"]["sessions"]["opening_cancelable"]["enabled"] is True

    asyncio.run(run())


@pytest.mark.parametrize("enabled", [False, True])
def test_manual_gm_intent_freezes_only_enabled_auction_before_coalescing(monkeypatch, enabled):
    now = datetime(2026, 9, 1, 9, 19, tzinfo=SHANGHAI)
    sessions = GMSessionSettings(opening_cancelable={"enabled": enabled, "time": "09:15"})
    monkeypatch.setattr("axile.executor.algorithms.utils.clock.clock_now", lambda **_: now)

    async def run():
        nonlocal now
        async with _intent_db(monkeypatch) as factory:
            async with factory() as session:
                account = await session.get(Account, 1)
                account.sqlmodel_update({"trade_channel": TradeChannel.GM, "gm_sessions": sessions})
                await session.commit()
            first = await submit_intent(1, ExecutionKind.REBALANCE, "manual")
            intent = await get_intent(first.execution_id)
            context = intent.payload.get("gm_session")
            if not enabled:
                assert context is None
                with pytest.raises(ValueError, match="不允许本次下单"):
                    check_gm_operation(now, context=context)
                return
            assert context == gm_session_context(sessions.model_dump(), now)
            now = now.replace(minute=20)
            second = await submit_intent(1, ExecutionKind.REBALANCE, "manual")
            assert second.outcome == "coalesced"
            assert second.execution_id == first.execution_id
            intent = await get_intent(first.execution_id)
            assert intent.payload["gm_session"] == context
            with pytest.raises(ValueError, match="所属交易阶段已结束"):
                check_gm_operation(now, context=intent.payload["gm_session"])

    asyncio.run(run())


def test_submit_intent_coalesces_queued_rebalance(monkeypatch: pytest.MonkeyPatch) -> None:
    async def _run() -> tuple[SubmitResult, SubmitResult]:
        async with _intent_db(monkeypatch):
            first = await submit_intent(1, ExecutionKind.REBALANCE, "manual")
            second = await submit_intent(1, ExecutionKind.REBALANCE, "scheduler")
            return first, second

    first, second = asyncio.run(_run())
    assert first.outcome == "created"
    assert second.outcome == "coalesced"
    assert second.execution_id == first.execution_id


def test_submit_intent_recovers_from_concurrent_initial_insert(monkeypatch: pytest.MonkeyPatch) -> None:
    original_insert = intents_module._insert_intent
    first_call = True

    async def competing_insert(
        *,
        account: Account,
        kind: ExecutionKind,
        trigger_source: str,
        payload: dict[str, object],
    ) -> IntentSnapshot:
        nonlocal first_call
        if first_call:
            first_call = False
            await original_insert(
                account=account,
                kind=kind,
                trigger_source=trigger_source,
                payload=payload,
            )
            raise IntegrityError("concurrent queued intent", {}, RuntimeError("unique constraint"))
        return await original_insert(
            account=account,
            kind=kind,
            trigger_source=trigger_source,
            payload=payload,
        )

    async def _run() -> SubmitResult:
        async with _intent_db(monkeypatch):
            monkeypatch.setattr(intents_module, "_insert_intent", competing_insert)
            return await submit_intent(1, ExecutionKind.REBALANCE, "manual")

    result = asyncio.run(_run())
    assert result.outcome == "coalesced"
    assert result.execution_id is not None


def test_cas_intent_status_rejects_stale_expected_status(monkeypatch: pytest.MonkeyPatch) -> None:
    async def _run() -> tuple[bool, bool, ExecutionTaskStatus | None]:
        async with _intent_db(monkeypatch):
            submitted = await submit_intent(1, ExecutionKind.REBALANCE, "manual")
            assert submitted.execution_id is not None
            terminated = await cas_intent_status(
                submitted.execution_id,
                ExecutionTaskStatus.QUEUED,
                ExecutionTaskStatus.TERMINATED,
            )
            stale_promotion = await cas_intent_status(
                submitted.execution_id,
                ExecutionTaskStatus.QUEUED,
                ExecutionTaskStatus.RUNNING,
            )
            intent = await get_intent(submitted.execution_id)
            return terminated, stale_promotion, None if intent is None else intent.status

    terminated, stale_promotion, status = asyncio.run(_run())
    assert terminated is True
    assert stale_promotion is False
    assert status == ExecutionTaskStatus.TERMINATED


def test_submit_intent_clear_replaces_queued_rebalance(monkeypatch: pytest.MonkeyPatch) -> None:
    async def fake_finalize(*_a: object, **_k: object) -> None:
        return None

    monkeypatch.setattr(
        "axile.server.execution.registry._finalize_terminated_queued_execution",
        fake_finalize,
    )

    async def _run() -> tuple[str, SubmitResult, str | None]:
        async with _intent_db(monkeypatch):
            first = await submit_intent(1, ExecutionKind.REBALANCE, "manual")
            assert first.execution_id is not None
            replaced = await submit_intent(1, ExecutionKind.CLEAR_POSITIONS, "empty_positions")
            return first.execution_id, replaced, get_queued_execution_id(1)

    old_id, replaced, queued_id = asyncio.run(_run())
    assert replaced.outcome == "created"
    assert replaced.execution_id != old_id
    assert queued_id == replaced.execution_id


def test_submit_intent_clear_conflicts_when_running(monkeypatch: pytest.MonkeyPatch) -> None:
    try:
        try_register_running_execution(1, "exec-running")

        async def _run() -> None:
            async with _intent_db(monkeypatch):
                await submit_intent(1, ExecutionKind.CLEAR_POSITIONS, "empty_positions")

        with pytest.raises(AccountExecutionAlreadyRunningError):
            asyncio.run(_run())
    finally:
        clear_running_execution(1, "exec-running")


def test_submit_intent_rebalance_queues_behind_running(monkeypatch: pytest.MonkeyPatch) -> None:
    wakes: list[int] = []
    original_insert = intents_module._insert_intent

    async def insert_after_previous_exit(**kwargs):
        clear_running_execution(1, "exec-running")
        return await original_insert(**kwargs)

    try:
        try_register_running_execution(1, "exec-running")

        async def _run() -> tuple[SubmitResult, str | None]:
            async with _intent_db(monkeypatch):
                monkeypatch.setattr(intents_module, "_insert_intent", insert_after_previous_exit)
                monkeypatch.setattr(intents_module, "_wake", wakes.append)
                result = await submit_intent(1, ExecutionKind.REBALANCE, "manual")
                return result, get_queued_execution_id(1)

        result, queued_id = asyncio.run(_run())
        assert result.outcome == "created"
        assert queued_id == result.execution_id
        assert wakes == [1]
    finally:
        clear_running_execution(1, "exec-running")
        queued_id = get_queued_execution_id(1)
        if queued_id is not None:
            clear_queued_execution(1, queued_id)


def test_cron_busy_returns_skipped(monkeypatch: pytest.MonkeyPatch) -> None:
    try:
        try_register_running_execution(1, "exec-running")
        from axile.server.execution.registry import set_queued_execution

        set_queued_execution(1, "exec-queued")

        async def _run() -> SubmitResult:
            async with _intent_db(monkeypatch):
                return await submit_intent(
                    1,
                    ExecutionKind.REBALANCE,
                    "scheduler",
                    on_conflict="skip",
                )

        result = asyncio.run(_run())
        assert result.outcome == "skipped_busy"
        assert result.execution_id is None
    finally:
        clear_running_execution(1, "exec-running")
        clear_queued_execution(1, "exec-queued")


def test_submit_intent_clear_conflicts_when_queued_rebalance_promoted(monkeypatch: pytest.MonkeyPatch) -> None:
    original_cas = intents_module.cas_intent_status

    async def promote_then_fail(
        execution_id: str,
        expected: ExecutionTaskStatus,
        target: ExecutionTaskStatus,
        **fields: object,
    ) -> bool:
        if target == ExecutionTaskStatus.TERMINATED:
            await original_cas(execution_id, ExecutionTaskStatus.QUEUED, ExecutionTaskStatus.RUNNING)
            return False
        return await original_cas(execution_id, expected, target, **fields)

    async def _run() -> tuple[ExecutionKind | None, ExecutionKind | None]:
        async with _intent_db(monkeypatch):
            first = await submit_intent(1, ExecutionKind.REBALANCE, "manual")
            assert first.execution_id is not None
            monkeypatch.setattr(intents_module, "cas_intent_status", promote_then_fail)
            with pytest.raises(AccountExecutionAlreadyRunningError):
                await submit_intent(1, ExecutionKind.CLEAR_POSITIONS, "empty_positions")
            running, queued = await intents_module.load_active_intents(1)
            return (
                None if running is None else running.kind,
                None if queued is None else queued.kind,
            )

    running_kind, queued_kind = asyncio.run(_run())
    assert running_kind == ExecutionKind.REBALANCE
    assert queued_kind is None


def test_sync_live_clears_hub_when_slots_empty() -> None:
    live_hub.publish_slots(
        account_id=91,
        execution_id="exec-stale-queued",
        kind="rebalance",
        status="queued",
        phase="queued",
        pending_execution_id=None,
        pending_kind=None,
    )
    assert live_hub.progress_for(91) is not None
    intents_module.sync_account_live(91)
    assert live_hub.progress_for(91) is None


def test_dashboard_ignores_terminal_progress_frames() -> None:
    from axile.domain.execution import ExecutionEventType

    live_hub.publish(
        execution_id="exec-done-92",
        account_id=92,
        event_type=ExecutionEventType.EXECUTION_COMPLETED,
        kind="rebalance",
    )
    progress = live_hub.progress_for(92)
    assert progress is not None
    assert progress["status"] == "done"
    live_hub.clear_live_account(92)
    assert live_hub.progress_for(92) is None


def test_promote_missing_intent_raises(monkeypatch: pytest.MonkeyPatch) -> None:
    async def _run() -> None:
        async with _intent_db(monkeypatch):
            with pytest.raises(intents_module.IntentNotRunnable, match="不存在"):
                await intents_module.promote_intent_to_running("missing-exec", 1)

    asyncio.run(_run())


def test_terminate_queued_intent_without_memory_returns_state(monkeypatch: pytest.MonkeyPatch) -> None:
    """DB 有 QUEUED 票、内存被拆掉时，终止应落库成功并返回状态，而不是 409。"""

    async def fake_append_execution_event(**_kwargs: object) -> bool:
        return True

    async def fake_append_terminated_execute_record(**_kwargs: object) -> SimpleNamespace:
        return SimpleNamespace(id=1, is_success=0)

    monkeypatch.setattr(execution_registry, "append_execution_event", fake_append_execution_event)
    monkeypatch.setattr(
        execution_registry,
        "append_terminated_execute_record",
        fake_append_terminated_execute_record,
    )

    async def _run() -> tuple[ExecutionTaskStatus | None, ExecutionTaskStatus | None]:
        async with _intent_db(monkeypatch):
            submitted = await submit_intent(1, ExecutionKind.REBALANCE, "manual")
            assert submitted.execution_id is not None
            execution_id = submitted.execution_id
            clear_queued_execution(1, execution_id)
            execution_registry._clear_execution_task_state(execution_id)
            assert get_execution_task_state(execution_id) is None
            try:
                state = await execution_registry.terminate_running_account_execution(
                    1,
                    reason="manual stop",
                    mode=ExecutionTerminateMode.GRACEFUL,
                )
                intent = await get_intent(execution_id)
                return (
                    None if state is None else state.status,
                    None if intent is None else intent.status,
                )
            finally:
                execution_registry.clear_running_execution(1, execution_id)
                execution_registry._clear_execution_task_state(execution_id)

    memory_status, db_status = asyncio.run(_run())
    assert memory_status == ExecutionTaskStatus.TERMINATED
    assert db_status == ExecutionTaskStatus.TERMINATED


def test_terminate_terminating_intent_without_memory_sets_cancel_event(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """落库已是 TERMINATING、内存缺失时，补水合并点亮 cancel_event。"""

    async def fake_append_execution_event(**_kwargs: object) -> bool:
        return True

    monkeypatch.setattr(execution_registry, "append_execution_event", fake_append_execution_event)

    async def _run() -> bool:
        async with _intent_db(monkeypatch):
            submitted = await submit_intent(1, ExecutionKind.REBALANCE, "manual")
            assert submitted.execution_id is not None
            execution_id = submitted.execution_id
            assert await cas_intent_status(
                execution_id,
                ExecutionTaskStatus.QUEUED,
                ExecutionTaskStatus.RUNNING,
            )
            assert await intents_module.persist_intent_termination(
                execution_id,
                expected=ExecutionTaskStatus.RUNNING,
                target=ExecutionTaskStatus.TERMINATING,
                reason="stop",
                mode=ExecutionTerminateMode.GRACEFUL,
            )
            clear_queued_execution(1, execution_id)
            execution_registry._clear_execution_task_state(execution_id)
            try:
                state = await execution_registry.terminate_running_account_execution(
                    1,
                    reason="stop",
                    mode=ExecutionTerminateMode.GRACEFUL,
                )
                return bool(
                    state is not None
                    and state.status == ExecutionTaskStatus.TERMINATING
                    and state.cancel_event is not None
                    and state.cancel_event.is_set()
                )
            finally:
                execution_registry.clear_running_execution(1, execution_id)
                execution_registry._clear_execution_task_state(execution_id)

    assert asyncio.run(_run()) is True


@pytest.mark.parametrize("failure", ["response-timeout", "response-eof", "process-interrupted"])
def test_gm_reconciliation_blocks_queue_across_startup_until_confirmed(monkeypatch, failure):
    from axile.domain.execution import ExecutionEventStatus, ExecutionEventType, ExecutionReasonFamily
    from axile.executor.constants.order_status import OrderStatus
    from axile.server.db.models.execution import ExecutionEvent, ExecutionReconciliationRequest
    from axile.server.db.models.execution_intent import ExecutionIntent
    from axile.server.execution import backend, dispatcher, lifecycle, notification_outbox
    from axile.server.execution.worker_backend.manager import WorkerBackendIpcError, WorkerBackendTimeoutError

    async def run():
        async with _intent_db(monkeypatch) as factory:
            monkeypatch.setattr(dispatcher, "SessionLocal", factory)
            monkeypatch.setattr(notification_outbox, "wake_notifications", lambda _account_id: None)
            started: list[str] = []
            woken: list[int] = []

            async def claim(queued):
                started.append(queued.execution_id)
                assert await cas_intent_status(
                    queued.execution_id, ExecutionTaskStatus.QUEUED, ExecutionTaskStatus.SKIPPED
                )

            monkeypatch.setattr(dispatcher, "_run_claimed_intent", claim)
            monkeypatch.setattr(dispatcher, "wake_account_dispatcher", woken.append)
            monkeypatch.setattr(intents_module, "_wake", woken.append)
            async with factory() as session:
                session.add_all(
                    [
                        ExecutionIntent(
                            execution_id="gm-old",
                            account_id=1,
                            kind=ExecutionKind.REBALANCE,
                            trigger_source="manual",
                            status=ExecutionTaskStatus.RUNNING,
                            channel=TradeChannel.GM,
                        ),
                        ExecutionIntent(
                            execution_id="gm-next",
                            account_id=1,
                            kind=ExecutionKind.REBALANCE,
                            trigger_source="manual",
                            status=ExecutionTaskStatus.QUEUED,
                            channel=TradeChannel.GM,
                        ),
                    ]
                )
                await session.commit()

            if failure != "process-interrupted":
                intent = await get_intent("gm-old")
                assert intent is not None
                intents_module.ensure_memory_from_intent(intent)
                if failure == "response-timeout":
                    error = WorkerBackendTimeoutError("模拟 worker 超时")
                else:
                    error = WorkerBackendIpcError("模拟 worker 回包前断管")
                error.command = "execute_trade"
                error.request_id = "ipc-test"
                error.worker_stage = "WRITING_AUDIT"
                records: list[str] = []

                async def timeout(**_kwargs):
                    raise error

                async def persist(*, execution_id, account_id, raw_input, msg, raw_result):
                    pending = await get_intent(execution_id)
                    assert pending is not None and intents_module.requires_reconciliation(pending)
                    assert msg == intents_module.RECONCILIATION_REQUIRED_REASON
                    assert raw_result["status"] == raw_result["task_status"] == "RECONCILIATION_REQUIRED"
                    assert raw_result["request_id"] == "ipc-test"
                    assert raw_result["worker_stage"] == "WRITING_AUDIT"
                    records.append(execution_id)

                monkeypatch.setattr(
                    backend, "get_worker_backend_manager", lambda: SimpleNamespace(execute_trade=timeout)
                )
                monkeypatch.setattr(backend, "append_error_execute_record", persist)

                async def runner(execution_id):
                    request = SimpleNamespace(
                        account=SimpleNamespace(id=1, trade_channel=TradeChannel.GM),
                        execution_id=execution_id,
                        standard_input=None,
                        standard_input_dict={},
                        audit_input={},
                        trigger_source="manual",
                        cleanup=False,
                        notification_snapshot=None,
                    )
                    return await backend._run_rebalance_via_worker_process(request)

                await lifecycle._run_execution_task(
                    account_id=1, execution_id="gm-old", execution_kind=ExecutionKind.REBALANCE, runner=runner
                )
                assert records == ["gm-old"]

            await dispatcher.recover_intents_on_startup()
            await dispatcher._dispatch_account(1)
            pending, queued = await intents_module.load_active_intents(1)
            assert pending is not None and intents_module.requires_reconciliation(pending)
            assert queued is not None and queued.execution_id == "gm-next"
            assert started == []
            assert woken == [1]  # 启动恢复只唤醒一次，待核对队列不自旋。
            evidence = ExecutionReconciliationRequest.model_validate(
                {
                    "operator": "operator-a",
                    "note": "柜台委托已核对",
                    "all_orders_reconciled": True,
                    "orders": [
                        {
                            "broker_order_id": "broker-1",
                            "terminal_status": "filled",
                            "execution_link_evidence": "执行日志和柜台回报中的 cl_ord_id 一致",
                        }
                    ],
                }
            )

            def order_event(order_id, *, terminal, execution_id="gm-old"):
                return ExecutionEvent(
                    execution_id=execution_id,
                    account_id=1,
                    channel=TradeChannel.GM,
                    algorithm="test",
                    event_uid=f"{execution_id}:{order_id}:{terminal}",
                    event_type=ExecutionEventType.ORDER_TERMINAL if terminal else ExecutionEventType.ORDER_SUBMITTED,
                    status=ExecutionEventStatus.SUCCESS if terminal else ExecutionEventStatus.INFO,
                    reason_family=ExecutionReasonFamily.EXCHANGE
                    if terminal
                    else ExecutionReasonFamily.EXECUTION_STRATEGY,
                    reason_code="COMMON.ORDER_TERMINAL" if terminal else "COMMON.ORDER_SUBMITTED",
                    order_id=order_id,
                    details={"order": {"terminal_status": OrderStatus.FILLED}} if terminal else {},
                )

            async with factory() as session:
                session.add(order_event("broker-1", terminal=False))
                session.add(order_event("broker-other", terminal=True, execution_id="other-execution"))
                await session.commit()

            assert not await intents_module.confirm_execution_reconciliation(1, "gm-old", evidence)
            unrelated = evidence.model_copy(
                update={
                    "orders": [
                        evidence.orders[0].model_copy(update={"broker_order_id": "broker-other"}),
                    ]
                }
            )
            assert not await intents_module.confirm_execution_reconciliation(1, "gm-old", unrelated)
            async with factory() as session:
                session.add(order_event("broker-1", terminal=True))
                session.add(order_event("broker-2", terminal=False))
                session.add(order_event("broker-2", terminal=True))
                await session.commit()
            assert not await intents_module.confirm_execution_reconciliation(1, "gm-old", evidence)
            evidence = evidence.model_copy(
                update={
                    "orders": [
                        evidence.orders[0],
                        evidence.orders[0].model_copy(update={"broker_order_id": "broker-2"}),
                    ]
                }
            )
            mismatch = evidence.model_copy(
                update={
                    "orders": [
                        evidence.orders[0],
                        evidence.orders[1].model_copy(update={"terminal_status": "cancelled"}),
                    ]
                }
            )
            assert not await intents_module.confirm_execution_reconciliation(1, "gm-old", mismatch)
            assert not await intents_module.confirm_execution_reconciliation(2, "gm-old", evidence)
            assert woken == [1]
            assert await intents_module.confirm_execution_reconciliation(1, "gm-old", evidence)
            assert not await intents_module.confirm_execution_reconciliation(1, "gm-old", evidence)
            assert woken == [1, 1]
            old = await get_intent("gm-old")
            assert old is not None and old.status == ExecutionTaskStatus.RECONCILED
            saved = old.payload["reconciliation"]
            assert saved["confirmed_at"]
            assert saved["operator"] == "operator-a"
            assert saved["orders"] == evidence.model_dump()["orders"]
            assert saved["verified_terminal_event_uids"] == {
                "broker-1": "gm-old:broker-1:True",
                "broker-2": "gm-old:broker-2:True",
            }
            await dispatcher._dispatch_account(1)
            assert started == ["gm-next"]

    asyncio.run(run())

"""执行生命周期重构后的回归测试。"""

from __future__ import annotations

import asyncio
from unittest.mock import AsyncMock

import pytest

from axile.domain.execution import (
    ExecutionKind,
    ExecutionTaskStatus,
)
from axile.executor.models.unified_account_assets import UnifiedAccountAssets
from axile.executor.termination import ExecutionTerminated
from axile.server.business_facts.assets import latest_asset_snapshot, save_manual_asset_snapshot
from axile.server.execution import intents
from axile.server.execution import lifecycle as execution_lifecycle
from axile.server.execution import registry as execution_registry
from axile.server.execution.input_persistence import persist_pre_execute_input_sync
from axile.server.execution.worker_backend.manager import WorkerBackendManager
from axile.server.native_store import native_operation
from tests.support._execution_test_support import create_account


@pytest.fixture(autouse=True)
def account(native_database, monkeypatch):
    monkeypatch.setattr("axile.server.core.db.database_path", lambda: str(native_database))
    monkeypatch.setattr(intents, "_wake", lambda _: None)
    create_account(native_database, portfolio_id=None)


@pytest.mark.anyio
async def test_coalesces_rebalances_while_execution_is_running():
    first = await execution_lifecycle.enqueue_execute_trade(1)
    await intents.promote_intent_to_running(first.execution_id, 1)
    second = await execution_lifecycle.enqueue_execute_trade(1)
    try:
        duplicate = await execution_lifecycle.enqueue_execute_trade(1)
        assert second.outcome == "created" and duplicate.outcome == "coalesced"
        assert first.execution_id != second.execution_id == duplicate.execution_id
        assert (await intents.get_intent(first.execution_id)).status == ExecutionTaskStatus.RUNNING
        assert (await intents.get_intent(second.execution_id)).status == ExecutionTaskStatus.QUEUED
    finally:
        execution_registry.clear_running_execution(1, first.execution_id)
        execution_registry.clear_queued_execution(1, second.execution_id)
        for key in (first.execution_id, second.execution_id):
            execution_registry._execution_tasks.pop(key, None)


def test_run_execution_task_missing_memory_skips_terminal_intent():
    """重启后重复派发旧任务不能再执行一次交易。"""

    key = asyncio.run(intents.submit_intent(1, ExecutionKind.REBALANCE, "manual")).execution_id
    assert asyncio.run(intents.cas_intent_status(key, ExecutionTaskStatus.QUEUED, ExecutionTaskStatus.TERMINATED))
    execution_registry.clear_queued_execution(1, key)
    execution_registry._execution_tasks.pop(key, None)
    runner = AsyncMock()
    asyncio.run(
        execution_lifecycle._run_execution_task(
            account_id=1, execution_id=key, execution_kind=ExecutionKind.REBALANCE, runner=runner
        )
    )
    runner.assert_not_awaited()


async def _terminate_after_planning(execution_id):
    await intents.promote_intent_to_running(execution_id, 1)
    before = {"source": "real", "total_asset": 1000, "positions": [{"symbol": "ag2612", "volume": 2}]}
    persist_pre_execute_input_sync(account_id=1, execution_id=execution_id, payload={}, before_account_assets=before)
    raise ExecutionTerminated(reason="停止", mode="cancel_pending")


@pytest.mark.anyio
async def test_terminated_ctp_refreshes_account_without_promoting_planning_positions(monkeypatch):
    await save_manual_asset_snapshot(1, {"total_asset": 1010, "positions": [{"symbol": "ag2612", "volume": 3}]})
    key = (await execution_lifecycle.enqueue_execute_trade(1)).execution_id
    assert key is not None
    flat = UnifiedAccountAssets(available_cash=980, total_asset=980, market_value=0)
    monkeypatch.setattr(WorkerBackendManager, "get_account_assets", AsyncMock(return_value=flat))

    await execution_lifecycle._run_execution_task(
        account_id=1, execution_id=key, execution_kind=ExecutionKind.REBALANCE, runner=_terminate_after_planning
    )

    latest = await latest_asset_snapshot(1)
    detail = await native_operation("execution_read", {"op": "detail", "account_id": 1, "execution_id": key})
    intent = await intents.get_intent(key)
    assert intent is not None and intent.status == ExecutionTaskStatus.TERMINATED
    assert latest is not None
    assert latest["assets"]["positions"] == [] and latest["assets"]["total_asset"] == 980
    assert latest["execution_id"] is None and detail["result"].get("account_assets") is None

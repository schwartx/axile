"""执行生命周期重构后的回归测试。"""

from __future__ import annotations

import asyncio
from unittest.mock import AsyncMock

import pytest

from axile.domain.execution import (
    ExecutionKind,
    ExecutionTaskStatus,
)
from axile.server.execution import intents
from axile.server.execution import lifecycle as execution_lifecycle
from axile.server.execution import registry as execution_registry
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

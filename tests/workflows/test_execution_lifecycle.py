"""执行生命周期重构后的回归测试。"""

from __future__ import annotations

from unittest.mock import AsyncMock

import pytest

from axile.domain.execution import (
    ExecutionKind,
    ExecutionTaskStatus,
)
from axile.server.account_runtime.execution import run_queued_execution
from axile.server.execution import intents
from tests.support._execution_test_support import create_account


@pytest.fixture(autouse=True)
def account(native_database, monkeypatch):
    monkeypatch.setattr("axile.server.core.db.database_path", lambda: str(native_database))
    monkeypatch.setattr(intents, "_wake", lambda _: None)
    create_account(native_database, portfolio_id=None)


@pytest.mark.anyio
async def test_coalesces_rebalances_while_execution_is_running():
    first = await intents.submit_intent(1, ExecutionKind.REBALANCE, "manual")
    await intents.promote_intent_to_running(first.execution_id, 1)
    second = await intents.submit_intent(1, ExecutionKind.REBALANCE, "manual")
    duplicate = await intents.submit_intent(1, ExecutionKind.REBALANCE, "manual")
    assert second.outcome == "created" and duplicate.outcome == "coalesced"
    assert first.execution_id != second.execution_id == duplicate.execution_id
    assert (await intents.get_intent(first.execution_id)).status == ExecutionTaskStatus.RUNNING
    assert (await intents.get_intent(second.execution_id)).status == ExecutionTaskStatus.QUEUED


@pytest.mark.anyio
async def test_run_execution_task_skips_terminal_intent(monkeypatch):
    """重启后重复派发旧任务不能再执行一次交易。"""
    from axile.server.execution import rebalance

    key = (await intents.submit_intent(1, ExecutionKind.REBALANCE, "manual")).execution_id
    queued = await intents.get_intent(key)
    assert await intents.cas_intent_status(key, ExecutionTaskStatus.QUEUED, ExecutionTaskStatus.TERMINATED)
    runner = AsyncMock()
    monkeypatch.setattr(rebalance, "_run_account_rebalance", runner)
    await run_queued_execution(queued, AsyncMock())
    runner.assert_not_awaited()

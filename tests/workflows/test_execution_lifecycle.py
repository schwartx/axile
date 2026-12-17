"""账户进程直接受理命令的幂等与互斥。"""

import asyncio
from types import SimpleNamespace
from typing import cast
from unittest.mock import AsyncMock, Mock

import pytest
from fastapi import HTTPException

from axile.common.config import settings
from axile.executor.abstract_executor.base import AbstractExecutor
from axile.executor.connection_state import ConnectionObservation
from axile.executor.termination import TERMINATION_TRIGGER_TIMEOUT, ExecutionTerminated
from axile.server import account_orders, orders_live
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime import execution, watch
from axile.server.account_runtime.runtime import AccountRuntime
from axile.server.api.routes.portfolio import refresh_portfolio_target_snapshot
from axile.server.connection_runtime import Latest, accounts
from axile.server.connection_state import begin_connection_instance
from axile.server.core import db
from axile.server.db.models import now_str
from axile.server.db.models.account_order import OrderCancelRequest
from axile.server.execution import notification_outbox, receipts, records, runtime_locks
from axile.server.native_store import native_operation
from axile.server.repositories import get_account_snapshot
from tests.support._business_facts_test_support import rows, sql
from tests.support._execution_test_support import create_account, scheduled_account
from tests.trading.test_base_executor_symbol_dispatch import _TestExecutor


@pytest.fixture
async def runtime(native_database, monkeypatch):
    monkeypatch.setattr("axile.server.core.db.database_path", lambda: str(native_database))
    create_account(native_database, portfolio_id=None)
    account = await get_account_snapshot(1)
    monkeypatch.setattr(execution, "_run", AsyncMock())
    binding = begin_connection_instance(account)
    assert binding is not None
    runtime = AccountRuntime(account, binding)
    executor = _TestExecutor()
    executor.ledger.error = None
    runtime.executor = cast(AbstractExecutor, executor)
    runtime.reconciled = True
    return runtime


def _command(key):
    return pb.ExecuteRequest(execution_id=key, trigger_source="manual")


async def _bind_second_account_during_busy_check(account_id):
    assert account_id == 1
    sql(db.database_path(), "INSERT INTO portfolioaccount(account_id,portfolio_id,created_at_us) VALUES(2,1,1)")
    return False


@pytest.mark.anyio
async def test_target_refresh_rejects_changed_account_binding(native_database, monkeypatch):
    """等待刷新期间组合换绑，不能将第二个账户算出的持仓目标记在第一个账户名下。"""
    monkeypatch.setattr(db, "database_path", lambda: str(native_database))
    scheduled_account(native_database)
    account = await native_operation("account_get", {"account_id": 1})
    account.update(id=2, name="second", portfolio_id=None)
    await native_operation("account_create", {"account": account, "now": now_str()})
    monkeypatch.setattr(runtime_locks, "busy", _bind_second_account_during_busy_check)

    with pytest.raises(HTTPException) as conflict:
        await refresh_portfolio_target_snapshot(1)

    assert conflict.value.status_code == 409
    assert not rows(native_database, "target_weight_snapshot")


@pytest.mark.anyio
async def test_lost_reconciliation_revokes_trusted_orders_despite_sdk_login(runtime, monkeypatch):
    binding = runtime.state.binding
    latest = Latest(Mock(binding=binding, alive=lambda: True))
    monkeypatch.setitem(accounts, binding.account_id, latest)
    runtime.state.observe(ConnectionObservation("ok", now_str(), kind="session"))
    frame = pb.AccountUpdate(instance_id=binding.instance_id, revision=1, connection=runtime.state.connection(runtime))
    await watch.receive(latest, frame)
    orders_live.consume_orders_snapshot(binding, {"complete": True})
    assert orders_live.read_orders_snapshot(runtime.account) == {"complete": True}

    runtime.reconciled = False
    frame = pb.AccountUpdate(instance_id=binding.instance_id, revision=2, connection=runtime.state.connection(runtime))
    await watch.receive(latest, frame)

    snapshot = orders_live.read_orders_snapshot(runtime.account)
    assert snapshot is not None and not snapshot["complete"]


@pytest.mark.anyio
async def test_manual_cancel_reaches_current_account_once(runtime, monkeypatch):
    stub = AsyncMock()
    stub.GetOrders.return_value = pb.Orders(instance_id="one:1")
    stub.CancelOrder.return_value = pb.Cancellation(state="terminal", command_id="cancel")
    process = SimpleNamespace(stub=stub, binding=runtime.state.binding)
    monkeypatch.setattr(account_orders, "existing", lambda _: process)
    monkeypatch.setattr(account_orders, "_states", {})
    request = OrderCancelRequest(request_id="cancel", order_id="20261217:1:2:3", symbol="rb2610")

    first, retry = await asyncio.gather(
        account_orders.cancel_account_order(runtime.account, request),
        account_orders.cancel_account_order(runtime.account, request),
    )

    assert first == retry
    assert first["state"] == "terminal"
    stub.CancelOrder.assert_awaited_once()
    sent = stub.CancelOrder.await_args_list[0].args[0]
    assert (sent.instance_id, sent.command_id) == ("one:1", "cancel")


@pytest.mark.anyio
async def test_timeout_alert_recovers_as_unknown_without_repeating(runtime, native_database, monkeypatch):
    monkeypatch.setattr(settings, "system_execution_notification_mode", "function")
    monkeypatch.setattr(notification_outbox, "recovering", True)
    await execution.accept(runtime, _command("timeout"))
    await execution.begin(runtime, "timeout")
    row = await receipts.receipt("timeout")
    assert row is not None
    timeout = ExecutionTerminated(reason="超时", mode="graceful", trigger=TERMINATION_TRIGGER_TIMEOUT)

    await records.finish_termination(row, timeout, account=runtime.account)
    await records.finish_termination(row, timeout, account=runtime.account)
    await native_operation("notifications_claim", {"account_id": 1})
    await native_operation("notifications_recover", {"finished_at": now_str()})

    (event,) = rows(native_database, "notification_event")
    assert (event["event_type"], event["status"]) == ("execution_timeout", "unknown")
    (summary,) = rows(native_database, "system_notification_state")
    assert summary["execution_id"] == "timeout"
    assert not rows(native_database, "account_notification_state")


@pytest.mark.anyio
async def test_coalesces_rebalances_while_execution_is_running(runtime):
    await execution.accept(runtime, _command("first"))
    await execution.begin(runtime, "first")
    second = await execution.accept(runtime, _command("second"))
    duplicate = await execution.accept(runtime, _command("duplicate"))
    assert duplicate.outcome == pb.ExecutionAccepted.COALESCED
    assert runtime.pending.execution_id == duplicate.execution_id == second.execution_id
    alias = await receipts.receipt("duplicate", 1)
    assert alias is not None
    assert alias.execution_id == "second"


@pytest.mark.anyio
async def test_replaced_command_cannot_restart(runtime):
    await execution.accept(runtime, _command("first"))
    await execution.accept(runtime, pb.ClearPositionsRequest(execution_id="clear"))
    with pytest.raises(execution.CancelledBeforeStart):
        await execution.begin(runtime, "first")
    await execution.accept(runtime, _command("first"))
    assert runtime.pending.execution_id == "clear"
    original = await receipts.receipt("first")
    assert original is not None
    assert original.status.value == "TERMINATED"

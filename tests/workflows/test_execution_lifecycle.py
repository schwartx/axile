"""账户进程直接受理命令的幂等与互斥。"""

import asyncio
import json
from unittest.mock import AsyncMock, Mock

import pytest
from fastapi import HTTPException

from axile.common.config import settings
from axile.executor.connection_state import ConnectionObservation
from axile.executor.termination import TERMINATION_TRIGGER_TIMEOUT, ExecutionTerminated
from axile.server import orders_live
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime import execution, watch
from axile.server.account_runtime.runtime import Account
from axile.server.account_runtime.service import AccountService
from axile.server.api.routes.portfolio import refresh_portfolio_target_snapshot
from axile.server.connection_runtime import Latest, accounts
from axile.server.connection_state import begin_connection_instance
from axile.server.core import db
from axile.server.db.models import now_str
from axile.server.execution import notification_outbox, receipts, records, runtime_locks
from axile.server.native_store import native_operation
from axile.server.repositories import get_account_snapshot
from tests.support._business_facts_test_support import rows, sql
from tests.support._execution_test_support import create_account, scheduled_account


@pytest.fixture
async def runtime(native_database, monkeypatch):
    monkeypatch.setattr("axile.server.core.db.database_path", lambda: str(native_database))
    create_account(native_database, portfolio_id=None)
    account = await get_account_snapshot(1)
    monkeypatch.setattr(execution, "_run", AsyncMock())
    binding = begin_connection_instance(account)
    assert binding is not None
    monkeypatch.setattr(Account, "ready", property(lambda runtime: runtime.reconciled))
    runtime = Account(account, binding)
    runtime.reconciled = True
    return runtime


def _command(key):
    return pb.ExecuteRequest(command_id=key, kind=pb.ExecuteRequest.REBALANCE, trigger_source="manual")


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
async def test_not_ready_frame_revokes_trusted_orders_despite_sdk_login(runtime, monkeypatch):
    binding = runtime.state.binding
    latest = Latest(Mock(binding=binding, alive=lambda: True))
    monkeypatch.setitem(accounts, binding.account_id, latest)
    runtime.state.observe(ConnectionObservation("ok", now_str(), kind="session"))
    frame = pb.AccountUpdate(instance_id=binding.instance_id, revision=1, connection=runtime.state.connection(runtime))
    await watch.receive(latest, frame)
    orders_live.consume_orders_snapshot(binding, {"complete": True})
    assert orders_live.read_orders_snapshot(runtime.config) == {"complete": True}

    runtime.reconciled = False
    frame = pb.AccountUpdate(instance_id=binding.instance_id, revision=2, connection=runtime.state.connection(runtime))
    await watch.receive(latest, frame)

    snapshot = orders_live.read_orders_snapshot(runtime.config)
    assert snapshot is not None and not snapshot["complete"]


@pytest.mark.anyio
async def test_manual_cancel_reaches_current_account_once(runtime, monkeypatch):
    service = AccountService(runtime)
    operation = AsyncMock(return_value=pb.Cancellation(state="terminal", command_id="cancel"))
    monkeypatch.setattr(runtime, "order_operation", operation)
    request = pb.CancelRequest(
        instance_id=runtime.order_instance,
        command_id="cancel",
        order=pb.OrderKey(order_id="20261217:1:2:3", symbol="rb2610"),
    )
    first, retry = await asyncio.gather(service.CancelOrder(request, None), service.CancelOrder(request, None))
    assert first == retry
    assert json.loads(first.result_json)["state"] == "terminal"
    operation.assert_awaited_once()
    assert operation.await_args_list[0].kwargs["cancel_instance"] == runtime.order_instance


@pytest.mark.anyio
async def test_timeout_alert_recovers_as_unknown_without_repeating(runtime, native_database, monkeypatch):
    monkeypatch.setattr(settings, "system_execution_notification_mode", "function")
    monkeypatch.setattr(notification_outbox, "recovering", True)
    key = (await execution.accept(runtime, _command("timeout"))).execution_id
    await execution.begin(runtime, key)
    row = await receipts.receipt(key)
    assert row is not None
    timeout = ExecutionTerminated(reason="超时", mode="graceful", trigger=TERMINATION_TRIGGER_TIMEOUT)

    await records.finish_termination(row, timeout, account=runtime.config)
    await records.finish_termination(row, timeout, account=runtime.config)
    await native_operation("notifications_claim", {"account_id": 1})
    await native_operation("notifications_recover", {"finished_at": now_str()})

    (event,) = rows(native_database, "notification_event")
    assert (event["event_type"], event["status"]) == ("execution_timeout", "unknown")
    (summary,) = rows(native_database, "system_notification_state")
    assert summary["execution_id"] == key
    assert not rows(native_database, "account_notification_state")


@pytest.mark.anyio
async def test_busy_account_never_queues_or_replaces_execution(runtime):
    first = await execution.accept(runtime, _command("first"))
    assert first.execution_id != "first"
    clear = pb.ExecuteRequest(command_id="clear", kind=pb.ExecuteRequest.CLEAR_POSITIONS, trigger_source="manual")
    with pytest.raises(execution.Busy):
        await execution.accept(runtime, clear)
    assert (await get_account_snapshot(1)).is_started
    await execution.begin(runtime, first.execution_id)
    with pytest.raises(execution.Busy):
        await execution.accept(runtime, _command("second"))
    assert await execution.accept(runtime, _command("first")) == first
    assert [r.execution_id for r in await receipts.open_receipts(1)] == [first.execution_id]


@pytest.mark.anyio
async def test_terminate_during_preparation_prevents_trading(runtime):
    first = await execution.accept(runtime, _command("first"))
    assert (await receipts.receipt(first.execution_id)).status.value == "RUNNING"
    await execution.terminate(runtime, pb.TerminateRequest(execution_id=first.execution_id))
    with pytest.raises(execution.CancelledBeforeStart):
        await execution.begin(runtime, first.execution_id)
    assert (await receipts.receipt(first.execution_id)).status.value == "TERMINATED"

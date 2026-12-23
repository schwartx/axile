"""账户进程直接受理命令的幂等与互斥。"""

import asyncio
import json
from datetime import UTC
from unittest.mock import Mock

import pytest

from axile.algorithms.utils.clock import clock_now_iso
from axile.shared._native._core import NativeError
from axile.shared.core import db
from axile.shared.native_store import native_operation
from axile.shared.protocol import account_pb2 as pb
from tests.conftest import native_store_call
from tests.support._business_facts_test_support import rows, sql
from tests.support._execution_test_support import create_account, scheduled_account, seed_execution, signal_account
from tests.support._native_read_views import persist_terminal
from tests.workflows.test_account_rpc import account_rpc, tq_account


async def snapshot(stub, topic):
    watch = stub.Watch(timeout=3)
    try:
        await watch.write(pb.RuntimeFrame(request_id=1, payload=pb.WatchRequest(topic=topic).SerializeToString()))
        frame = await watch.read()
        assert not frame.status
        return pb.AccountUpdate.FromString(frame.payload)
    finally:
        watch.cancel()


def test_target_refresh_rejects_changed_account_binding(native_database):
    """等待刷新期间组合换绑，不能将第二个账户算出的持仓目标记在第一个账户名下。"""
    scheduled_account(native_database)
    request = {"op": "context", "portfolio_id": 1}
    context = native_store_call(native_database, "portfolio_operation", request)
    account = {**context["account"], "id": 2, "name": "second", "portfolio_id": None}
    native_store_call(native_database, "account_create", {"account": account, "now": clock_now_iso(tz=UTC)})
    sql(native_database, "UPDATE account SET portfolio_id=1 WHERE id=2")

    request["expected_binding"] = context["account_id"]
    with pytest.raises(NativeError, match="ACCOUNT_CONFLICT"):
        native_store_call(native_database, "portfolio_operation", request)

    binding = dict(portfolio_id=1, account_id=context["account_id"], by_account=False)
    weights = {"rb2705": 0.1}
    snapshot = dict(binding, op="append", source="manual", calculated_at=clock_now_iso(tz=UTC))
    snapshot.update(raw_weights=weights, normalized_weights=weights)
    with pytest.raises(NativeError, match="ACCOUNT_CONFLICT"):
        native_store_call(native_database, "target_operation", snapshot)
    assert not rows(native_database, "target_weight_snapshot")


@pytest.mark.anyio
async def test_offline_account_does_not_publish_trusted_orders(native_database, monkeypatch):
    signal_account(native_database, monkeypatch)
    async with account_rpc(native_database) as (stub, sdk, *_):
        assert (await stub.Connect(pb.ConnectRequest(force=True), timeout=5)).ready
        assert not hasattr(sdk, "ledger")
        assert not hasattr(sdk, "broker")
        await stub.Disconnect(pb.Empty())
        frame = await snapshot(stub, pb.WatchRequest.ORDERS)
        assert not frame.HasField("current_orders_json")


@pytest.mark.anyio
async def test_cancel_is_bound_to_one_order_and_session(native_database):
    import grpc

    create_account(native_database, portfolio_id=None)
    async with account_rpc(native_database) as (stub, _, _, instance):
        request = pb.CancelRequest(
            instance_id=f"{instance}:0",
            command_id="cancel",
            order=pb.OrderKey(order_id="20261217:1:2:3", symbol="rb2610"),
        )
        first, retry = await asyncio.gather(stub.CancelOrder(request), stub.CancelOrder(request))
        assert first == retry
        assert json.loads(first.result_json)["state"] == "failed"
        request.order.order_id = "20261217:1:2:4"
        with pytest.raises(grpc.aio.AioRpcError) as error:
            await stub.CancelOrder(request)
        assert error.value.code() == grpc.StatusCode.INVALID_ARGUMENT


@pytest.mark.anyio
async def test_timeout_alert_recovers_as_unknown_without_repeating(native_database, monkeypatch):
    monkeypatch.setattr(db, "database_path", lambda: str(native_database))
    create_account(native_database, portfolio_id=None)
    key = "timeout"
    now = clock_now_iso(tz=UTC)
    accepted = await asyncio.to_thread(seed_execution, native_database, key, now)
    await native_operation("execution_started", {**accepted, "started_at": now})
    for _ in range(2):
        persist_terminal(
            native_database,
            key,
            {"outcome": "terminated", "termination": {"trigger": "timeout", "finished_at": now}},
            is_success=0,
            created_at=now,
            timeout_notification={"event_id": f"system:{key}:execution_timeout", "execution_id": key},
        )
    await native_operation("notifications_claim", {"account_id": 1})
    await native_operation("notifications_recover", {"finished_at": clock_now_iso(tz=UTC)})

    (event,) = rows(native_database, "notification_event")
    assert (event["event_type"], event["status"]) == ("execution_timeout", "unknown")
    (summary,) = rows(native_database, "system_notification_state")
    assert summary["execution_id"] == key
    assert not rows(native_database, "account_notification_state")


@pytest.mark.anyio
async def test_overdue_rebalances_collapse_without_moving_the_next_tick(native_database):
    sql(
        native_database,
        "INSERT INTO portfolio (id,name,market,custom_calc_py_code,created_at_us,updated_at_us) VALUES (1,?,?,?,?,?)",
        ("test", "cn_futures", "def calculate_portfolio(context): return {}", 0, 0),
    )
    create_account(native_database, portfolio_id=1, cron_expr="16,18,20,31 9 * * *")
    async with account_rpc(native_database, scheduled=True) as (stub, _, clock, _):
        clock.advance_to(clock.time_us() + 270_000_000)
        async with asyncio.timeout(3):
            while not rows(native_database, "execution_receipt"):
                await asyncio.sleep(0.01)
        schedule = (await snapshot(stub, pb.WatchRequest.SCHEDULE)).schedule
        assert "09:31:" in schedule.next_run_time
        assert len(rows(native_database, "execution_receipt")) == 1


async def estimate(stub, clock, seconds):
    clock.advance_to(clock.time_us() + seconds * 1_000_000)
    frame = await snapshot(stub, pb.WatchRequest.ESTIMATE)
    return json.loads(frame.equity.estimate_json)


@pytest.mark.anyio
async def test_futures_watch_uses_session_day_and_quote_age(native_database, monkeypatch):
    """盘中超时、午休、夜盘换日时都应缺价、保留、基准失效。"""
    from axile.brokers.tq.converters import to_price_data
    from tests.support.account_snapshot import account_snapshot

    tq_account(native_database, monkeypatch)
    launch = Mock()
    runtime = launch.return_value
    runtime.configure_mock(synchronized=True, market_synchronized=True, connection_revision=1)
    runtime.is_alive.return_value = True
    runtime.call.return_value = []
    assets = account_snapshot("rb2705", quote_trading_day="20261218")
    monkeypatch.setattr("axile.brokers.tq.broker.TQRuntime", launch)
    monkeypatch.setattr("axile.brokers.tq.broker.TQBroker.account_snapshot", lambda *args: (assets, ()))
    async with account_rpc(native_database) as (stub, _, clock, _):
        assert (await stub.Connect(pb.ConnectRequest(force=True), timeout=5)).ready
        tick = dict(
            instrument_id="rb2705", exchange_id="SHFE", last_price=103, volume=1, datetime=clock.time_us() * 1000
        )
        launch.call_args.kwargs["broker"].on_quote(to_price_data(tick))
        assert (await estimate(stub, clock, 0))["equity"] == 1003
        assert (await estimate(stub, clock, 31))["positions"][0]["price"] is None
        closed = (await estimate(stub, clock, 3 * 3600))["positions"][0]
        assert closed["closed"] and closed["price"] == 103
        assert (await estimate(stub, clock, 9 * 3600))["expired"]

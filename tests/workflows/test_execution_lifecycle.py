"""账户进程直接受理命令的幂等与互斥。"""

import asyncio
import json

import pytest

from axile.shared._native._core import NativeError
from axile.shared.core import db
from axile.shared.db.models import now_str
from axile.shared.native_store import native_operation
from axile.shared.protocol import account_pb2 as pb
from axile.shared.repositories import get_account
from tests.conftest import native_store_call
from tests.support._business_facts_test_support import rows, sql
from tests.support._execution_test_support import create_account, scheduled_account
from tests.support._native_read_views import persist_terminal
from tests.workflows.test_account_rpc import account_rpc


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
    native_store_call(native_database, "account_create", {"account": account, "now": now_str()})
    sql(native_database, "UPDATE account SET portfolio_id=1 WHERE id=2")

    request["expected_binding"] = context["account_id"]
    with pytest.raises(NativeError, match="ACCOUNT_CONFLICT"):
        native_store_call(native_database, "portfolio_operation", request)

    binding = dict(portfolio_id=1, account_id=context["account_id"], by_account=False)
    weights = {"rb2705": 0.1}
    snapshot = dict(binding, op="append", source="manual", calculated_at=now_str())
    snapshot.update(raw_weights=weights, normalized_weights=weights)
    with pytest.raises(NativeError, match="ACCOUNT_CONFLICT"):
        native_store_call(native_database, "target_operation", snapshot)
    assert not rows(native_database, "target_weight_snapshot")


@pytest.mark.anyio
async def test_offline_account_does_not_publish_trusted_orders(native_database, monkeypatch):
    monkeypatch.setattr(db, "database_path", lambda: str(native_database))
    create_account(
        native_database,
        portfolio_id=None,
        broker_type="rebalance_signal",
        account_config=dict(
            quote_source=dict(kind="custom", code="test"),
            manual_assets=dict(total_asset=10000, available_cash=10000, currency="CNY", positions=[]),
        ),
    )
    async with account_rpc(native_database) as (stub, sdk, *_):
        assert (await stub.Connect(pb.ConnectRequest(force=True), timeout=5)).ready
        assert not hasattr(sdk, "ledger")
        assert not hasattr(sdk.broker.reports, "prepare_execution")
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
    from tests.support._execution_test_support import seed_execution

    monkeypatch.setattr(db, "database_path", lambda: str(native_database))
    create_account(native_database, portfolio_id=None)
    key = "timeout"
    now = now_str()
    await asyncio.to_thread(seed_execution, native_database, key, now)
    await native_operation(
        "execution_started",
        {
            "execution_id": key,
            "started_at": now,
            "account_id": 1,
            "instance_id": rows(native_database, "account_connection_state")[0]["instance_id"],
        },
    )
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
    await native_operation("notifications_recover", {"finished_at": now_str()})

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


@pytest.mark.anyio
async def test_virtual_broker_preview_fill_restore_and_clear(native_database, monkeypatch):
    """缺少该回归时，普通执行快照可能覆盖虚拟柜台的手续费、持仓成本和结算游标。"""

    from axile.algorithms.utils.clock import clock_now_ms
    from axile.brokers.local.broker import LocalBroker
    from axile.shared._native._trading import PriceData
    from axile.shared.db.models import Account
    from axile.shared.serialization import to_payload

    monkeypatch.setattr(db, "database_path", lambda: str(native_database))
    sql(
        native_database,
        "INSERT INTO portfolio (id,name,market,custom_calc_py_code,created_at_us,updated_at_us) VALUES (1,?,?,?,?,?)",
        (
            "test",
            "cn_futures",
            "def calculate_portfolio(context): return {'rb2705': 1000 / context.account.total_asset}",
            0,
            0,
        ),
    )
    config = dict(
        quote_source=dict(kind="custom", code="test"),
        manual_assets=dict(total_asset=10000, available_cash=10000, currency="CNY", positions=[]),
    )
    account = Account(
        id=1,
        name="local",
        market="cn_futures",
        broker_type="rebalance_signal",
        is_started=True,
        brokerage="rebalance_signal",
        portfolio_id=1,
        account_config=config,
        algorithm={"method": "SINGLE-MAKER", "params": {}},
    )
    data = to_payload(account, mode="json")
    data["initial_deposit"] = {"direction": "deposit", "amount": 10000, "occurred_at": now_str(), "note": ""}
    await native_operation("account_create", {"account": data, "now": now_str()})
    saved = await get_account(1)
    assert saved is not None

    def quotes(code, symbols):
        return {
            s: PriceData(
                symbol=s,
                last_price=10.0,
                trading_day="20261218",
                price_tick=0.01,
                volume_multiple=10,
                bids=[(9.99, 1000.0)],
                asks=[(10.0, 1000.0)],
                volume=100.0,
                timestamp=clock_now_ms(),
                update_time=now_str(),
            )
            for s in symbols
        }

    monkeypatch.setattr("axile.brokers.local.broker.read_custom_quotes", quotes)
    monkeypatch.setattr(
        LocalBroker,
        "contract_parameters",
        lambda self, symbols: {
            s: dict(
                instrument_id="rb2705",
                volume_multiple=10,
                long_ratio=0.1,
                short_ratio=0.1,
                open_ratio=0.001,
                close_ratio=0.001,
                close_today_ratio=0.001,
            )
            for s in symbols
        },
    )
    async with account_rpc(native_database) as (stub, sdk, clock, _):
        assert (await stub.Connect(pb.ConnectRequest(force=True), timeout=5)).ready
        plan = await stub.PlanRebalance(pb.PortfolioRequest(portfolio_id=1), timeout=5)
        assert json.loads(plan.rows_json)[0]["delta"] == 10, plan
        assert not sdk.broker.orders
        await stub.Disconnect(pb.Empty())
        for kind, key in [(pb.ExecuteRequest.REBALANCE, "buy"), (pb.ExecuteRequest.CLEAR_POSITIONS, "clear")]:
            accepted = await stub.Execute(pb.ExecuteRequest(command_id=key, kind=kind, trigger_source="manual"))
            if key == "buy":
                receipt = await stub.UpdateConfig(
                    pb.ConfigUpdate(
                        patch_json=b'{"long_leverage":3,"execution_timeout":65,"clear_timeout":90,"backtest_fee_rate":0.001}'
                    )
                )
                assert receipt.deferred
            async with asyncio.timeout(6):
                while True:
                    clock.advance_to(clock.time_us() + 100_000)
                    await asyncio.sleep(0.01)
                    result = await stub.GetExecution(pb.ExecutionQuery(execution_id=accepted.execution_id))
                    if result.status != "RUNNING":
                        break
            assert result.status == "SUCCEEDED", rows(native_database, "execution_receipt")
            if key == "buy":
                updated = await stub.WaitConfig(receipt, timeout=3)
                assert json.loads(updated.result_json)["account"]["long_leverage"] == 3
                assert sdk.config.execution_timeout == 65 and sdk.config.clear_timeout == 90
                assert sdk.broker.assets.total_asset == 9999 and sdk.broker.assets.available_cash == 9899
                trade = next(iter(sdk.broker.trades.values()))
                trade_key = (trade.symbol, trade.order_id)
                broker = sdk.broker
                await stub.Disconnect(pb.Empty())
                assert (await stub.Connect(pb.ConnectRequest(force=True))).ready
                assert sdk.broker is not broker and len(sdk.broker.reports.order_trades(trade_key)) == 1
                assert sdk.broker.assets.contract_state and sdk.broker.assets.total_asset == 9999
        stopped = await get_account(1)
        assert stopped and not stopped.is_started
        assert not sdk.broker.assets.positions and sdk.broker.assets.total_asset == pytest.approx(9997.001)


@pytest.mark.anyio
@pytest.mark.parametrize("broker_type", ["ctp", "tq"])
async def test_futures_watch_uses_session_day_and_quote_age(native_database, monkeypatch, broker_type):
    """两种行情来源在盘中超时、午休、夜盘换日时都应缺价、保留、基准失效。"""
    from types import SimpleNamespace

    from axile.algorithms.utils.clock import clock_now_ms
    from axile.shared._native._trading import PriceData
    from tests.support.account_snapshot import PositionDirection, account_snapshot

    symbol = "rb2705"
    day = "20261218"

    def create(runtime):
        def assets():
            if broker_type == "ctp":
                runtime.broker.reports.trading_day(day)
            runtime.broker.reports.on_orders([], runtime.broker.reports.order_version, drop_missing=True)
            basis = account_snapshot(positions=[(symbol, 1, PositionDirection.LONG)], quote_trading_day=day)
            if broker_type == "ctp":
                return runtime.broker.reports.on_assets(basis, None, trading_day=day, settlement=(None, clock_now_ms()))
            return runtime.broker.reports.on_assets(basis, None)

        return SimpleNamespace(
            bind_account_runtime=lambda rt: None,
            connect_account=lambda: None,
            is_connected=lambda: True,
            connection_revision=lambda: 0,
            connection_recovery_in_progress=lambda: False,
            connection=SimpleNamespace(step=lambda *args: None),
            read_assets=assets,
            release_account=lambda: None,
            market_status=lambda: "ready",
        )

    monkeypatch.setattr(db, "database_path", lambda: str(native_database))
    monkeypatch.setattr("axile.brokers.registry.create", create)
    monkeypatch.setattr("axile.brokers.registry.history_trades", lambda *args: [])
    create_account(native_database, broker_type=broker_type, portfolio_id=None)
    async with account_rpc(native_database) as (stub, sdk, clock, _):
        assert (await stub.Connect(pb.ConnectRequest(force=True), timeout=5)).ready
        sdk.broker.quotes.update(
            PriceData(
                symbol=symbol,
                last_price=103,
                bids=[],
                asks=[],
                volume=1,
                trading_day=day if broker_type == "ctp" else "",
                received_at=clock_now_ms() / 1000,
                timestamp=clock_now_ms(),
                update_time=now_str(),
            )
        )

        async def estimate(seconds):
            clock.advance_to(clock.time_us() + seconds * 1_000_000)
            frame = await snapshot(stub, pb.WatchRequest.ESTIMATE)
            return json.loads(frame.equity.estimate_json)

        assert (await estimate(0))["equity"] == 1003
        assert (await estimate(31))["positions"][0]["price"] is None
        closed = (await estimate(3 * 3600))["positions"][0]
        assert closed["closed"] and closed["price"] == 103
        assert (await estimate(9 * 3600))["expired"]

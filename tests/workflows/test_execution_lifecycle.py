"""账户进程直接受理命令的幂等与互斥。"""

import asyncio
import json
from unittest.mock import AsyncMock, Mock

import pytest
from fastapi import HTTPException

from axile.common.config import settings
from axile.executor.connection_state import ConnectionObservation
from axile.executor.termination import TERMINATION_TRIGGER_TIMEOUT, ExecutionTerminated
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime import execution, orders
from axile.server.account_runtime.runtime import AccountRuntime
from axile.server.account_runtime.schedule import market_session
from axile.server.account_runtime.service import AccountService
from axile.server.api.routes.portfolio import refresh_portfolio_target_snapshot
from axile.server.connection_state import begin_connection_instance
from axile.server.core import db
from axile.server.db.models import now_str
from axile.server.execution import notification_outbox, receipts, records, runtime_locks
from axile.server.native_store import native_operation
from axile.server.repositories import get_account
from tests.support._business_facts_test_support import rows, sql
from tests.support._execution_test_support import create_account, scheduled_account


@pytest.fixture
async def runtime(native_database, monkeypatch):
    monkeypatch.setattr("axile.server.core.db.database_path", lambda: str(native_database))
    create_account(native_database, portfolio_id=None)
    account = await get_account(1)
    assert account is not None
    monkeypatch.setattr(execution, "_run", AsyncMock())
    binding = begin_connection_instance(account)
    assert binding is not None
    monkeypatch.setattr(AccountRuntime, "ready", property(lambda runtime: runtime.reconciled_revision is not None))
    runtime = AccountRuntime(account, binding)
    runtime.reconciled_revision = 0
    return runtime


def _command(key):
    return pb.ExecuteRequest(command_id=key, kind=pb.ExecuteRequest.REBALANCE, trigger_source="manual")


async def _bind_second_account_during_busy_check(account_id):
    assert account_id == 1
    sql(db.database_path(), "UPDATE account SET portfolio_id=1 WHERE id=2")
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
async def test_not_ready_frame_revokes_trusted_orders_despite_sdk_login(runtime):
    runtime.state.observe(ConnectionObservation("ok", now_str(), kind="session"))
    runtime.ledger.accept_orders([], runtime.ledger.order_version, drop_missing=True)
    request = pb.WatchRequest(topic=pb.WatchRequest.ORDERS)
    frame = pb.AccountUpdate(connection=runtime.state.connection(runtime))
    await runtime.state._attach_ledger(runtime, frame, request)
    assert json.loads(frame.current_orders_json)["complete"]

    runtime.reconciled_revision = None
    frame = pb.AccountUpdate(connection=runtime.state.connection(runtime))
    await runtime.state._attach_ledger(runtime, frame, request)
    assert not frame.HasField("current_orders_json")


@pytest.mark.anyio
async def test_manual_cancel_reaches_current_account_once(runtime, monkeypatch):
    service = AccountService(runtime)
    operation = AsyncMock(return_value={"state": "submitted"})
    monkeypatch.setattr(orders, "operation", operation)
    request = pb.CancelRequest(
        instance_id=orders.instance(runtime),
        command_id="cancel",
        order=pb.OrderKey(order_id="20261217:1:2:3", symbol="rb2610"),
    )
    first, retry = await asyncio.gather(service.CancelOrder(request, None), service.CancelOrder(request, None))
    assert first == retry
    assert json.loads(first.result_json)["state"] == "submitted"
    runtime.ledger.report_failure(
        "cancel_order", request.order.symbol, request.order.order_id, "另一笔撤单", outcome="rejected"
    )
    orders.settle_cancellations(runtime)
    assert await service.CancelOrder(request, None) == first
    runtime.ledger.report_failure(
        "cancel_order",
        request.order.symbol,
        request.order.order_id,
        "拒绝",
        outcome="rejected",
        event_id=f"{request.instance_id}:{request.command_id}",
    )
    orders.settle_cancellations(runtime)
    assert json.loads((await service.CancelOrder(request, None)).result_json)["state"] == "failed"
    operation.assert_awaited_once()
    assert operation.await_args_list[0].kwargs["cancel_instance"] == orders.instance(runtime)


@pytest.mark.anyio
async def test_timeout_alert_recovers_as_unknown_without_repeating(runtime, native_database, monkeypatch):
    monkeypatch.setattr(settings, "system_execution_notification_mode", "function")
    monkeypatch.setattr(notification_outbox, "recovering", True)
    key = (await execution.accept(runtime, _command("timeout"))).execution_id
    await execution.begin(runtime, key, market_session(runtime.config))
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
    service = AccountService(runtime)
    web = Mock()
    web.invocation_metadata.return_value = (("x-axile-transport", "websocket"),)
    request = _command("a" * 32)
    request.trigger_source = "scheduler"
    with pytest.raises(ValueError):
        await service.Execute(request, web)
    request.trigger_source = "manual"
    first = await service.Execute(request, web)
    known = await service.GetExecution(pb.ExecutionQuery(execution_id=request.command_id), web)
    assert known.execution_id == first.execution_id != request.command_id
    clear = pb.ExecuteRequest(command_id="clear", kind=pb.ExecuteRequest.CLEAR_POSITIONS, trigger_source="manual")
    with pytest.raises(execution.Busy):
        await execution.accept(runtime, clear)
    await execution.begin(runtime, first.execution_id, market_session(runtime.config))
    with pytest.raises(execution.Busy):
        await execution.accept(runtime, _command("second"))
    assert await service.Execute(request, web) == first
    assert [r.execution_id for r in await receipts.open_receipts(1)] == [first.execution_id]


@pytest.mark.anyio
async def test_terminate_during_preparation_prevents_trading(runtime):
    first = await execution.accept(runtime, _command("first"))
    assert (await receipts.receipt(first.execution_id)).status.value == "RUNNING"
    await execution.terminate(runtime, pb.TerminateRequest(execution_id=first.execution_id))
    with pytest.raises(execution.CancelledBeforeStart):
        await execution.begin(runtime, first.execution_id, market_session(runtime.config))
    assert (await receipts.receipt(first.execution_id)).status.value == "TERMINATED"


@pytest.mark.anyio
async def test_overdue_rebalances_collapse_without_moving_the_next_tick(runtime, monkeypatch):
    """一次长执行跨过两个时刻时，避免漏调仓或连续执行两轮。"""
    from datetime import datetime

    from axile.channels.schedule_clock import SCHEDULER_TIMEZONE
    from axile.server.account_runtime import schedule

    first = datetime(2026, 10, 23, 9, 18, tzinfo=SCHEDULER_TIMEZONE)
    monkeypatch.setattr(schedule, "_now", lambda: first)
    account = runtime.config
    account.portfolio_id = 1
    account.cron_expr = "16,18,20,31 9 * * *"
    timer = runtime.schedule
    timer.configure()
    accepted = AsyncMock(return_value=True)
    monkeypatch.setattr(timer, "_accept", accepted)
    timer.changed.clear()
    await timer._dispatch(runtime, first.replace(minute=21, second=30))
    point = first.replace(minute=20)
    accepted.assert_awaited_once_with(runtime, point, market_session(runtime.config, point))
    assert timer.master == first.replace(minute=31)


@pytest.mark.anyio
async def test_virtual_broker_preview_fill_restore_and_clear(native_database, monkeypatch):
    """缺少该回归时，普通执行快照可能覆盖虚拟柜台的手续费、持仓成本和结算游标。"""
    from datetime import datetime

    from axile.channels.schedule_clock import SCHEDULER_TIMEZONE
    from axile.common.serialization import to_payload
    from axile.executor.algorithms.utils.clock import clock_now_ms
    from axile.executor.local.broker import LocalBroker
    from axile.server._native._trading import PriceData
    from axile.server.db.models import Account

    point = datetime(2026, 12, 18, 10, 0, tzinfo=SCHEDULER_TIMEZONE)
    monkeypatch.setattr(execution, "clock_now", lambda tz: point)
    monkeypatch.setattr("axile.executor.planning.clock_now", lambda tz: point)
    monkeypatch.setattr("axile.server.account_runtime.schedule.clock_now", lambda tz: point)
    monkeypatch.setattr(db, "database_path", lambda: str(native_database))
    monkeypatch.setattr("axile.server.account_runtime.quota.database_path", lambda: str(native_database))
    sql(
        native_database,
        "INSERT INTO portfolio (id,name,market,custom_calc_py_code,created_at_us,updated_at_us) VALUES (1,?,?,?,?,?)",
        ("test", "期货", "def calculate_portfolio(context): return {'SHFE.rb2705': 0.1}", 0, 0),
    )
    config = dict(
        quote_source=dict(kind="custom", code="test"),
        manual_assets=dict(total_asset=10000, available_cash=10000, currency="CNY", positions=[]),
    )
    account = Account(
        id=1,
        name="local",
        market="期货",
        trade_channel="rebalance_signal",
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
    runtime = AccountRuntime(saved, begin_connection_instance(saved))
    runtime.risk.stream = Mock(wait_ready=AsyncMock())
    await runtime.connect()
    assert runtime.executor is None
    assert isinstance(runtime.broker, LocalBroker) and runtime.executor is None

    def quotes(code, symbols, timeout):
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

    monkeypatch.setattr("axile.executor.local.broker.read_custom_quotes", quotes)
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
    plan = await AccountService(runtime).PlanRebalance(pb.PortfolioRequest(portfolio_id=1), None)
    assert json.loads(plan.rows_json)[0]["delta"] == 10
    assert not runtime.broker.orders and len(rows(native_database, "account_asset_snapshot")) == 1
    await runtime.disconnect()
    assert runtime.executor is None
    # 调仓已受理但尚未登录，此时 slot 仍空闲，配置不能抢先落库。
    ready = asyncio.Event()
    runtime.risk.stream.wait_ready.side_effect = ready.wait
    await execution.accept(runtime, _command("buy"))
    trade = runtime.task
    service = AccountService(runtime)
    receipt = await service.UpdateConfig(
        pb.ConfigUpdate(
            patch_json=b'{"long_leverage":3,"execution_timeout":65,"clear_timeout":90,"backtest_fee_rate":0.001}'
        ),
        None,
    )
    assert receipt.deferred and receipt.request_id
    before = await get_account(1)
    assert before and before.long_leverage == saved.long_leverage
    assert before.clear_timeout == 120
    assert trade and runtime.config_task and not runtime.config_task.done()
    ready.set()
    await trade
    result = await service.WaitConfig(receipt, None)
    assert json.loads(result.result_json)["account"]["long_leverage"] == 3
    after = await get_account(1)
    assert after and runtime.config.long_leverage == after.long_leverage == 3
    assert isinstance(runtime.broker, LocalBroker) and runtime.executor is None
    assert runtime.config is saved is runtime.broker.account is runtime.catalog.account
    assert runtime.broker.account.execution_timeout == after.execution_timeout == 65
    assert runtime.config.clear_timeout == after.clear_timeout == 90
    assert runtime.config.backtest_fee_rate == after.backtest_fee_rate == 0.001
    assert runtime.broker.assets.total_asset == 9999 and runtime.broker.assets.available_cash == 9899
    trade = next(iter(runtime.broker.trades.values()))
    key = (trade.symbol, trade.order_id)
    before = runtime.ledger.order_trades(key)
    assert len(before) == 1
    from axile.executor.order_queries import repair_order_trades

    await asyncio.to_thread(repair_order_trades, runtime, *key)
    assert len(runtime.ledger.order_trades(key)) == 1
    ledger = runtime.ledger
    broker = runtime.broker
    await runtime.disconnect()
    await runtime.connect()
    assert runtime.executor is None and runtime.broker is not broker
    assert runtime.ledger is ledger and len(ledger.order_trades(key)) == 1
    assert runtime.broker.assets.contract_state and runtime.broker.assets.total_asset == 9999
    await execution.accept(
        runtime, pb.ExecuteRequest(kind=pb.ExecuteRequest.CLEAR_POSITIONS, trigger_source="manual", command_id="clear")
    )
    assert not saved.is_started and runtime.schedule.master is None
    await runtime.task
    assert runtime.executor is None
    stopped = await get_account(1)
    assert stopped and not stopped.is_started
    assert not runtime.broker.assets.positions and runtime.broker.assets.total_asset == pytest.approx(9997.001)

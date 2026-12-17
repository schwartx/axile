"""复用已有账户查询统一阶段与收尾结果，保持各渠道正常调度路径。"""

from concurrent.futures import ThreadPoolExecutor
from unittest.mock import Mock

import pytest

from axile.common.serialization import copy_data
from axile.common.trade_channel import TradeChannel
from axile.executor.algorithms.utils.clock import get_default_clock
from axile.executor.constants.order_status import OrderStatus
from axile.executor.constants.trading import PositionDirection
from axile.executor.execution_engine import ExecutionEngine
from axile.executor.models.execution_result import ExecutionStatus
from axile.executor.order_submission_context import validate_order_submission
from axile.executor.quota import Quota
from axile.server._native._trading import LedgerCommandError, Order, StandardInput, Trade
from axile.server.execution.worker_backend.worker import _capture_before_account_snapshot, _finalize_with_orders
from axile.server.execution.worker_backend.worker_state import _WorkerBackendState
from tests.conftest import native_store_call
from tests.support._business_facts_test_support import rows, seed_account
from tests.support._execution_test_support import seed_intent
from tests.support.algorithm_fakes import ClockStub
from tests.trading.test_base_executor_symbol_dispatch import _assets, _TestExecutor

SELL = "rb2610"
BUY = "ag2612"


def assets(sell=500):
    return _assets(total_asset=280000, positions=[(SELL, sell, PositionDirection.LONG)])


def sell_order(filled=0, status=OrderStatus.PENDING, volume=400, order_id=SELL):
    return Order.create(order_id, SELL, "SELL", "LIMIT", volume, 100, status=status, filled_volume=filled)


def reject_expired_commands(book, command):
    for _ in range(2_000):
        pytest.raises(LedgerCommandError, book.check_command, "expired", command, 1, 0, None)


def test_command_rejection_cannot_starve_broker_reports():
    """错误转换在账本借用期释放 GIL 时，并发到达的成交回报会因借用冲突而丢失。"""
    venue = engine([assets()])
    request = inputs(venue)
    venue.owner.initial_account_assets(request)
    book = venue.owner.account_orders
    guard = Quota.standalone(venue.owner, book.ledger.execution, venue.clock)
    guard.bind(book)
    book.ledger.start_engine("offline", None, (False, False), 1, request, guard.instance_id)
    command = book.ledger.advance("offline", 0, 0)[0][0]
    order = sell_order(status=OrderStatus.FILLED, filled=400)
    with ThreadPoolExecutor(max_workers=1) as pool:
        rejection = pool.submit(reject_expired_commands, book.ledger, command)
        assert all(map(book.apply, [order] * 500))
        rejection.result()
    assert book.ledger.terminal_order((SELL, SELL)).filled_volume == 400


def engine(snapshots, execution_id=None):
    owner = _TestExecutor(account_assets_snapshots=snapshots)
    owner.channel_type = TradeChannel("gm")
    owner._normalize_symbol = lambda symbol: symbol
    owner._reconcile_terminal_order_impl = lambda *_: None
    owner._query_trades_impl = lambda *_: []
    owner.set_execution_context(
        execution_id=execution_id or "offline", account_id=1 if execution_id else None, algorithm="TEST"
    )
    venue = ExecutionEngine(owner, owner.prepare_execution_runtime())
    venue.virtual = execution_id is None
    venue.clock = ClockStub() if venue.virtual else get_default_clock()
    return venue


def inputs(e, buy=True):
    targets = {SELL: 500 / 2800}
    if buy:
        targets[BUY] = 0.5
    return StandardInput(channel_type="ctp", account_config=e._owner.account_config, curr_target=targets)


def test_portfolio_handoff_survives_request_cleanup_but_cannot_cross_executions():
    """清掉组合请求时若同时释放账本，正式执行将丢失起始持仓或重新查询柜台。"""
    venue = engine([assets(500), assets(0)])
    owner = venue.owner
    plan = inputs(venue)
    plan = copy_data(plan, update={"require_portfolio_positions": True})
    owner.get_account_assets()
    state = _WorkerBackendState(executor=owner)
    _finalize_with_orders(owner, state)

    owner.set_execution_context(execution_id="offline", account_id=1, algorithm="TEST")
    before = _capture_before_account_snapshot(owner, standard_input=plan)
    assert before["positions"][0]["volume"] == 500
    owner.ledger.prepare_execution("next")
    with pytest.raises(RuntimeError, match="会话已丢失"):
        _capture_before_account_snapshot(owner, standard_input=plan)


def execute_fill(e, order, offset, fault=None):
    if fault == "reject":
        raise ValueError("拒绝发送")
    return deliver(e, order, offset, fault)


def deliver(e, order, offset, fault):
    validate_order_submission()
    if fault != "stale":
        trade = Trade.create(
            order.order_id,
            SELL,
            order.order_id,
            trade_volume=order.volume,
            trade_price=100,
            direction="SELL",
            offset=offset,
        )
        book = e._owner.account_orders
        assert book.trade(trade, 1, cash_stock=False, require_close_split=False)
    return order


def fail_refresh(*args, **kwargs):
    raise RuntimeError("query failed")


@pytest.mark.parametrize("fault", ["stale", "checkpoint", "query", "reject"])
def test_unsettled_reduction_blocks_opening(monkeypatch, fault):
    e = engine([assets(sell=900), assets()], "reduction")
    e.virtual = True
    e.clock = ClockStub()
    if fault == "query":
        monkeypatch.setattr(e._owner.account_orders, "refresh_cash", fail_refresh)
    monkeypatch.setattr(
        "axile.executor.order_recovery.save_recovery",
        lambda **row: not (fault == "checkpoint" and row["kind"] == "checkpoint"),
    )
    order = sell_order(400, OrderStatus.FILLED)
    place = Mock(side_effect=lambda *_: execute_fill(e, order, "CLOSE", fault))
    e._owner._place_order_impl = place
    output = e.run(inputs(e))
    place.assert_called_once()
    assert output.symbol_results[SELL].status != ExecutionStatus.SUCCEEDED
    assert output.symbol_results[BUY].status == ExecutionStatus.BLOCKED


def test_missing_reduction_quote_blocks_opening():
    """持仓无法定量时不会创建减仓任务，不能把空的减仓队列当作已完成。"""
    e = engine([assets(sell=900)])
    quotes = e._owner.get_market_data([BUY])
    e._owner.get_market_data = Mock(return_value=quotes)
    output = e.run(inputs(e))
    assert output.symbol_results[BUY].reason_code == "COMMON.POSITION.UNCONFIRMED"
    assert output.symbol_results[SELL].reason_code == "COMMON.SIZING.MISSING_MARKET_DATA"
    assert output.symbol_results[BUY].status == ExecutionStatus.BLOCKED


def test_reverse_closes_before_replanning_with_new_equity(native_database, monkeypatch):
    """同一轮的减仓和开仓都要持久化，崩溃恢复必须读到最后一笔成交后的预期仓位。"""
    monkeypatch.setattr("axile.server.core.db.database_path", lambda: str(native_database))
    seed_account(native_database)
    seed_intent(native_database, "reverse", "2026-11-20T01:31:04.000000Z")
    held = _assets(positions=[(SELL, 5, PositionDirection.LONG)])
    flat = _assets(total_asset=2000)
    short = _assets(total_asset=2000, positions=[(SELL, 6, PositionDirection.SHORT)])
    e = engine([held, flat, short], "reverse")
    close = sell_order(5, OrderStatus.FILLED, volume=5)
    reopen = sell_order(6, OrderStatus.FILLED, volume=6, order_id="open")
    orders = iter([(close, "CLOSE"), (reopen, "OPEN")])
    place = Mock(side_effect=lambda *_: execute_fill(e, *next(orders)))
    e._owner._place_order_impl = place
    request = StandardInput(channel_type="ctp", account_config=e._owner.account_config, curr_target={SELL: -0.3})
    output = e.run(request)
    assert [call.args[3] for call in place.call_args_list] == [5, 6]
    assert output.symbol_results[SELL].success
    pending = native_store_call(native_database, "execution_read", {"op": "pending_recovery", "account_id": 1})
    assert pending["pending_positions"] == {SELL: -6}
    assert not rows(native_database, "execution_event")
    assert not rows(native_database, "execution_artifact")

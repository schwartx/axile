"""复用已有账户查询统一阶段与收尾结果，保持各渠道正常调度路径。"""

from concurrent.futures import ThreadPoolExecutor
from unittest.mock import Mock

import pytest

from axile.common.serialization import copy_data, to_payload
from axile.common.trade_channel import TradeChannel
from axile.executor.constants.order_status import OrderStatus
from axile.executor.constants.trading import PositionDirection
from axile.executor.execution_pump import ExecutionPump
from axile.executor.models.execution_result import ExecutionStatus
from axile.executor.order_submission_context import validate_order_submission
from axile.executor.quota import Quota
from axile.executor.termination import ExecutionTerminationController
from axile.server._native._trading import LedgerCommandError, Order, StandardInput, Trade
from tests.conftest import native_store_call
from tests.support._business_facts_test_support import rows
from tests.support._execution_test_support import create_account, seed_execution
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
    venue = channel([assets()])
    request = inputs(venue)
    venue.initial_account_assets(request)
    book = venue.account_orders
    guard = Quota.standalone(venue, book.ledger.execution, ClockStub())
    book.ledger.start_engine("offline", None, (False, False), 1, request, guard.instance_id)
    command = book.ledger.advance("offline", 0, 0)[0][0]
    order = sell_order(status=OrderStatus.FILLED, filled=400)
    with ThreadPoolExecutor(max_workers=1) as pool:
        rejection = pool.submit(reject_expired_commands, book.ledger, command)
        assert all(map(book.apply, [order] * 500))
        rejection.result()
    assert book.ledger.terminal_order((SELL, SELL)).filled_volume == 400


def channel(snapshots, execution_id=None):
    owner = _TestExecutor(account_assets_snapshots=snapshots)
    owner.channel_type = TradeChannel("gm")
    owner._normalize_symbol = lambda symbol: symbol
    owner._reconcile_terminal_order_impl = lambda *_: None
    owner._query_trades_impl = lambda *_: []
    owner.execution_context = dict(
        execution_id=execution_id or "offline", account_id=1 if execution_id else None, algorithm="TEST"
    )
    owner.clock = ClockStub() if execution_id is None else None
    return owner


def run_plan(owner, request, clock=None):
    clock = clock or owner.clock
    owner.controller = owner.controller or ExecutionTerminationController()
    owner.controller.start(request.execution_timeout)
    snapshot = owner.initial_account_assets(request)
    pump = ExecutionPump(owner, request, snapshot=snapshot, clock=clock, virtual=clock is not None)
    owner.set_control_session(Quota.standalone(owner, pump.execution_id, pump.clock))
    try:
        pump.run(
            deadline=owner.controller.deadline,
            parallel=owner._max_parallel_symbol_workers(),
            persist=owner.execution_context.get("account_id") is not None,
        )
        return pump.book.execution_symbols(pump.execution_id, pump.strategies, pump.snapshot, request)
    finally:
        owner._release_execution()
        owner.ledger.end_execution()


def inputs(e, buy=True):
    targets = {SELL: 500 / 2800}
    if buy:
        targets[BUY] = 0.5
    return StandardInput(channel_type="ctp", account_config=e.account_config, curr_target=targets)


def test_portfolio_assets_are_reused_only_within_one_execution():
    """下单复用组合计算时的起始持仓，切换执行后禁止借用上一轮持仓。"""
    owner = channel([assets(500), assets(0)])
    plan = inputs(owner)
    plan = copy_data(plan, update={"require_portfolio_positions": True})
    owner.get_account_assets()

    before = to_payload(owner.initial_account_assets(plan), mode="json")
    assert before["positions"][0]["volume"] == 500
    owner.ledger.prepare_execution("next")
    with pytest.raises(RuntimeError, match="会话已丢失"):
        owner.initial_account_assets(plan)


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
        book = e.account_orders
        assert book.trade(trade, 1, cash_stock=False, require_close_split=False)
    return order


def fail_refresh(*args, **kwargs):
    raise RuntimeError("query failed")


@pytest.mark.parametrize("fault", ["stale", "checkpoint", "query", "reject"])
def test_unsettled_reduction_blocks_opening(monkeypatch, fault):
    e = channel([assets(sell=900), assets()], "reduction")
    if fault == "query":
        monkeypatch.setattr(e.account_orders, "refresh_cash", fail_refresh)
    monkeypatch.setattr(
        "axile.executor.order_recovery.save_recovery",
        lambda **row: not (fault == "checkpoint" and row["kind"] == "checkpoint"),
    )
    order = sell_order(400, OrderStatus.FILLED)
    place = Mock(side_effect=lambda *_: execute_fill(e, order, "CLOSE", fault))
    e._place_order_impl = place
    _, symbols = run_plan(e, inputs(e), ClockStub())
    place.assert_called_once()
    assert symbols[SELL].status != ExecutionStatus.SUCCEEDED
    assert symbols[BUY].status == ExecutionStatus.BLOCKED


def test_missing_reduction_quote_blocks_opening():
    """持仓无法定量时不会创建减仓任务，不能把空的减仓队列当作已完成。"""
    e = channel([assets(sell=900)])
    quotes = e.get_market_data([BUY])
    e.get_market_data = Mock(return_value=quotes)
    _, symbols = run_plan(e, inputs(e), ClockStub())
    assert symbols[BUY].reason_code == "COMMON.POSITION.UNCONFIRMED"
    assert symbols[SELL].reason_code == "COMMON.SIZING.MISSING_MARKET_DATA"
    assert symbols[BUY].status == ExecutionStatus.BLOCKED


def test_reverse_closes_before_replanning_with_new_equity(native_database, monkeypatch):
    """同一轮的减仓和开仓都要持久化，崩溃恢复必须读到最后一笔成交后的预期仓位。"""
    monkeypatch.setattr("axile.server.core.db.database_path", lambda: str(native_database))
    create_account(native_database)
    seed_execution(native_database, "reverse", "2026-11-20T01:31:04.000000Z")
    held = _assets(positions=[(SELL, 5, PositionDirection.LONG)])
    flat = _assets(total_asset=2000)
    short = _assets(total_asset=2000, positions=[(SELL, 6, PositionDirection.SHORT)])
    e = channel([held, flat, short], "reverse")
    close = sell_order(5, OrderStatus.FILLED, volume=5)
    reopen = sell_order(6, OrderStatus.FILLED, volume=6, order_id="open")
    orders = iter([(close, "CLOSE"), (reopen, "OPEN")])
    place = Mock(side_effect=lambda *_: execute_fill(e, *next(orders)))
    e._place_order_impl = place
    request = StandardInput(channel_type="ctp", account_config=e.account_config, curr_target={SELL: -0.3})
    _, symbols = run_plan(e, request)
    assert [call.args[3] for call in place.call_args_list] == [5, 6]
    assert symbols[SELL].success
    pending = native_store_call(native_database, "execution_read", {"op": "pending_recovery", "account_id": 1})
    assert pending["pending_positions"] == {SELL: -6}
    assert not rows(native_database, "execution_event")
    assert not rows(native_database, "execution_artifact")

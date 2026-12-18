"""持仓确认结果使用真实原生存储跨执行恢复，保留账户隔离。"""

from functools import partial
from unittest.mock import ANY, Mock

import pytest

from axile.common.serialization import copy_data, to_payload
from axile.executor.constants.order_status import OrderStatus
from axile.executor.order_submission_context import validate_order_submission
from axile.server._native._trading import Trade
from tests.conftest import native_store_call
from tests.support._business_facts_test_support import seed_account
from tests.support._execution_test_support import create_account, seed_execution
from tests.support._native_read_views import persist_terminal
from tests.support.offline_trading import (
    SELL,
    assets,
    channel,
    inputs,
    run_plan,
    sell_order,
)


@pytest.fixture(autouse=True)
def recovery_environment(monkeypatch, native_database):
    """本次执行的恢复记录必须早于次日写入的确认记录。"""
    create_account(native_database)
    monkeypatch.setattr("axile.server.core.db.database_path", lambda: str(native_database))
    monkeypatch.setattr("axile.executor.order_recovery.clock_now_ms", lambda: 1_795_138_324_000)


def send(order):
    validate_order_submission()
    return order


async def retain(ctx):
    await ctx.submit(price=ctx.quote.ask, retain=True)


def retained_execution(monkeypatch, execution_id, order, start=900):
    e = channel([assets(sell=start)], execution_id)
    monkeypatch.setattr("axile.executor.planning.resolve_algorithm", lambda *_: retain)
    e._place_order_impl = Mock(side_effect=lambda *_: send(order))
    return e


def pending(path, op="pending_order_terminals", account_id=1):
    return native_store_call(path, "execution_read", {"op": "pending_recovery", "account_id": account_id})[op]


def terminal_payload(owner, status, symbols):
    """还原原生持久化接口接收的 JSON 结果，保留持仓确认所需的账户快照。"""
    return to_payload(
        {
            "status": status,
            "symbol_results": symbols,
            "account_assets": symbols[SELL].account_assets,
            "channel_type": owner.channel_type,
        },
        mode="json",
    )


def test_recovered_late_fill_blocks_until_account_position_catches_up(native_database, monkeypatch):
    seed_account(native_database, 2)
    late = sell_order(300, OrderStatus.PARTIALLY_FILLED)
    prior = retained_execution(monkeypatch, "late-fill", late, start=800)
    request = inputs(prior, buy=False)
    request = copy_data(request, update={"curr_target": {**request.curr_target, SELL: 400 / 2800}})
    run_plan(prior, request)
    assert pending(native_database, account_id=2) == []
    replacement = channel([assets(sell=900)] * 2)
    request = inputs(replacement, buy=False)
    request = copy_data(request, update={"pending_order_terminals": pending(native_database)})
    assert run_plan(replacement, request)[0] == "BLOCKED"
    terminal = copy_data(late, update={"filled_volume": 0, "status": OrderStatus.CANCELED})
    replacement = channel([assets(sell=900)] * 2, "recovery")
    replacement.account_orders.apply(terminal, queried=True)
    replacement._reconcile_terminal_order_impl = lambda *_: terminal
    assert run_plan(replacement, request)[0] == "BLOCKED"

    positions = pending(native_database, "pending_positions")
    assert positions == {SELL: 500}
    caught_up = channel([assets(), assets()])
    request = inputs(caught_up, buy=False)
    # 前次逐笔加减比柜台观测多一个浮点尾差，不能把它写回本轮起点。
    request = copy_data(request, update={"pending_positions": {SELL: positions[SELL] + 1e-13}})
    status, symbols = run_plan(caught_up, request)
    assert status == "NOOP"
    assert symbols[SELL].final_volume == 500
    result = terminal_payload(caught_up, status, symbols)
    persist_terminal(native_database, "confirmed", result, created_at="2026-11-21T10:00:00+08:00")
    assert pending(native_database, "pending_positions") == {}


def record(book, trade_id):
    trade = Trade.create(trade_id, SELL, SELL, trade_volume=20, trade_price=100, direction="SELL", offset="CLOSE")
    return book.trade(trade, 1, cash_stock=False, require_close_split=False)


async def conflicting_fills(ctx, book, trade_first):
    await ctx.submit(price=ctx.quote.ask, retain=True)
    if trade_first:
        record(book, "first")
    book.apply(sell_order(status=OrderStatus.CANCELED))
    record(book, "first")
    assert record(book, "second")


@pytest.mark.parametrize("trade_first", [False, True])
def test_trade_fill_survives_zero_fill_order_snapshot(native_database, trade_first, monkeypatch):
    seed_execution(native_database, "trade", "2026-11-20T01:31:04.000000Z")
    e = retained_execution(monkeypatch, "trade", sell_order())
    strategy = partial(conflicting_fills, book=e.account_orders, trade_first=trade_first)
    monkeypatch.setattr("axile.executor.planning.resolve_algorithm", lambda *_: strategy)
    _, symbols = run_plan(e, inputs(e, buy=False))
    assert pending(native_database)[0]["orders"][0]["filled_volume"] == 40
    result = symbols[SELL]
    assert result.orders[0].filled_volume == 0
    assert result.expected_volume == 860
    assert result.position_confirmed is False
    assert pending(native_database, "pending_positions") == {SELL: 860}


async def replace_soon(ctx):
    order = await ctx.submit(price=ctx.quote.ask)
    await order.replace(price=ctx.quote.bid, timeout=0.2)


@pytest.mark.parametrize("write_fails", [True, False])
def test_timeout_cancels_known_order_and_blocks_next_submission(native_database, monkeypatch, write_fails):
    e = retained_execution(monkeypatch, "timeout", sell_order())
    e.cancel_order = Mock(return_value=True)

    monkeypatch.setattr("axile.executor.planning.resolve_algorithm", lambda *_: replace_soon)
    if write_fails:
        monkeypatch.setattr("axile.executor.order_recovery.save_recovery", lambda **_: False)
    result = run_plan(e, inputs(e, buy=False))[1][SELL]
    e.cancel_order.assert_called_once_with(SELL, SELL, _reservation=ANY)
    e._place_order_impl.assert_called_once()
    assert not result.success
    assert e.ledger.pending(SELL)[0].order_id == SELL


def deliver_second(book):
    assert record(book, "b")
    return []


async def replace_after_fill(ctx, book, second):
    handle = await ctx.submit(price=ctx.quote.ask, retain=True)
    assert record(book, "a")
    assert not record(book, "a")
    await handle.replace(price=ctx.quote.bid)
    book.apply(copy_data(second, update={"status": OrderStatus.CANCELED}))


def test_cancel_cannot_release_replacement_until_unique_trades_match(monkeypatch):
    """迟到成交和重复回报不得让替换突破原单剩余额度。"""
    order = sell_order()
    e = retained_execution(monkeypatch, "replace", order)
    book = e.account_orders
    terminal = copy_data(order, update={"status": OrderStatus.CANCELED, "filled_volume": 40})
    e.cancel_order = lambda *_, _reservation: book.apply(terminal)
    second = sell_order(volume=360, order_id="replacement")
    orders = iter([order, second])
    e._place_order_impl.side_effect = lambda *_: send(next(orders))
    e.query_trades = lambda *_, _reservation: deliver_second(book)

    strategy = partial(replace_after_fill, book=book, second=second)
    monkeypatch.setattr("axile.executor.planning.resolve_algorithm", lambda *_: strategy)
    result = run_plan(e, inputs(e, buy=False))[1][SELL]
    assert [order.volume for order in result.orders] == [400, 360]
    assert len(result.trades) == 2
    assert result.expected_volume == 860

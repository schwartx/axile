"""持仓确认结果使用真实原生存储跨执行恢复，保留账户隔离。"""

from functools import partial
from unittest.mock import Mock

import pytest

from axile.common.serialization import copy_data, to_payload
from axile.executor.algorithms.utils.clock import get_default_clock
from axile.executor.constants.order_status import OrderStatus
from axile.executor.models.unified_order import TradeRecord
from axile.executor.order_submission_context import validate_order_submission
from axile.server.execution.audit_sink import ServerExecutionAuditSink
from tests.conftest import native_store_call
from tests.support._business_facts_test_support import seed_account
from tests.support._execution_test_support import seed_intent
from tests.support._native_read_views import persist_terminal
from tests.trading.test_execution_phase_settlement import SELL, assets, engine, inputs, sell_order


@pytest.fixture(autouse=True)
def audit_environment(monkeypatch, native_database):
    """本次执行的审计证据必须早于次日写入的确认记录。"""
    seed_account(native_database)
    monkeypatch.setattr("axile.server.core.db.database_path", lambda: str(native_database))
    monkeypatch.setattr("axile.server.execution_audit.now_str", lambda: "2026-11-20T01:32:04.000000Z")


def attach_audit(venue, execution_id):
    venue.virtual = False
    venue.clock = get_default_clock()
    runtime = venue._runtime
    runtime.audit_context = {"execution_id": execution_id, "account_id": 1, "algorithm": "TEST"}
    runtime.bindings.audit_sink = ServerExecutionAuditSink()


def send(order):
    validate_order_submission()
    return order


async def retain(ctx):
    await ctx.submit(price=ctx.quote.ask, retain=True)


def retained_execution(monkeypatch, execution_id, order, start=900):
    e = engine([assets(sell=start)])
    attach_audit(e, execution_id)
    monkeypatch.setattr("axile.executor.execution_engine.resolve_algorithm", lambda *_: retain)
    e._owner._place_order_impl = Mock(side_effect=lambda *_: send(order))
    return e


def pending(path, op="pending_order_terminals", account_id=1):
    return native_store_call(path, "execution_read", {"op": op, "account_id": account_id})


def test_recovered_late_fill_blocks_until_account_position_catches_up(native_database, monkeypatch):
    seed_account(native_database, 2)
    late = sell_order(300, OrderStatus.PARTIALLY_FILLED)
    prior = retained_execution(monkeypatch, "late-fill", late, start=800)
    request = inputs(prior, buy=False)
    request.curr_target[SELL] = 400 / 2800
    prior.run(request)
    assert pending(native_database, account_id=2) == []
    replacement = engine([assets(sell=900)] * 2)
    request = inputs(replacement, buy=False)
    request.extra["pending_order_terminals"] = pending(native_database)
    assert replacement.run(request).status == "BLOCKED"
    terminal = copy_data(late, update={"filled_volume": 0, "status": OrderStatus.CANCELED})
    replacement = engine([assets(sell=900)] * 2)
    attach_audit(replacement, "recovery")
    replacement._owner.get_account_assets()
    replacement._owner.account_orders.apply(terminal, queried=True)
    replacement._owner.reconcile_terminal_order = lambda *_: terminal
    assert replacement.run(request).status == "BLOCKED"

    positions = pending(native_database, "pending_positions")
    assert positions == {SELL: 500}
    caught_up = engine([assets(), assets()])
    request = inputs(caught_up, buy=False)
    request.extra["pending_positions"] = positions
    confirmed = caught_up.run(request)
    assert confirmed.status == "NOOP"
    persist_terminal(
        native_database, "confirmed", to_payload(confirmed, mode="json"), created_at="2026-11-21T10:00:00+08:00"
    )
    assert pending(native_database, "pending_positions") == {}


def record(book, trade_id):
    trade = TradeRecord.create(trade_id, SELL, SELL, trade_volume=20, trade_price=100)
    return book.trade(trade, (False, "CLOSE"), 1, freeze_open=False, require_close_split=False)


async def conflicting_fills(ctx, book, trade_first):
    await ctx.submit(price=ctx.quote.ask, retain=True)
    if trade_first:
        record(book, "first")
    book.apply(sell_order(status=OrderStatus.CANCELED))
    record(book, "first")
    assert record(book, "second")


@pytest.mark.parametrize("trade_first", [False, True])
def test_trade_fill_survives_zero_fill_order_snapshot(native_database, trade_first, monkeypatch):
    seed_intent(native_database, "trade", "2026-11-20T01:31:04.000000Z")
    e = retained_execution(monkeypatch, "trade", sell_order())
    strategy = partial(conflicting_fills, book=e.owner.account_orders, trade_first=trade_first)
    monkeypatch.setattr("axile.executor.execution_engine.resolve_algorithm", lambda *_: strategy)
    output = e.run(inputs(e, buy=False))
    assert pending(native_database)[0]["orders"][0]["filled_volume"] == 40
    result = output.symbol_results[SELL]
    assert result.orders[0].filled_volume == 0
    assert result.expected_volume == 860
    assert result.position_confirmed is False
    assert pending(native_database, "pending_positions") == {SELL: 860}


async def fail_write(*args, **kwargs):
    raise TimeoutError("writer busy")


async def replace_soon(ctx):
    order = await ctx.submit(price=ctx.quote.ask)
    await order.replace(price=ctx.quote.bid, timeout=0.2)


@pytest.mark.parametrize("write_fails", [True, False])
def test_timeout_cancels_known_order_and_blocks_next_submission(native_database, monkeypatch, write_fails):
    e = retained_execution(monkeypatch, "timeout", sell_order())
    e._owner.cancel_order = Mock(return_value=True)

    monkeypatch.setattr("axile.executor.execution_engine.resolve_algorithm", lambda *_: replace_soon)
    if write_fails:
        monkeypatch.setattr("axile.server.execution_audit.native_operation", fail_write)
    result = e.run(inputs(e, buy=False)).symbol_results[SELL]
    e._owner.cancel_order.assert_called_once_with(SELL, SELL)
    e._owner._place_order_impl.assert_called_once()
    assert not result.success
    assert e._owner.account_orders.pending(SELL)[0].order_id == SELL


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
    book = e._owner.account_orders
    terminal = copy_data(order, update={"status": OrderStatus.CANCELED, "filled_volume": 40})
    e._owner.cancel_order = lambda *_: book.apply(terminal)
    second = sell_order(volume=360, order_id="replacement")
    orders = iter([order, second])
    e._owner._place_order_impl.side_effect = lambda *_: send(next(orders))
    e._owner.query_trades = lambda *_: deliver_second(book)

    strategy = partial(replace_after_fill, book=book, second=second)
    monkeypatch.setattr("axile.executor.execution_engine.resolve_algorithm", lambda *_: strategy)
    result = e.run(inputs(e, buy=False)).symbol_results[SELL]
    assert [order.volume for order in result.orders] == [400, 360]
    assert len(result.trades) == 2
    assert result.expected_volume == 860

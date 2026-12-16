"""持仓确认结果使用真实原生存储跨执行恢复，保留账户隔离。"""

from unittest.mock import Mock

import pytest

from axile.common.serialization import copy_data, to_payload
from axile.common.trade_channel import TradeChannel
from axile.executor.algorithms.utils.final_position import save_position_checkpoint
from axile.executor.algorithms.utils.order_tracker import OrderTracker
from axile.executor.algorithms.utils.outcome import summarize_outcome
from axile.executor.constants.order_status import OrderStatus
from axile.executor.ledger_codec import order_row, trade_row
from axile.executor.models.unified_order import TradeRecord
from axile.server._native._simulation import AccountLedger
from axile.server.execution.audit_sink import ServerExecutionAuditSink
from tests.conftest import native_store_call
from tests.support._business_facts_test_support import seed_account
from tests.support._native_read_views import persist_terminal
from tests.support.algorithm_fakes import ClockStub
from tests.trading.test_execution_phase_settlement import (
    SELL,
    assets,
    engine,
    inputs,
    sell_order,
)


@pytest.fixture(autouse=True)
def audit_environment(monkeypatch, native_database):
    """本次执行的审计证据必须早于次日写入的确认记录。"""
    seed_account(native_database)
    monkeypatch.setattr("axile.server.core.db.database_path", lambda: str(native_database))
    monkeypatch.setattr("axile.server.execution_audit.now_str", lambda: "2026-11-20T01:32:04.000000Z")


def audited_source(execution_id):
    source = Mock(symbol=SELL, has_audit_sink=True)
    attach_audit(source, execution_id)
    return source


def attach_audit(runtime, execution_id):
    audit = ServerExecutionAuditSink()
    runtime.audit_context = {"execution_id": execution_id, "account_id": 1, "algorithm": "TEST"}
    sequence = iter(range(10, 100))

    def append(*, audit_context=None, **event):
        return audit.append_event(
            **(audit_context or runtime.audit_context), **event, channel=TradeChannel("gm"), seq=next(sequence)
        )

    runtime.emit_audit_event.side_effect = append


def pending(path, op="pending_order_terminals", account_id=1):
    return native_store_call(path, "execution_read", {"op": op, "account_id": account_id})


def test_recovered_late_fill_blocks_until_account_position_catches_up(native_database):
    seed_account(native_database, 2)
    late = sell_order(300, OrderStatus.PARTIALLY_FILLED)
    tracker = OrderTracker(audited_source("late-fill"), start_volume=800)
    tracker.add_order(late)
    assert pending(native_database, account_id=2) == []
    replacement = engine([assets(sell=900)] * 2)
    attach_audit(replacement._runtime, "replacement")
    request = inputs(replacement, buy=False)
    request.extra["pending_order_terminals"] = pending(native_database)
    replacement._owner.reconcile_terminal_order = Mock(return_value=None)
    assert replacement.run(request).status == "BLOCKED"
    terminal = copy_data(late, update={"filled_volume": 0, "status": OrderStatus.CANCELED})
    replacement._owner.reconcile_terminal_order.return_value = terminal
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


@pytest.mark.parametrize("trade_first", [False, True])
def test_trade_fill_survives_zero_fill_order_snapshot(native_database, trade_first):
    source = audited_source("trade")
    tracker = OrderTracker(source, start_volume=900)
    order = sell_order()
    tracker.add_order(order)
    trade = TradeRecord.create(
        trade_id="fill", order_id=order.order_id, symbol=SELL, trade_volume=20, trade_time="2026-09-09T09:01:01"
    )
    if trade_first:
        tracker.on_trade_record(trade)
    tracker.record_terminal_order(copy_data(order, update={"status": OrderStatus.CANCELED}))
    tracker.on_trade_record(trade)
    tracker.on_trade_record(copy_data(trade, update={"trade_id": "second"}))
    tracker.require_saved_orders()
    assert pending(native_database)[0]["orders"][0]["filled_volume"] == 40
    orders = tracker.get_all_orders()
    assert orders[0].filled_volume == 0
    outcome = summarize_outcome(900, 900, 500, orders, tracker.get_all_trades())
    assert outcome["expected_volume"] == 860
    assert outcome["position_confirmed"] is False
    assert save_position_checkpoint(source, 900, tracker.get_all_orders(for_position=True))
    assert pending(native_database, "pending_positions") == {SELL: 860}


@pytest.mark.parametrize("write_fails", [True, False])
def test_timeout_cancels_known_order_and_blocks_next_submission(native_database, monkeypatch, write_fails):
    from unittest.mock import AsyncMock

    pending = sell_order()
    executor = audited_source("timeout")
    executor.get_pending_orders.side_effect = [[pending], [], []]
    executor.reconcile_terminal_order.return_value = None
    executor.cancel_order.return_value = True
    executor.is_termination_requested.return_value = False
    tracker = OrderTracker(executor=executor, clock=ClockStub(), start_volume=900)
    tracker.add_order(pending)
    if write_fails:
        monkeypatch.setattr(
            "axile.server.execution_audit.native_operation", AsyncMock(side_effect=TimeoutError("writer busy"))
        )
    with pytest.raises(RuntimeError, match="订单终态尚未确认"):
        tracker.wait_for_completion(timeout=0)
    executor.cancel_order.assert_called_once_with(pending.order_id)
    assert pending.order_id in tracker.pending_orders
    reason = "待核对仓位保存失败" if write_fails else "旧单尚未确认终态"
    with pytest.raises(RuntimeError, match=reason):
        tracker.assert_ready_for_submission()


def _deliver_fill(ledger, tracker, trade_id):
    trade = TradeRecord.create(
        trade_id=trade_id,
        order_id=SELL,
        symbol=SELL,
        trade_volume=20,
        trade_price=100,
        trade_time="2026-09-09T09:01:01",
    )
    trade.extra["exchange_id"] = "SHFE"
    assert ledger.record_trade(trade_row(trade), (False, "OPEN"), 10, False, True)[0]
    tracker.on_trade_record(trade)
    return trade


def test_ctp_cancel_cannot_release_replacement_until_unique_trades_match():
    """逐笔对齐才能补单，拆单共用余额，累计上修后原报价失效。"""
    ledger = AccountLedger()
    key = (SELL, SELL)
    ledger.sync((1000, 1000), [])
    ledger.submit(key, 400, None)
    tracker = OrderTracker(Mock(ledger=ledger), clock=ClockStub())
    order = sell_order()
    order.extra["channel_type"] = TradeChannel("ctp")
    ledger.submitted(SELL, None, order_row(order), "")
    tracker.add_order(order)
    terminal = copy_data(order, update={"status": OrderStatus.CANCELED, "filled_volume": 40})
    ledger.report(order_row(terminal), None, False, "")
    tracker.on_order_update(terminal)
    first = _deliver_fill(ledger, tracker, "a")
    assert not ledger.record_trade(trade_row(first), (False, "OPEN"), 10, False, True)[0]
    assert not tracker._await_cancel_confirmed(order.order_id)

    _deliver_fill(ledger, tracker, "b")
    assert tracker._await_cancel_confirmed(order.order_id)
    params = {}
    assert tracker._replacement_remaining(terminal, params) == 360
    parent = params["ctp_replacement"]
    assert ledger.submit((SELL, "first"), 100, parent)
    assert not ledger.submit((SELL, "excess"), 261, parent)

    ledger.report(order_row(copy_data(terminal, update={"filled_volume": 60})), None, False, "")
    assert not tracker._await_cancel_confirmed(order.order_id)
    assert tracker._replacement_remaining(terminal, {}) == 0
    _deliver_fill(ledger, tracker, "c")
    assert ledger.replacement(key) == (60, 240)
    assert not ledger.submit((SELL, "stale"), 1, parent)

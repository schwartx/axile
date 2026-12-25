"""保护真实资金：不可辨识的回报、未决发送、忙碌账户均不能触发第二笔委托。"""

import asyncio
from functools import partial
from types import SimpleNamespace

import pytest
from loguru import logger

from axile.common.serialization import copy_data
from axile.domain.execution import ExecutionKind
from axile.executor.account_orders import AccountOrderBook
from axile.executor.algorithms.utils.order_tracker import OrderTracker
from axile.executor.constants.order_status import OrderStatus
from axile.executor.models.unified_order import TradeRecord
from axile.executor.order_submissions import OrderSubmissionRecorder
from axile.server.execution import intents, registry
from axile.server.order_submissions import _save_fact
from axile.server.repositories import get_account_snapshot
from tests.support._execution_test_support import scheduled_account
from tests.trading.test_execution_phase_settlement import SELL, sell_order
from tests.trading.test_execution_position_confirmation import pending


def test_trade_id_is_not_order_identity_and_ambiguous_alias_blocks():
    tracker = OrderTracker(SimpleNamespace(symbol=SELL, logger=logger))
    tracker.completed_orders[SELL] = sell_order(0, OrderStatus.CANCELED)
    trade = TradeRecord.create(trade_id=SELL, order_id="other", symbol=SELL, trade_volume=400)
    tracker.on_trade_record(trade)
    alias = copy_data(sell_order(), update={"order_id": "second", "extra": {"exchange_order_id": SELL}})
    tracker.pending_orders[alias.order_id] = alias
    tracker.on_trade_record(copy_data(trade, update={"order_id": SELL, "trade_id": "fill"}))
    assert tracker.get_all_trades() == []
    assert "身份冲突" in tracker.outcome_inputs()["explicit_error"]


def test_late_fill_in_full_sync_does_not_reopen_cancelled_order():
    book = AccountOrderBook()
    book.apply(sell_order(0, OrderStatus.CANCELED))
    book.replace([sell_order(300, OrderStatus.CANCELED)], book.begin_sync())
    book.apply(sell_order(0, OrderStatus.SUBMITTED))
    assert book.active_for_symbol(SELL) == []
    assert book.terminal_order(SELL, SELL).filled_volume == 300


@pytest.mark.parametrize("channel", ["gm", "tq"])
def test_missing_sdk_receipt_survives_worker_loss(native_database, channel):
    scheduled_account(native_database)
    recorder = OrderSubmissionRecorder(1, partial(_save_fact, str(native_database)))
    context = {"execution_id": "interrupted"}
    submission = recorder.bridge_submission(channel, context, SELL)
    submission.begin(None)
    with pytest.raises(RuntimeError, match="禁止本轮重复发送"):
        recorder.bridge_submission(channel, context, SELL).begin(None)
    assert pending(native_database)[0]["pending"] == {submission.fact.order_id: None}
    submission.accepted("real-id")
    assert pending(native_database)[0]["pending"] == {"real-id": None}


def test_busy_cron_does_not_queue_and_failed_clear_does_not_stop_account(native_database, monkeypatch):
    scheduled_account(native_database)
    monkeypatch.setattr("axile.server.core.db.database_path", lambda: str(native_database))
    monkeypatch.setattr(intents, "_wake", lambda _: None)
    running = asyncio.run(intents.submit_intent(1, ExecutionKind.REBALANCE, "manual"))
    asyncio.run(intents.promote_intent_to_running(running.execution_id, 1))
    try:
        cron = asyncio.run(intents.submit_intent(1, ExecutionKind.REBALANCE, "scheduler", on_conflict="skip"))
        assert cron.outcome == "skipped_busy"
        with pytest.raises(registry.AccountExecutionAlreadyRunningError):
            asyncio.run(intents.submit_intent(1, ExecutionKind.CLEAR_POSITIONS, "empty_positions"))
        assert asyncio.run(get_account_snapshot(1)).is_started
        assert asyncio.run(intents.load_active_intents(1))[1] is None
    finally:
        registry.clear_running_execution(1, running.execution_id)
        registry._execution_tasks.pop(running.execution_id, None)

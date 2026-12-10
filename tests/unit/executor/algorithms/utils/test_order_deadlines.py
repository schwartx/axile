"""用可控时钟验证追单和异步兜底不能延长订单提交期限。"""

from unittest.mock import MagicMock

import pytest

from axile.common.serialization import copy_data
from axile.executor.algorithms.utils.order_tracker import ChaseConfig, OrderTracker
from axile.executor.constants.order_status import OrderStatus
from axile.executor.models.unified_order import OrderDirection
from tests.fixtures.algorithm_fakes import ClockStub
from tests.unit.executor.algorithms.utils.test_order_tracker import (
    _build_pending_order,
    _ChaseExecutor,
    _UnconfirmedCancelExecutor,
    _wide_spread_price,
)


def test_chase_cancel_wait_uses_remaining_budget(monkeypatch) -> None:
    executor = _UnconfirmedCancelExecutor()
    clock = ClockStub()
    tracker = OrderTracker(
        executor=executor,
        clock=clock,
        chase_config=ChaseConfig(enabled=True, interval=0, cancel_confirm_timeout=3),
    )
    executor.tracker = tracker
    order = _build_pending_order("deadline-cancel")
    tracker.add_order(order, direction=OrderDirection.BUY)
    price = _wide_spread_price(order.symbol)
    tracker.latest_prices[order.symbol] = price
    monkeypatch.setattr(tracker, "_usable_price", lambda _: price)

    with pytest.raises(RuntimeError, match="订单终态尚未确认"):
        tracker.wait_for_completion(timeout=1.2)

    assert clock.time() == pytest.approx(1.2)
    assert executor._placed == 0


@pytest.mark.parametrize("cancel_duration, expected_placements", [(0.1, 1), (0.2, 0), (0.3, 0)])
def test_cancel_confirmation_at_deadline_does_not_replace(monkeypatch, cancel_duration, expected_placements) -> None:
    executor = _ChaseExecutor()
    clock = ClockStub()
    tracker = OrderTracker(executor=executor, clock=clock, chase_config=ChaseConfig(enabled=True, interval=0))
    executor.tracker = tracker
    order = _build_pending_order("deadline-confirm")
    tracker.add_order(order, direction=OrderDirection.BUY, submission_deadline=1.2)
    price = _wide_spread_price(order.symbol)
    tracker.latest_prices[order.symbol] = price
    monkeypatch.setattr(tracker, "_usable_price", lambda _: price)

    def confirm_cancel(_order_id):
        clock.sleep(cancel_duration)
        tracker.on_order_update(copy_data(order, update={"status": OrderStatus.CANCELED}))
        return True

    monkeypatch.setattr(executor, "cancel_order", confirm_cancel)
    clock.sleep(1)

    tracker._check_and_chase()

    assert executor._placed == expected_placements
    assert tracker._chasing_order_id is None


def test_late_fallback_callback_cannot_submit_or_extend_deadline() -> None:
    executor = _UnconfirmedCancelExecutor()
    clock = ClockStub()
    tracker = OrderTracker(executor=executor, clock=clock, chase_config=ChaseConfig(enabled=True, max_count=0))
    executor.tracker = tracker
    order = _build_pending_order("deadline-fallback")
    tracker.add_order(order, direction=OrderDirection.BUY, submission_deadline=1)
    tracker._fallback_to_market_order()
    assert tracker._chase_info[order.order_id]["market_order_fallback_pending_cancel"] is True
    # 新一轮等待不能为旧单续期。
    tracker._restrict_submission_deadlines(10)
    clock.sleep(1)

    tracker.on_order_update(copy_data(order, update={"status": OrderStatus.CANCELED}))

    assert executor._placed == 0
    assert tracker.get_pending_count() == 0
    assert not tracker._fallback_submitting
    assert tracker.all_done_event.is_set()


def test_fallback_batch_checks_deadline_before_each_child(monkeypatch) -> None:
    executor = _ChaseExecutor()
    clock = ClockStub()
    tracker = OrderTracker(executor=executor, clock=clock, chase_config=ChaseConfig(enabled=True))
    executor.tracker = tracker
    order = copy_data(_build_pending_order("deadline-batch"), update={"volume": 3})
    tracker.add_order(order, direction=OrderDirection.BUY, submission_deadline=1)
    info = dict(tracker._chase_info[order.order_id])
    monkeypatch.setattr(tracker, "_is_market_fallback_price_safe", lambda *_: True)
    monkeypatch.setattr(executor, "get_order_volume_bounds", lambda *_: (1, 1), raising=False)
    place = executor.place_order
    submitted_at = []

    def slow_place(*args, **kwargs):
        submitted_at.append(clock.time())
        clock.sleep(0.6)
        return place(*args, **kwargs)

    monkeypatch.setattr(executor, "place_order", slow_place)
    monkeypatch.setattr(executor, "emit_audit_event", MagicMock())

    tracker._submit_market_fallback_order(order, info)

    assert submitted_at == pytest.approx([0, 0.6])
    assert executor._placed == 2


@pytest.mark.parametrize(
    "closing,post_cancel_ask,filled,delay,expected_volume",
    [
        (False, 10.01, 40, 1, 60),
        (True, 10.01, 0, 1, 0),
        (False, 10.02, 0, 1, 0),
        (False, 10.01, 100, 1, 0),
        (False, 10.01, 0, 3, 0),
    ],
)
def test_deadline_reprice_rechecks_residual_book_and_time(
    monkeypatch, closing, post_cancel_ask, filled, delay, expected_volume
):
    clock = ClockStub()
    executor = _ChaseExecutor()
    config = ChaseConfig(
        max_count=0,
        market_fallback_enabled=False,
        deadline_reprice_scope=("open",),
        lead_seconds=3,
        max_slippage_ticks=1,
    )
    tracker = OrderTracker(executor=executor, clock=clock, chase_config=config)
    executor.tracker = tracker
    order = _build_pending_order("first")
    quote = copy_data(_wide_spread_price(order.symbol), update={"bids": [(10, 100)], "asks": [(10.01, 100)]})
    tracker.add_order(order, direction=OrderDirection.BUY, closing=closing, submission_deadline=10)
    monkeypatch.setattr(tracker, "_usable_price", lambda _: quote)

    def cancel(_):
        clock.sleep(delay)
        quote.asks = [(post_cancel_ask, 100)]
        tracker.on_order_update(copy_data(order, update={"status": OrderStatus.CANCELED, "filled_volume": filled}))
        return True

    monkeypatch.setattr(executor, "cancel_order", cancel)
    clock.sleep(6)
    tracker._check_and_chase()
    assert order.order_id in tracker.pending_orders
    clock.sleep(1)
    tracker._check_and_chase()
    tracker._check_and_chase()
    if expected_volume:
        new_order = tracker.pending_orders["chase-1"]
        assert (new_order.volume, new_order.price) == (expected_volume, 10.01)
        assert executor.emitted[-1]["reason_code"] == "COMMON.ORDER_DEADLINE_REPRICE"
    else:
        assert executor._placed == 0
    if closing:
        assert order.order_id in tracker.pending_orders


@pytest.mark.parametrize(("bid", "ask"), [(10.01, 10.02), (10, 10.02)])
def test_deadline_reprice_keeps_queue_when_cap_or_spread_exceeded(monkeypatch, bid, ask):
    executor = _ChaseExecutor()
    tracker = OrderTracker(
        executor=executor,
        clock=ClockStub(),
        chase_config=ChaseConfig(
            deadline_reprice_scope=("close",), lead_seconds=2, max_slippage_ticks=1, market_fallback_enabled=False
        ),
    )
    order = _build_pending_order("existing")
    tracker.add_order(order, direction=OrderDirection.BUY, closing=True, submission_deadline=2)
    quote = copy_data(_wide_spread_price(order.symbol), update={"bids": [(bid, 100)], "asks": [(ask, 100)]})
    monkeypatch.setattr(tracker, "_usable_price", lambda _: quote)
    cancel = MagicMock()
    monkeypatch.setattr(executor, "cancel_order", cancel)
    tracker._check_and_chase()
    cancel.assert_not_called()


def test_deadline_sell_waits_for_cancel_confirmation(monkeypatch):
    clock = ClockStub()
    executor = _UnconfirmedCancelExecutor()
    tracker = OrderTracker(
        executor=executor,
        clock=clock,
        chase_config=ChaseConfig(
            deadline_reprice_scope=("close",), lead_seconds=2, max_slippage_ticks=1, market_fallback_enabled=False
        ),
    )
    executor.tracker = tracker
    order = copy_data(_build_pending_order("sell"), update={"direction": OrderDirection.SELL})
    tracker.add_order(order, closing=True, submission_deadline=2)
    quote = copy_data(_wide_spread_price(order.symbol), update={"bids": [(9.99, 100)], "asks": [(10, 100)]})
    monkeypatch.setattr(tracker, "_usable_price", lambda _: quote)
    tracker._check_and_chase()
    assert clock.time() == pytest.approx(2)
    assert executor._placed == 0
    assert order.order_id in tracker.pending_orders

"""穿零拆单 helper(submit_and_track_split_orders)回归测试."""

from __future__ import annotations

from types import SimpleNamespace
from unittest.mock import MagicMock

import pytest

from axile.common.order_param_model import OrderParamModel
from axile.common.serialization import copy_data
from axile.executor.algorithms.core.base import AlgorithmInput
from axile.executor.algorithms.defaults.twap.impl import TwapParams, twap
from axile.executor.algorithms.utils.order_helper import submit_and_track_split_orders
from axile.executor.algorithms.utils.order_tracker import OrderTracker
from axile.executor.constants.order_status import OrderStatus
from axile.executor.models.unified_account_assets import PositionQuantities, UnifiedAccountAssets
from axile.executor.models.unified_order import OrderDirection, OrderType, TradeRecord, UnifiedOrder
from tests.support.algorithm_fakes import ClockStub
from tests.trading.test_base_executor_symbol_dispatch import _price


def _make_executor(model: OrderParamModel, *, late_fill=0) -> MagicMock:
    executor = MagicMock(ledger=None)
    executor.plan_close_orders = None
    executor.symbol = "rb2610"
    executor.order_param_model = model
    executor.get_min_notional.return_value = None
    executor.get_account_assets.return_value = _ASSETS
    executor.get_current_volume.return_value = 0.0
    executor.read_position.return_value = PositionQuantities(0, 0, 0, 0, 0)

    executor.place_order.side_effect = lambda *args, **kwargs: _fill(executor, args, late_fill)
    return executor


def _fill(executor, args, late_fill):
    direction, order_type, volume, price = args
    order = UnifiedOrder(
        order_id=f"o{executor.place_order.call_count}",
        symbol=executor.symbol,
        direction=direction,
        order_type=order_type,
        volume=volume,
        price=price,
        status=OrderStatus.FILLED,
        filled_volume=volume,
        avg_price=price,
    )
    if late_fill and executor.place_order.call_count == 1:
        trade = TradeRecord.create(
            trade_id="late", order_id=order.order_id, symbol=order.symbol, trade_volume=late_fill
        )
        executor.get_min_notional.side_effect = lambda: executor.register_trade_callback.call_args.args[0](trade)
        return copy_data(order, update={"status": OrderStatus.CANCELED, "filled_volume": 0, "avg_price": 0})
    return order


_ASSETS = UnifiedAccountAssets(available_cash=0.0, total_asset=0.0, market_value=0.0, positions=[])


@pytest.mark.parametrize("model,submitted", [(OrderParamModel.DIRECTIONAL, [50, 70]), (OrderParamModel.OFFSET, [50])])
def test_twap_does_not_resubmit_fills_missing_from_position(monkeypatch, model, submitted):
    clock = ClockStub()
    monkeypatch.setattr("axile.executor.algorithms.utils.clock._default_clock", clock)
    executor = _make_executor(model, late_fill=30)
    executor.sleep_or_terminate.side_effect = clock.sleep
    executor.get_market_data.return_value = _price(executor.symbol)
    executor.get_pending_orders.return_value = []
    executor.get_order_volume_bounds.return_value = None
    executor.is_termination_requested.return_value = False
    output = twap(
        executor,
        AlgorithmInput(executor.symbol, 100, {}, params=TwapParams(total_duration=30, slices=2, max_wait_seconds=1)),
    )
    assert [call.args[2] for call in executor.place_order.call_args_list] == submitted
    assert output.position_confirmed is False


def _submit(executor, direction, target, current):
    return submit_and_track_split_orders(
        executor,
        OrderTracker(executor=executor),
        direction,
        OrderType.LIMIT,
        abs(target - current),
        100.0,
        target_volume=float(target),
        current_volume=float(current),
        leg_timeout_seconds=1.0,
    )


def test_slow_position_read_cannot_submit_after_deadline(monkeypatch):
    clock = ClockStub()
    monkeypatch.setattr("axile.executor.algorithms.utils.clock._default_clock", clock)
    executor = _make_executor(OrderParamModel.DIRECTIONAL)

    executor.read_position.side_effect = lambda: clock.sleep(2) or PositionQuantities(0, 0, 0, 0, 0)
    assert _submit(executor, OrderDirection.BUY, target=2, current=0) == []
    executor.place_order.assert_not_called()


@pytest.mark.parametrize("direction,side,sign", [(OrderDirection.SELL, "LONG", 1), (OrderDirection.BUY, "SHORT", -1)])
def test_mixed_today_yesterday_close_before_crossing_zero(direction, side, sign):
    from axile.executor.futures_close_runtime import FuturesCloseRuntimeMixin
    from axile.server._native._simulation import AccountLedger

    executor = _make_executor(OrderParamModel.OFFSET)
    planner = SimpleNamespace(ledger=AccountLedger(), logger=executor.logger)
    row = (executor.symbol, side == "LONG", 5, 5, None, None, "{}", None)
    basis = ((0, 0, 0, "CNY", ("", 0), "live", "{}"), [row])
    assert planner.ledger.install_assets(basis, False, (None, None), [(3, None, None, None, None, False)], None, None)
    executor.read_position.side_effect = [
        PositionQuantities(*planner.ledger.position_quantities(executor.symbol)),
        PositionQuantities(0, 0, 0, 0, 0),
        PositionQuantities(-sign * 2, 1 - sign, 1 + sign, 1 - sign, 1 + sign),
    ]
    executor.get_order_volume_bounds.return_value = (1, 2)
    executor.plan_close_orders = lambda d, v: FuturesCloseRuntimeMixin._plan_futures_close(
        planner, executor.symbol, d, v, "SHFE"
    )

    orders = _submit(executor, direction, target=-sign * 2, current=sign * 5)

    calls = executor.place_order.call_args_list
    assert [c.args[2] for c in calls] == [2, 2, 1, 2]
    assert [c.kwargs.get("offset_flag") for c in calls] == ["close_yesterday", "close_today", "close_today", None]
    assert len(orders) == 4

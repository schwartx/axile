"""穿零拆单 helper(submit_and_track_split_orders)回归测试."""

from __future__ import annotations

from typing import Any
from unittest.mock import MagicMock

import pytest

from axile.common.order_param_model import OrderParamModel
from axile.common.serialization import copy_data
from axile.executor.algorithms.utils.order_helper import (
    determine_close_intent,
    submit_and_track_split_orders,
)
from axile.executor.algorithms.utils.order_tracker import ChaseConfig, OrderTracker
from axile.executor.constants.order_status import OrderStatus
from axile.executor.models.unified_account_assets import Position, PositionDirection, UnifiedAccountAssets
from axile.executor.models.unified_order import OrderDirection, OrderType, UnifiedOrder
from axile.executor.models.unified_price import UnifiedPriceData


class _FakeTracker:
    """最小订单跟踪器替身:登记订单并记录等待次数."""

    def __init__(self) -> None:
        self.orders: list[tuple[UnifiedOrder, dict[str, Any]]] = []
        self.wait_calls = 0

    def add_order(self, order: UnifiedOrder, **kwargs: Any) -> None:
        self.orders.append((order, kwargs))

    def require_saved_orders(self) -> None:
        pass

    def assert_ready_for_submission(self) -> None:
        pass

    def position_for_submission(
        self, current: float, direction, *, needs_position_detail: bool, leg_order_ids=None
    ) -> float:
        return current

    def wait_for_completion(self, timeout: float | None = None, *, settle_on_timeout: bool = False) -> bool:
        _ = timeout, settle_on_timeout
        self.wait_calls += 1
        return True


def _make_executor(model: OrderParamModel) -> MagicMock:
    executor = MagicMock()
    executor.plan_close_orders = None
    executor.symbol = "rb2610"
    executor.order_param_model = model
    executor.get_min_notional.return_value = None
    executor.get_account_assets.return_value = _ASSETS
    executor.get_current_volume.return_value = 0.0
    counter = [0]

    def place_order(direction, order_type, volume, price=0, **kwargs):
        counter[0] += 1
        return UnifiedOrder(
            order_id=f"o{counter[0]}",
            symbol="rb2610",
            direction=direction,
            order_type=order_type,
            volume=volume,
            price=price,
            status="待成交",
            filled_volume=0.0,
            avg_price=0.0,
            extra=dict(kwargs),
        )

    executor.place_order.side_effect = place_order
    return executor


_ASSETS = UnifiedAccountAssets(available_cash=0.0, total_asset=0.0, market_value=0.0, positions=[])


@pytest.mark.parametrize(("available", "submitted"), [(0, []), (700, [700]), (3800, [1300])])
@pytest.mark.parametrize("model", [OrderParamModel.DIRECTIONAL, OrderParamModel.POSITION_SIDE])
@pytest.mark.parametrize("pricing", [None, lambda _closing: (OrderType.LIMIT, 18.08, {})])
def test_sell_respects_available_shares_and_keeps_target(model, available, submitted, pricing):
    executor = _make_executor(model)
    executor.get_positions.return_value = [(3800, PositionDirection.LONG)]
    executor.symbol = "603063.SH"
    executor.get_current_volume.return_value = 3800
    executor.get_account_assets.return_value = UnifiedAccountAssets(
        available_cash=0,
        total_asset=466215,
        market_value=68704,
        positions=[
            Position(
                symbol=executor.symbol,
                direction=PositionDirection.LONG,
                volume=3800,
                available_volume=available,
                market_value=68704,
                avg_price=18,
            ),
        ],
    )
    tracker = _FakeTracker()

    orders = submit_and_track_split_orders(
        executor,
        tracker,
        OrderDirection.SELL,
        OrderType.LIMIT,
        1300,
        18.08,
        target_volume=2500,
        current_volume=3800,
        pricing=pricing,
    )

    assert [order.volume for order in orders] == submitted
    if submitted:
        assert tracker.orders[0][1]["target_volume"] == 2500
    else:
        executor.place_order.assert_not_called()
        assert tracker.explicit_blocked_error == "当前可平数量为 0，跳过平仓"
        assert executor.emit_audit_event.call_args.kwargs["reason_code"] == "COMMON.NO_AVAILABLE_POSITION"


@pytest.mark.parametrize("model", [OrderParamModel.OFFSET, OrderParamModel.POSITION_SIDE])
@pytest.mark.parametrize(("available", "submitted"), [(0, []), (1, [1])])
@pytest.mark.parametrize(
    ("direction", "held_side", "sign"),
    [(OrderDirection.SELL, PositionDirection.LONG, 1), (OrderDirection.BUY, PositionDirection.SHORT, -1)],
)
def test_frozen_close_remainder_blocks_cross_zero(model, available, submitted, direction, held_side, sign):
    executor = _make_executor(model)

    def snapshot(volume, closeable):
        return UnifiedAccountAssets(
            available_cash=0,
            total_asset=100,
            market_value=50,
            positions=[
                Position(
                    symbol=executor.symbol,
                    direction=held_side,
                    volume=volume,
                    available_volume=closeable,
                    market_value=50,
                    avg_price=25,
                ),
            ],
        )

    executor.get_account_assets.side_effect = [snapshot(2, available), snapshot(1, 0)]
    executor.get_positions.side_effect = (
        [[(2, held_side)], [(2, held_side)], [(1, held_side)]]
        if (model == OrderParamModel.POSITION_SIDE)
        else [[(2, held_side)], [(1, held_side)]]
    )
    executor.get_current_volume.side_effect = [2 * sign, sign]
    tracker = _FakeTracker()

    orders = _submit(executor, tracker, direction, 5, target=-3 * sign, current=2 * sign)

    assert [order.volume for order in orders] == submitted
    assert all("position_side" in call.kwargs for call in executor.place_order.call_args_list)
    assert tracker.explicit_blocked_error == "当前可平数量为 0，跳过平仓"


@pytest.mark.parametrize("target", [-100, 100])
@pytest.mark.parametrize(
    ("model", "late", "bounds", "submitted"),
    [
        (OrderParamModel.DIRECTIONAL, False, None, [50, 50]),
        (OrderParamModel.OFFSET, False, (1, 25), [25, 25]),
        (OrderParamModel.DIRECTIONAL, True, None, [50, 70]),
        (OrderParamModel.OFFSET, True, None, [50]),
        (OrderParamModel.POSITION_SIDE, True, None, [50]),
    ],
)
def test_twap_does_not_resubmit_fills_missing_from_position(monkeypatch, target, model, late, bounds, submitted):
    from axile.executor.algorithms.core.base import AlgorithmInput
    from axile.executor.algorithms.defaults.twap.impl import TwapParams, twap
    from tests.fixtures.algorithm_fakes import ClockStub
    from tests.unit.executor.algorithms.test_order_tracker_and_single_maker_regressions import _SingleMakerExecutor

    clock = ClockStub()
    monkeypatch.setattr("axile.executor.algorithms.utils.clock._default_clock", clock)
    executor = _make_executor(model)
    executor.sleep_or_terminate.side_effect = clock.sleep
    executor.get_market_data.return_value = _SingleMakerExecutor().get_market_data()
    executor.get_pending_orders.return_value = []
    executor.get_order_volume_bounds.return_value = bounds
    executor.is_termination_requested.return_value = False
    place_order = executor.place_order.side_effect

    from axile.executor.models.unified_order import TradeRecord

    def fill(*args, **kwargs):
        order = place_order(*args, **kwargs)
        if late and executor.place_order.call_count == 1:
            trade = TradeRecord.create(trade_id="late", order_id=order.order_id, symbol=order.symbol, trade_volume=30)
            executor.get_min_notional.side_effect = lambda: executor.register_trade_callback.call_args.args[0](trade)
            return copy_data(order, update={"status": OrderStatus.CANCELED})
        return copy_data(order, update={"status": OrderStatus.FILLED, "filled_volume": order.volume})

    executor.place_order.side_effect = fill
    output = twap(
        executor,
        AlgorithmInput(executor.symbol, target, {}, params=TwapParams(total_duration=30, slices=2, max_wait_seconds=1)),
    )
    assert [order.volume for order in output.orders] == submitted
    assert output.position_confirmed is False


@pytest.mark.parametrize("algorithm", ["SINGLE-MAKER", "TWAP", "POV"])
@pytest.mark.parametrize("expire", [False, True])
def test_real_algorithm_split_keeps_pricing_evidence_during_refresh(monkeypatch, algorithm, expire):
    """追单刷新不能把旧拆单限价绑定到新报价，原证据过期时后腿必须阻断。"""
    from threading import Event

    from axile.executor.algorithms.core.base import AlgorithmInput
    from axile.executor.algorithms.defaults.pov.impl import PovParams
    from axile.executor.algorithms.defaults.single_maker.impl import SingleMakerParams
    from axile.executor.algorithms.defaults.twap.impl import TwapParams
    from axile.executor.algorithms.utils import clock as clock_module
    from axile.executor.execution_engine import ExecutionEngine
    from axile.executor.market_data_validation import MarketDataUnavailableError
    from axile.executor.models.unified_order import TradeRecord
    from tests.unit.executor.test_base_executor_symbol_dispatch import _assets, _price, _TestExecutor

    SYMBOL = "rb2612.SHFE"

    class Clock:
        now = 1_793_664_000.0

        def monotonic(self) -> float:
            """返回仿真计时值。"""
            return self.time()

        def time(self):
            return self.now

        def sleep(self, seconds):
            self.now += seconds

        def event_wait(self, event: Event, timeout=None):
            if not event.is_set():
                assert timeout is not None
                self.sleep(timeout)
            return event.is_set()

    class Executor(_TestExecutor):
        order_param_model = OrderParamModel.OFFSET

        def __init__(self):
            super().__init__()
            self.quote = _price(SYMBOL)
            self.submissions = []
            self.trades = []
            self.order_callbacks = []
            self.trade_callbacks = []
            self.price_callbacks = []

        def get_market_data(self, symbols):
            return {symbol: copy_data(self.quote, deep=True) for symbol in symbols}

        def register_order_callback(self, callback):
            self.order_callbacks.append(callback)

        def unregister_order_callback(self, callback):
            self.order_callbacks.remove(callback)

        def register_trade_callback(self, callback):
            self.trade_callbacks.append(callback)

        def unregister_trade_callback(self, callback):
            self.trade_callbacks.remove(callback)

        def register_price_callback(self, callback):
            self.price_callbacks.append(callback)
            callback(copy_data(self.quote, deep=True))

        def unregister_price_callback(self, callback):
            self.price_callbacks.remove(callback)

        def _place_order_impl(self, symbol, direction, order_type, volume, price=0, **kwargs):
            order = super()._place_order_impl(symbol, direction, order_type, volume, price, **kwargs)
            order.order_id = f"order-{len(self.submissions) + 1}"
            order.status = OrderStatus.FILLED
            order.filled_volume = volume
            order.avg_price = price
            self.submissions.append(order)
            self.position += volume if direction == OrderDirection.BUY else -volume
            trade = TradeRecord.create(
                trade_id=f"trade-{order.order_id}",
                symbol=symbol,
                order_id=order.order_id,
                trade_volume=volume,
                trade_price=price,
            )
            self.trades.append(trade)
            for callback in self.trade_callbacks:
                callback(trade)
            for callback in self.order_callbacks:
                callback(order)
            return order

        def _query_trades_impl(self, symbol, order_id):
            return [trade for trade in self.trades if trade.symbol == symbol and trade.order_id == order_id]

    clock = Clock()
    monkeypatch.setattr(clock_module, "_default_clock", clock)
    owner = Executor()
    owner.position = 2
    if expire:
        owner.quote.timestamp -= 9500
    monkeypatch.setattr(
        owner,
        "get_account_assets",
        lambda: _assets(
            positions=[
                (SYMBOL, abs(owner.position), PositionDirection.LONG if owner.position > 0 else PositionDirection.SHORT)
            ]
            if owner.position
            else []
        ),
    )
    session = ExecutionEngine(owner)._create_symbol_session(SYMBOL, None)
    original_quote = copy_data(owner.quote, deep=True)
    evidence = []
    place_order = session.place_order

    def observe_order(direction, order_type, volume, price=0, **kwargs):
        evidence.append((price, copy_data(kwargs.get("market_data"), deep=True)))
        return place_order(direction, order_type, volume, price, **kwargs)

    monkeypatch.setattr(session, "place_order", observe_order)
    wait = OrderTracker.wait_for_completion
    refreshed = False

    def refresh_after_first_leg(tracker, *args, **kwargs):
        nonlocal refreshed
        result = wait(tracker, *args, **kwargs)
        if not refreshed and owner.submissions:
            refreshed = True
            if expire:
                clock.now += 0.6
            owner.quote.bids[0] = (199, owner.quote.bids[0][1])
            owner.quote.asks[0] = (201, owner.quote.asks[0][1])
            owner.quote.timestamp = int(clock.now * 1000)
            assert tracker._rest_refresh_price(SYMBOL, clock.now) is not None
        return result

    monkeypatch.setattr(OrderTracker, "wait_for_completion", refresh_after_first_leg)
    params = {
        "SINGLE-MAKER": SingleMakerParams(max_wait_seconds=30, chase_enabled=True),
        "TWAP": TwapParams(total_duration=30, slices=1, max_wait_seconds=30),
        "POV": PovParams(participation_rate=1, interval_seconds=1, max_duration=1, complete_on_timeout=False),
    }[algorithm]
    result = ExecutionEngine(owner)._run_algorithm_with_session(
        session, algorithm, AlgorithmInput(SYMBOL, -3, {}, params=params)
    )

    assert refreshed
    assert len(evidence) >= 2
    assert evidence[0] == (original_quote.bids[0][0], original_quote)
    if algorithm == "SINGLE-MAKER":
        assert evidence[1][0] == evidence[1][1].bids[0][0] == 199
        assert len(owner.submissions) == 2
        assert result.reason_code is None
        return
    assert evidence[1] == evidence[0]
    if expire:
        assert len(owner.submissions) == 1
        assert result.reason_code == MarketDataUnavailableError.reason_code
    else:
        assert len(owner.submissions) == 2
        assert result.reason_code is result.reason_family is None


def _submit(executor, tracker, direction, volume, target, current, price=100.0):
    return submit_and_track_split_orders(
        executor,
        tracker,
        direction,
        OrderType.LIMIT,
        volume,
        price,
        target_volume=float(target),
        current_volume=float(current),
        leg_timeout_seconds=1.0,
    )


def test_passthrough_single_order_on_position_side_model() -> None:
    """POSITION_SIDE 模型:无反向持仓时单笔开仓."""
    executor = _make_executor(OrderParamModel.POSITION_SIDE)
    tracker = _FakeTracker()

    orders = _submit(executor, tracker, OrderDirection.BUY, 5, target=5, current=0)

    assert len(orders) == 1
    assert executor.place_order.call_count == 1
    executor.get_positions.assert_called_once()
    assert tracker.wait_calls == 0


def test_unknown_model_fails_loud() -> None:
    """UNKNOWN 模型:歧义即失败,拒绝猜测下单语义."""
    executor = _make_executor(OrderParamModel.UNKNOWN)
    tracker = _FakeTracker()

    with pytest.raises(RuntimeError, match="拒绝猜测下单语义"):
        _submit(executor, tracker, OrderDirection.BUY, 5, target=5, current=0)

    executor.place_order.assert_not_called()


def test_offset_model_pure_open_without_position() -> None:
    """OFFSET 模型:无反向持仓时单笔开仓,不带 position_side."""
    executor = _make_executor(OrderParamModel.OFFSET)
    executor.get_positions.return_value = []
    executor.get_current_volume.side_effect = [0.0, -5.0]
    tracker = _FakeTracker()

    orders = _submit(executor, tracker, OrderDirection.SELL, 5, target=-5, current=0)

    assert len(orders) == 1
    _, kwargs = executor.place_order.call_args
    assert "position_side" not in kwargs


def test_offset_model_exact_close_single_leg() -> None:
    """OFFSET 模型:下单量恰等于反向持仓,单笔平仓."""
    executor = _make_executor(OrderParamModel.OFFSET)
    executor.get_positions.return_value = [(2.0, PositionDirection.LONG)]
    executor.get_current_volume.side_effect = [2.0, 0.0]
    tracker = _FakeTracker()

    orders = _submit(executor, tracker, OrderDirection.SELL, 2, target=0, current=2)

    assert len(orders) == 1
    assert executor.place_order.call_args.args[2] == 2
    assert executor.place_order.call_args.kwargs["position_side"] == "LONG"


def test_offset_model_cross_zero_splits_close_then_open() -> None:
    """OFFSET 模型:穿零拆成先平后开两腿,逐腿门控."""
    executor = _make_executor(OrderParamModel.OFFSET)
    executor.get_positions.side_effect = [[(2.0, PositionDirection.LONG)], []]
    executor.get_current_volume.side_effect = [2.0, 0.0, -3.0]
    tracker = _FakeTracker()

    orders = _submit(executor, tracker, OrderDirection.SELL, 5, target=-3, current=2)

    assert [call.args[2] for call in executor.place_order.call_args_list] == [2, 3]
    assert executor.place_order.call_args_list[0].kwargs["position_side"] == "LONG"
    assert "position_side" not in executor.place_order.call_args_list[1].kwargs
    assert tracker.wait_calls == 2
    assert len(orders) == 2


def test_offset_model_partial_fill_self_heals() -> None:
    """OFFSET 模型:平仓腿部分成交后,按复核持仓继续补平再开仓."""
    executor = _make_executor(OrderParamModel.OFFSET)
    executor.get_positions.side_effect = [[(2.0, PositionDirection.LONG)], [(1.0, PositionDirection.LONG)], []]
    executor.get_current_volume.side_effect = [2.0, 1.0, 0.0, -3.0]
    tracker = _FakeTracker()

    orders = _submit(executor, tracker, OrderDirection.SELL, 5, target=-3, current=2)

    volumes = [call.args[2] for call in executor.place_order.call_args_list]
    assert volumes == [2, 1, 3]
    sides = ["position_side" in call.kwargs for call in executor.place_order.call_args_list]
    assert sides == [True, True, False]
    assert len(orders) == 3


def test_offset_model_close_leg_skipped_blocks_open_leg() -> None:
    """OFFSET 模型:平仓腿不可执行时绝不补开仓腿(防锁仓门)."""
    from axile.executor.algorithms.exceptions import SubMinQuantityError

    executor = _make_executor(OrderParamModel.OFFSET)
    executor.get_positions.return_value = [(2.0, PositionDirection.LONG)]
    executor.place_order.side_effect = SubMinQuantityError("碎量")
    executor.get_current_volume.return_value = 2.0
    tracker = _FakeTracker()

    orders = _submit(executor, tracker, OrderDirection.SELL, 5, target=-3, current=2)

    assert orders == []
    assert executor.place_order.call_count == 1
    assert tracker.wait_calls == 0


def test_offset_model_open_leg_chunked_by_volume_bounds() -> None:
    """OFFSET 模型:开仓腿超单笔上限时按上限分段."""
    executor = _make_executor(OrderParamModel.OFFSET)
    executor.get_positions.return_value = []
    executor.get_current_volume.side_effect = [0.0, -5.0]
    executor.get_order_volume_bounds.return_value = (1, 2)
    tracker = _FakeTracker()

    orders = _submit(executor, tracker, OrderDirection.SELL, 5, target=-5, current=0)

    assert [call.args[2] for call in executor.place_order.call_args_list] == [2, 2, 1]
    assert len(orders) == 3


def test_determine_close_intent_reports_opposite_volume() -> None:
    """determine_close_intent 返回可平反向持仓量供拆单使用."""
    executor = _make_executor(OrderParamModel.OFFSET)
    executor.get_positions.return_value = [(2.0, PositionDirection.LONG), (1.0, PositionDirection.SHORT)]

    intent = determine_close_intent(executor, OrderDirection.SELL, _ASSETS)

    assert intent.kwargs == {"position_side": "LONG"}
    assert intent.opposite_volume == 2.0


@pytest.mark.parametrize("model", [OrderParamModel.OFFSET, OrderParamModel.POSITION_SIDE])
@pytest.mark.parametrize("sign", [1, -1])
def test_split_respects_slice_budget_across_zero(model, sign) -> None:
    executor = _make_executor(model)
    direction = OrderDirection.BUY if sign == 1 else OrderDirection.SELL
    opposite = PositionDirection.SHORT if sign == 1 else PositionDirection.LONG
    executor.get_positions.side_effect = (
        [
            [(2.0, opposite)],
            [(2.0, opposite)],
            [],
        ]
        if model is OrderParamModel.POSITION_SIDE
        else [[(2.0, opposite)], []]
    )
    executor.get_current_volume.side_effect = [-sign * 2.0, 0.0, sign * 1.0]

    _submit(executor, _FakeTracker(), direction, 3, target=sign * 10, current=-sign * 2)

    assert [call.args[2] for call in executor.place_order.call_args_list] == [2, 1]
    assert executor.place_order.call_args_list[0].kwargs["position_side"] == ("SHORT" if sign == 1 else "LONG")
    assert "position_side" not in executor.place_order.call_args_list[1].kwargs


def test_offset_pure_open_stops_at_slice_target() -> None:
    executor = _make_executor(OrderParamModel.OFFSET)
    executor.get_positions.return_value = []
    executor.get_current_volume.side_effect = [0.0, 2.0]

    _submit(executor, _FakeTracker(), OrderDirection.BUY, 2, target=10, current=0)

    assert [call.args[2] for call in executor.place_order.call_args_list] == [2]


@pytest.mark.parametrize(
    "direction, position, current, side",
    [
        (OrderDirection.SELL, PositionDirection.LONG, 2, "LONG"),
        (OrderDirection.BUY, PositionDirection.SHORT, -2, "SHORT"),
    ],
)
def test_position_side_close_preserves_side(direction, position, current, side) -> None:
    executor = _make_executor(OrderParamModel.POSITION_SIDE)
    executor.get_positions.return_value = [(2.0, position)]
    executor.get_current_volume.return_value = float(current)

    _submit(executor, _FakeTracker(), direction, 2, target=0, current=current)

    assert executor.place_order.call_count == 1
    assert executor.place_order.call_args.kwargs["position_side"] == side


@pytest.mark.parametrize("model", [OrderParamModel.OFFSET, OrderParamModel.POSITION_SIDE])
def test_timeout_stops_split_and_blocks_next_slice_until_terminal(monkeypatch, model) -> None:
    executor = _make_executor(model)
    executor.get_positions.return_value = [(2.0, PositionDirection.LONG)]
    executor.get_current_volume.return_value = 2.0
    tracker = OrderTracker(executor=executor)
    # 撤单请求已受理，但订单回报尚未到达：保留真实 tracker 的 pending 状态。
    executor.get_account_assets.return_value = _ASSETS
    executor.get_pending_orders.side_effect = lambda: list(tracker.pending_orders.values())
    executor.cancel_order.return_value = True
    wait_for_completion = tracker.wait_for_completion
    monkeypatch.setattr(tracker, "wait_for_completion", lambda timeout: wait_for_completion(timeout=0))

    with pytest.raises(RuntimeError, match="订单终态尚未确认"):
        _submit(executor, tracker, OrderDirection.SELL, 5, target=-3, current=2)

    orders = list(tracker.pending_orders.values())
    assert len(orders) == 1
    assert executor.place_order.call_count == 1
    executor.cancel_order.assert_called_once_with(orders[0].order_id)
    # 超时收尾只核对委托，资产查询来自拆单报单前。
    assert executor.get_account_assets.call_count == 1
    with pytest.raises(RuntimeError, match="旧单尚未确认终态"):
        _submit(executor, tracker, OrderDirection.SELL, 5, target=-3, current=2)
    assert executor.place_order.call_count == 1

    tracker.on_order_update(copy_data(orders[0], update={"status": OrderStatus.CANCELED}))
    tracker.assert_ready_for_submission()


@pytest.mark.parametrize("elapsed, expected_volumes, expected_waits", [(0.4, [2, 3], [1, 0.6]), (1.0, [2], [1])])
def test_split_legs_share_deadline(monkeypatch, elapsed, expected_volumes, expected_waits) -> None:
    from axile.executor.algorithms.utils import order_helper

    now = [0.0]
    clock = MagicMock()
    clock.time.side_effect = lambda: now[0]
    monkeypatch.setattr(order_helper, "get_default_clock", lambda: clock)
    executor = _make_executor(OrderParamModel.OFFSET)
    executor.get_positions.side_effect = [[(2.0, PositionDirection.LONG)], []]
    executor.get_current_volume.side_effect = [2.0, 0.0, -3.0]
    waits = []

    class Tracker(_FakeTracker):
        def wait_for_completion(self, timeout=None):
            waits.append(timeout)
            now[0] += elapsed
            return True

    _submit(executor, Tracker(), OrderDirection.SELL, 5, target=-3, current=2)

    assert [call.args[2] for call in executor.place_order.call_args_list] == expected_volumes
    assert waits == pytest.approx(expected_waits)


@pytest.mark.parametrize("callback_first", [False, True])
def test_failed_terminal_checkpoint_blocks_the_next_slice(callback_first):
    executor = _make_executor(OrderParamModel.DIRECTIONAL)
    executor.has_audit_sink = True
    executor.audit_context = {"execution_id": "split"}
    tracker = OrderTracker(executor=executor, start_volume=0)
    order = _submit(executor, tracker, OrderDirection.BUY, 2, target=2, current=0)[0]
    terminal = copy_data(order, update={"status": OrderStatus.CANCELED})
    executor.get_pending_orders.return_value = []
    executor.reconcile_terminal_order.return_value = terminal
    executor.emit_audit_event.return_value = False
    if callback_first:
        tracker.on_order_update(terminal)

    with pytest.raises(RuntimeError, match="待核对仓位保存失败"):
        _submit(executor, tracker, OrderDirection.BUY, 2, target=2, current=0)
    assert executor.place_order.call_count == 1


def test_submission_gate_reconciles_missing_cancel_callback() -> None:
    executor = _make_executor(OrderParamModel.DIRECTIONAL)
    tracker = OrderTracker(executor=executor)
    order = _submit(executor, tracker, OrderDirection.BUY, 2, target=2, current=0)[0]
    executor.get_pending_orders.return_value = []
    executor.reconcile_terminal_order.return_value = copy_data(order, update={"status": OrderStatus.CANCELED})

    tracker.assert_ready_for_submission()

    executor.reconcile_terminal_order.assert_called_once_with("rb2610", order.order_id)
    assert tracker.get_pending_count() == 0
    _submit(executor, tracker, OrderDirection.BUY, 2, target=2, current=0)
    assert executor.place_order.call_count == 2


@pytest.mark.parametrize("query_fails", [False, True])
def test_submission_gate_requires_confirmed_terminal(query_fails) -> None:
    executor = _make_executor(OrderParamModel.DIRECTIONAL)
    tracker = OrderTracker(executor=executor)
    _submit(executor, tracker, OrderDirection.BUY, 2, target=2, current=0)
    executor.get_pending_orders.return_value = []
    executor.reconcile_terminal_order.return_value = None
    if query_fails:
        executor.get_pending_orders.side_effect = RuntimeError("query failed")

    with pytest.raises(RuntimeError, match="旧单尚未确认终态"):
        _submit(executor, tracker, OrderDirection.BUY, 2, target=2, current=0)

    assert executor.place_order.call_count == 1


@pytest.mark.parametrize("filled", [1.0, 2.0])
def test_reconciled_fill_reduces_next_slice_quantity(filled) -> None:
    executor = _make_executor(OrderParamModel.DIRECTIONAL)
    tracker = OrderTracker(executor=executor)
    order = _submit(executor, tracker, OrderDirection.BUY, 2, target=2, current=0)[0]
    executor.get_pending_orders.return_value = []
    executor.reconcile_terminal_order.return_value = copy_data(
        order, update={"status": OrderStatus.CANCELED, "filled_volume": filled}
    )
    executor.get_account_assets.return_value = _ASSETS
    executor.get_current_volume.return_value = filled

    orders = _submit(executor, tracker, OrderDirection.BUY, 2, target=2, current=0)

    assert sum(order.volume for order in orders) == 2 - filled
    assert executor.get_account_assets.call_count == 2


@pytest.mark.parametrize("chase_enabled", [False, True])
def test_subsecond_wait_stops_at_deadline_without_chasing(monkeypatch, chase_enabled) -> None:
    from tests.fixtures.algorithm_fakes import ClockStub

    executor = _make_executor(OrderParamModel.DIRECTIONAL)
    clock = ClockStub()
    tracker = OrderTracker(executor=executor, clock=clock, chase_config=ChaseConfig() if chase_enabled else None)
    order = _submit(executor, tracker, OrderDirection.BUY, 2, target=2, current=0)[0]
    executor.get_pending_orders.return_value = [order]
    executor.get_account_assets.return_value = _ASSETS
    executor.cancel_order.return_value = True
    chase = MagicMock()
    fallback = MagicMock()
    monkeypatch.setattr(tracker, "_check_and_chase", chase)
    monkeypatch.setattr(tracker, "_fallback_to_market_order", fallback)

    with pytest.raises(RuntimeError, match="订单终态尚未确认"):
        tracker.wait_for_completion(timeout=0.2)

    assert clock.time() == pytest.approx(0.2)
    chase.assert_not_called()
    fallback.assert_not_called()
    executor.cancel_order.assert_called_once_with(order.order_id)


@pytest.mark.parametrize("model", [OrderParamModel.OFFSET, OrderParamModel.POSITION_SIDE, OrderParamModel.DIRECTIONAL])
@pytest.mark.parametrize("sign", [1, -1])
@pytest.mark.parametrize("arrival", ["callback", "query"])
def test_final_fill_before_gate_always_refreshes_slice(model, sign, arrival) -> None:
    executor = _make_executor(model)
    tracker = OrderTracker(executor=executor)
    direction = OrderDirection.BUY if sign == 1 else OrderDirection.SELL
    old_order = executor.place_order(direction, OrderType.LIMIT, 2, 100)
    tracker.add_order(old_order)
    terminal = copy_data(old_order, update={"status": OrderStatus.CANCELED, "filled_volume": 1.0})
    executor.get_pending_orders.return_value = []
    executor.reconcile_terminal_order.return_value = terminal
    if arrival == "callback":
        # 调用方先取了 current=0 的快照，旧单随后部分成交并确认撤销。
        tracker.on_order_update(terminal)
    live_volume = [float(sign)]
    executor.get_current_volume.side_effect = lambda _: live_volume[0]
    executor.get_positions.return_value = []
    place = executor.place_order.side_effect

    def fill_new_order(*args, **kwargs):
        order = place(*args, **kwargs)
        live_volume[0] += sign * order.volume
        tracker.on_order_update(copy_data(order, update={"status": OrderStatus.FILLED, "filled_volume": order.volume}))
        return order

    executor.place_order.side_effect = fill_new_order

    orders = _submit(executor, tracker, direction, 2, target=sign * 2, current=0)

    assert [order.volume for order in orders] == [1.0]
    assert live_volume[0] == sign * 2


@pytest.mark.parametrize("model", [OrderParamModel.OFFSET, OrderParamModel.POSITION_SIDE, OrderParamModel.DIRECTIONAL])
def test_slow_snapshot_cannot_submit_after_deadline(monkeypatch, model) -> None:
    from axile.executor.algorithms.utils import order_helper
    from tests.fixtures.algorithm_fakes import ClockStub

    clock = ClockStub()
    monkeypatch.setattr(order_helper, "get_default_clock", lambda: clock)
    executor = _make_executor(model)

    def slow_snapshot():
        clock.sleep(2)
        return _ASSETS

    executor.get_account_assets.side_effect = slow_snapshot

    assert _submit(executor, _FakeTracker(), OrderDirection.BUY, 2, target=2, current=0) == []
    executor.place_order.assert_not_called()


def test_chunk_submission_stops_when_budget_expires(monkeypatch) -> None:
    from axile.executor.algorithms.utils import order_helper
    from tests.fixtures.algorithm_fakes import ClockStub

    clock = ClockStub()
    monkeypatch.setattr(order_helper, "get_default_clock", lambda: clock)
    executor = _make_executor(OrderParamModel.OFFSET)
    executor.get_positions.return_value = []
    executor.get_order_volume_bounds.return_value = (1, 1)
    place = executor.place_order.side_effect

    def slow_place(*args, **kwargs):
        clock.sleep(0.6)
        return place(*args, **kwargs)

    executor.place_order.side_effect = slow_place

    orders = _submit(executor, _FakeTracker(), OrderDirection.BUY, 3, target=3, current=0)

    assert [order.volume for order in orders] == [1, 1]
    assert executor.place_order.call_count == 2


@pytest.mark.parametrize("direction,side,sign", [(OrderDirection.SELL, "LONG", 1), (OrderDirection.BUY, "SHORT", -1)])
def test_mixed_today_yesterday_close_before_crossing_zero(direction, side, sign):
    from axile.executor.futures_order_intent import plan_futures_close_orders
    from tests.unit.executor.test_futures_order_intent import _assets

    executor = _make_executor(OrderParamModel.OFFSET)
    assets = _assets("rb2610", side, 3, 2)
    executor.get_account_assets.return_value = assets
    executor.get_current_volume.side_effect = [sign * 5, 0, -sign * 2]
    pos_dir = PositionDirection.LONG if side == "LONG" else PositionDirection.SHORT
    executor.get_positions.side_effect = [[(5, pos_dir)], []]
    executor.get_order_volume_bounds.return_value = (1, 2)
    executor.plan_close_orders = lambda d, v, a: plan_futures_close_orders("rb2610", d, v, a, "SHFE")
    tracker = _FakeTracker()

    orders = _submit(executor, tracker, direction, 7, target=-sign * 2, current=sign * 5)

    calls = executor.place_order.call_args_list
    assert [c.args[2] for c in calls] == [2, 2, 1, 2]
    assert [c.kwargs.get("offset_flag") for c in calls] == ["close_yesterday", "close_today", "close_today", None]
    assert len(orders) == 4
    assert tracker.wait_calls == 2


def test_offset_chunks_honor_user_limit_from_trade_rule():
    executor = _make_executor(OrderParamModel.OFFSET)
    executor.get_positions.return_value = []
    executor.get_current_volume.side_effect = [0, 5]
    executor.get_order_volume_bounds.side_effect = lambda order_type, trade_rule=None: (
        1,
        (trade_rule or {}).get("max_single_order_size"),
    )
    tracker = _FakeTracker()
    orders = submit_and_track_split_orders(
        executor,
        tracker,
        OrderDirection.BUY,
        OrderType.LIMIT,
        5,
        3200,
        target_volume=5,
        current_volume=0,
        trade_rule={"max_single_order_size": 2},
    )
    assert [order.volume for order in orders] == [2, 2, 1]


@pytest.mark.parametrize("bounds", [None, (None, None), (0.01, 2)])
def test_fractional_quantity_is_preserved_without_integer_lot_bounds(bounds):
    executor = _make_executor(OrderParamModel.OFFSET)
    executor.get_positions.return_value = []
    executor.get_current_volume.side_effect = [0, 0.5]
    executor.get_order_volume_bounds.return_value = bounds
    orders = _submit(executor, _FakeTracker(), OrderDirection.BUY, 0.5, target=0.5, current=0)
    assert [order.volume for order in orders] == [0.5]


@pytest.mark.parametrize("remaining", [0, 1, 2])
def test_directional_single_maker_prices_close_and_open_separately(remaining):
    from axile.executor.algorithms.defaults.single_maker.impl import SingleMakerParams, _price_leg

    executor = _make_executor(OrderParamModel.DIRECTIONAL)
    executor.get_market_data.return_value = UnifiedPriceData(
        symbol=executor.symbol, last_price=100, bids=[(99, 1)], asks=[(101, 1)], volume=0, timestamp=1, update_time=""
    )
    executor.get_current_volume.side_effect = [2.0, float(remaining), 0.0]
    tracker = _FakeTracker()
    params = SingleMakerParams(close_order_type="MARKET", open_order_type="LIMIT")

    submit_and_track_split_orders(
        executor,
        tracker,
        OrderDirection.SELL,
        OrderType.LIMIT,
        5,
        0,
        -3,
        2,
        pricing=lambda closing: _price_leg(executor, OrderDirection.SELL, params, "ACTIVE", closing),
    )

    expected = [(OrderType.MARKET, 2, 0)]
    if remaining == 1:
        expected.append((OrderType.MARKET, 1, 0))
    if remaining < 2:
        expected.append((OrderType.LIMIT, 3, 99))
    assert [call.args[1:4] for call in executor.place_order.call_args_list] == expected
    assert tracker.wait_calls == len(expected)
    assert [kwargs["chase_enabled"] for _, kwargs in tracker.orders] == [
        order_type == OrderType.LIMIT for order_type, _, _ in expected
    ]

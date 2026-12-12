"""跨执行仅使用原生审计库和柜台快照，执行器每轮重建。"""

from dataclasses import replace
from math import copysign
from types import SimpleNamespace

import pytest

from axile.common.serialization import to_payload
from axile.domain.execution import ExecutionEventType
from axile.executor.algorithms.core.base import get_algorithm_metadata
from axile.executor.constants.order_status import OrderStatus
from axile.executor.execution_engine import ExecutionEngine
from axile.executor.execution_session import ExecutionSession
from axile.executor.models.execution_result import ExecutionStatus
from axile.executor.models.unified_account_assets import PositionDirection
from axile.executor.models.unified_input import UnifiedStandardInput
from axile.executor.models.unified_order import OrderDirection, UnifiedOrder
from axile.server.execution_audit import build_execution_event
from tests.conftest import native_store_call
from tests.unit.executor.test_base_executor_symbol_dispatch import _assets, _price, _resting_order, _TestExecutor
from tests.unit.server._business_facts_test_support import persist_result, seed_account

SYMBOL = "rb2610"
METHOD = "PERSISTENT-MAKER"


def _cancel(state, symbol, key):
    state.canceled.append(key)
    if getattr(state, "fail_cancel", False):
        return False
    order = state.orders[key]
    state.orders[key] = replace(order, status=OrderStatus.CANCELED, filled_volume=order.filled_volume + state.late_fill)
    delta = state.late_fill if order.direction == OrderDirection.BUY else -state.late_fill
    if symbol == SYMBOL:
        state.position += delta
    else:
        state.silver += delta
    state.late_fill = 0
    return True


@pytest.fixture
def market(native_database):
    seed_account(native_database)
    state = SimpleNamespace(silver=0, position=0, orders={}, canceled=[], round=0, quote=_price(SYMBOL), late_fill=0)

    def append_event(**kwargs):
        if kwargs["event_type"] == ExecutionEventType.POSITION_CHECKPOINT and getattr(state, "fail_checkpoint", False):
            return False
        event = build_execution_event(**kwargs)
        return native_store_call(native_database, "append_execution_event", to_payload(event, mode="json"))

    def place(symbol, direction, order_type, volume, price, **kwargs):
        state.last_params = kwargs
        key = str(len(state.orders) + 1)
        order = UnifiedOrder(
            order_id=key,
            symbol=symbol,
            direction=direction,
            order_type=order_type,
            volume=volume,
            price=price,
            status=OrderStatus.SUBMITTED,
        )
        if getattr(state, "fill", False) or symbol != SYMBOL or key == getattr(state, "fill_key", None):
            order = replace(order, status=OrderStatus.FILLED, filled_volume=volume)
            if symbol == SYMBOL:
                state.position += volume if direction == OrderDirection.BUY else -volume
            else:
                state.silver += volume if direction == OrderDirection.BUY else -volume
        state.orders[key] = order
        return order

    def assets():
        limit = getattr(state, "reported_limit", abs(state.position))
        position = copysign(min(abs(state.position), limit), state.position)
        side = PositionDirection.LONG if position >= 0 else PositionDirection.SHORT
        positions = [(SYMBOL, position, side)] if position else []
        if state.silver:
            positions.append(("ag2612", state.silver, PositionDirection.LONG))
        return _assets(total_asset=100000, positions=positions)

    def read(op):
        return native_store_call(native_database, "execution_read", {"op": op, "account_id": 1})

    def run(target, method=METHOD, *, mixed=False, clear=False, result_symbol=SYMBOL):
        state.round += 1
        context = {"account_id": 1, "algorithm": method, "execution_id": f"round-{state.round}"}
        if clear:
            context["execution_kind"] = "clear_positions"
        owner = _TestExecutor()
        owner.account_orders.replace(getattr(state, "cached", []), owner.account_orders.begin_sync())
        owner.set_audit_sink(SimpleNamespace(append_event=append_event, append_artifact=lambda **kw: True))
        owner.set_audit_context(context)
        owner.get_account_assets = assets
        owner.get_market_data = lambda symbols: {s: state.quote if s == SYMBOL else _price(s) for s in symbols}

        def pending(symbol):
            state.queries += 1
            return [o for o in state.orders.values() if o.is_active()]

        state.queries = 0
        owner._get_pending_orders_impl = pending
        owner._place_order_impl = place
        owner._query_trades_impl = lambda *args: []
        owner.cancel_order = lambda symbol, key: _cancel(state, symbol, key)
        owner.reconcile_terminal_order = lambda symbol, key: (
            state.orders[key] if state.orders[key].is_completed() else None
        )
        request = UnifiedStandardInput(
            channel_type=owner.channel_type,
            account_config=owner.account_config,
            target_mode="quantity",
            curr_target={SYMBOL: target, **({"ag2612": 1} if mixed else {})},
            algorithm={"method": method},
            symbol_algorithms={"ag2612": {"method": "SINGLE-MAKER"}} if mixed else {},
            extra={
                "audit": context,
                "close_all_positions": clear,
                "pending_order_terminals": read("pending_order_terminals"),
                "pending_positions": {**read("pending_positions"), **getattr(state, "pending_positions", {})},
            },
        )
        output = ExecutionEngine(owner).run(request)
        state.results = output.symbol_results
        persist_result(native_database, to_payload(output, mode="json"), execution_id=context["execution_id"])
        return state.results[result_symbol]

    state.run = run
    state.read = read
    return state


@pytest.mark.parametrize("sign", [1, -1])
def test_cancel_and_replace_even_at_same_price(market, sign):
    assert get_algorithm_metadata(METHOD).func.__module__ == "axile.executor.algorithms.defaults.persistent_maker.impl"
    first = market.run(sign * 10)
    assert first.reason_code == "COMMON.ORDER.RESTING", first
    assert first.status == ExecutionStatus.PARTIAL
    old = market.orders["1"]
    assert old.direction == (OrderDirection.BUY if sign > 0 else OrderDirection.SELL)
    assert old.price == 100 - sign
    market.position = sign * 3
    market.orders["1"] = replace(old, filled_volume=3, status=OrderStatus.PARTIALLY_FILLED)
    for index, target in enumerate((10, 15, 12), start=1):
        result = market.run(sign * target)
        assert [o.volume for o in result.orders] == [target - 3]
        assert market.canceled[-1] == str(index)
    assert market.canceled == ["1", "2", "3"]
    assert len(market.read("pending_order_terminals")) == 1


def test_account_position_block_cancels_old_order(market):
    market.run(10)
    market.pending_positions = {"ag2612": 1}
    blocked = market.run(10, mixed=True, result_symbol="ag2612")
    assert blocked.reason_code == "COMMON.POSITION.UNCONFIRMED"
    assert market.canceled == ["1"]
    assert not market.orders["1"].is_active()


def test_noop_cancel_fill_replans_from_confirmed_position(market):
    market.run(10)
    market.late_fill = 3
    result = market.run(0)
    assert market.canceled == ["1"] and market.queries == 1
    assert [(o.direction, o.volume) for o in result.orders] == [(OrderDirection.SELL, 3)]


def test_single_maker_noop_blocks_until_cancel_fill_is_visible(market):
    market.orders["old"] = _resting_order(SYMBOL, "old")
    market.cached = [market.orders["old"]]
    market.late_fill = 1
    market.reported_limit = 0
    result = market.run(0, method="SINGLE-MAKER")
    assert market.canceled == ["old"] and market.queries == 1
    assert result.status == ExecutionStatus.BLOCKED and not result.orders


def test_mixed_methods_and_algorithm_switch(market):
    market.run(10)
    renewed = market.run(10, mixed=True)
    assert market.canceled == ["1"]
    assert renewed.orders[0].price == 99
    assert market.results["ag2612"].orders[0].price == 101
    market.fill = True
    switched = market.run(10, method="SINGLE-MAKER", mixed=True)
    assert market.canceled == ["1", renewed.orders[0].order_id]
    assert switched.status == ExecutionStatus.SUCCEEDED
    assert switched.orders[0].price == 101


@pytest.mark.parametrize("clear", [True, False])
def test_target_withdrawn_cancels_without_dispatch(market, clear):
    market.run(10)
    market.orders["other"] = replace(market.orders["1"], symbol="ag2612", order_id="other")
    market.orders["same"] = replace(market.orders["1"], order_id="same")
    market.run(0, clear=clear)
    assert market.canceled == ["1", "other", "same"] and market.queries == 1
    assert not market.read("pending_order_terminals")


def test_late_fill_during_cancel_and_reduction(market):
    market.run(10)
    market.late_fill = 3
    market.quote = replace(market.quote, bids=[(98.0, 1)])
    replacement = market.run(10)
    assert [(o.price, o.volume) for o in replacement.orders] == [(98, 7)]
    market.late_fill = 0
    market.fill = True
    close = market.run(1)
    assert market.canceled == ["1", "2"]
    assert close.status == ExecutionStatus.SUCCEEDED
    assert [(o.direction, o.volume) for o in close.orders] == [(OrderDirection.SELL, 2)]


def test_unconfirmed_cancel_prevents_replacement(market):
    market.run(10)
    market.fail_cancel = True
    with pytest.raises(RuntimeError, match="旧委托尚未确认结束"):
        market.run(-5)
    assert list(market.orders) == ["1"]


def test_fill_between_rounds_and_later_new_target(market):
    market.run(10)
    market.position = 10
    market.orders["1"] = replace(market.orders["1"], status=OrderStatus.FILLED, filled_volume=10)
    assert market.run(10).status == ExecutionStatus.NOOP
    assert not market.read("pending_order_terminals")
    assert [o.volume for o in market.run(15).orders] == [5]
    assert not market.canceled


def test_resize_late_fill_then_immediate_fill_with_lagging_position(market):
    market.run(10)
    market.late_fill = 10
    market.fill = True
    market.reported_limit = 10
    added = market.run(15)
    assert market.canceled == ["1"]
    assert [(o.volume, o.filled_volume) for o in added.orders] == [(5, 5)]
    assert market.position == 15
    assert market.read("pending_positions") == {SYMBOL: 15}
    assert market.run(15).status == ExecutionStatus.BLOCKED
    assert list(market.orders) == ["1", "2"]
    del market.reported_limit
    assert market.run(15).status == ExecutionStatus.NOOP


def test_split_keeps_remainder_until_next_round(market, monkeypatch):
    monkeypatch.setattr(ExecutionSession, "get_order_volume_bounds", lambda *args: (1, 5))
    market.fill_key = "1"
    result = market.run(10)
    assert result.reason_code == "COMMON.ORDER.RESTING"
    assert [(order.price, order.volume) for order in result.orders] == [(99, 5), (99, 5)]
    assert not market.canceled
    assert [o.volume for o in market.run(10).orders] == [5]
    assert market.canceled == ["2"]


def test_reversal_closes_before_resting_open(market):
    market.position = 4
    market.fill_key = "1"
    result = market.run(-2)
    assert [(o.price, o.volume) for o in result.orders] == [(101, 4), (101, 2)]
    assert market.position == 0 and market.orders["2"].is_active()
    market.late_fill = 1
    assert [o.volume for o in market.run(-2).orders] == [1]
    assert market.position == -1 and market.canceled == ["2"]


def test_failed_checkpoint_cancels_replacement(market):
    market.run(10)
    market.fail_checkpoint = True
    failed = market.run(15)
    assert failed.status == ExecutionStatus.FAILED
    assert market.canceled == ["1", "2"]
    assert not any(o.is_active() for o in market.orders.values())


@pytest.mark.parametrize("status", [OrderStatus.UNKNOWN, OrderStatus.PARTIALLY_FILLED, OrderStatus.FILLED])
def test_unconfirmed_orders_and_positions_use_existing_account_block(market, status):
    market.run(10)
    filled = {OrderStatus.UNKNOWN: 0, OrderStatus.PARTIALLY_FILLED: 3, OrderStatus.FILLED: 10}[status]
    market.orders["1"] = replace(market.orders["1"], status=status, filled_volume=filled)
    market.silver = 2
    blocked = market.run(10, mixed=True)
    assert blocked.status == ExecutionStatus.BLOCKED
    assert market.silver == 2 and list(market.orders) == ["1"]
    if not filled:
        market.orders["1"] = replace(market.orders["1"], status=OrderStatus.CANCELED)
    market.position = filled
    resumed = market.run(10, mixed=True)
    assert market.silver == 1
    assert [o.volume for o in resumed.orders] == ([10 - filled] if filled < 10 else [])


@pytest.mark.parametrize("sign", [1, -1])
def test_late_cancel_fill_waits_for_position_before_opening(market, sign):
    market.run(sign * 10)
    market.late_fill = 3
    market.reported_limit = 0
    for _ in range(2):
        result = market.run(sign * 12, mixed=True)
        assert result.status == ExecutionStatus.BLOCKED
        assert result.expected_volume == sign * 3
        assert market.silver == 0
    del market.reported_limit
    resumed = market.run(sign * 12, mixed=True)
    assert [order.volume for order in resumed.orders] == [9]
    assert market.silver == 1 and market.canceled == ["1"]


def test_target_already_met_removes_remainder(market):
    market.run(10)
    market.position = 3
    market.orders["1"] = replace(market.orders["1"], filled_volume=3, status=OrderStatus.PARTIALLY_FILLED)
    assert market.run(3, method="SINGLE-MAKER").status == ExecutionStatus.NOOP
    assert market.canceled == ["1"] and len(market.orders) == 1


def test_single_maker_has_no_extra_queries_or_early_cancel(market):
    market.fill = True
    market.run(2, method="SINGLE-MAKER")
    assert market.queries == 1
    market.run(2, method="SINGLE-MAKER")
    assert market.queries == 0


def test_cannot_leave_order_without_audit(market, monkeypatch):
    monkeypatch.setattr(ExecutionSession, "has_audit_sink", False)
    assert market.run(10).status == ExecutionStatus.BLOCKED
    assert not market.orders


@pytest.mark.parametrize("sign", [1, -1])
def test_reduce_then_close_rests_until_next_round(market, sign):
    market.position = 5 * sign
    reduced = market.run(2 * sign)
    assert reduced.reason_code == "COMMON.ORDER.RESTING"
    assert [(o.price, o.volume) for o in reduced.orders] == [(100 + sign, 3)]
    assert market.last_params["position_side"] == ("LONG" if sign > 0 else "SHORT")
    assert market.last_params.get("offset_flag") != "open"
    market.late_fill = 2
    closed = market.run(0)
    assert closed.reason_code == "COMMON.ORDER.RESTING"
    assert [(o.price, o.volume) for o in closed.orders] == [(100 + sign, 3)]
    assert market.canceled == ["1"]
    market.late_fill = 3
    assert market.run(0).status == ExecutionStatus.NOOP
    assert market.canceled == ["1", "2"] and market.position == 0


def test_resting_reduction_blocks_reverse_and_other_open(market):
    market.position = 4
    market.run(-2, mixed=True)
    assert [(o.price, o.volume) for o in market.orders.values()] == [(101, 4)]
    assert market.results["ag2612"].status == ExecutionStatus.BLOCKED
    market.late_fill = 4
    assert [o.volume for o in market.run(-2).orders] == [2]
    assert market.canceled == ["1"]


def test_emergency_clear_uses_opposite_price(market):
    market.position = 3
    market.fill = True
    assert market.run(0, clear=True).orders[0].price == 99
    assert market.position == 0


def test_mixed_today_and_yesterday_rests_both_orders(market, monkeypatch):
    market.position = 3
    plan = [(1, {"offset_flag": "close_yesterday"}), (2, {"offset_flag": "close_today"})]
    monkeypatch.setattr(ExecutionSession, "plan_close_orders", lambda *args: plan)
    result = market.run(0)
    assert [(o.volume, o.price) for o in result.orders] == [(1, 101), (2, 101)]
    assert not market.canceled
    assert market.run(3).status == ExecutionStatus.NOOP
    assert market.canceled == ["1", "2"]

"""账户撤单前后的成交必须跨执行器重启核对。"""

from dataclasses import replace
from types import SimpleNamespace

import pytest

from axile.common.serialization import to_payload
from axile.domain.execution import ExecutionEventType
from axile.executor.constants.order_status import OrderStatus
from axile.executor.execution_engine import ExecutionEngine
from axile.executor.models.execution_result import ExecutionStatus
from axile.executor.models.unified_account_assets import PositionDirection
from axile.executor.models.unified_input import UnifiedStandardInput
from axile.server.execution_audit import build_execution_event
from tests.conftest import native_store_call
from tests.unit.executor.test_base_executor_symbol_dispatch import _assets, _resting_order, _TestExecutor
from tests.unit.server._business_facts_test_support import seed_account


def _configure_history(owner, case, orders):
    if case == "history":
        owner._query_recent_orders_impl = lambda _symbol: list(orders.values())


@pytest.fixture
def market(native_database, case):
    seed_account(native_database)
    symbol = "ag2612"
    volume = {"full": 2, "callback": 2, "history": 2}.get(case, 5)
    orders = {"a": replace(_resting_order(symbol, "a"), volume=volume)}
    if case in {"batch", "mixed"}:
        orders["b"] = _resting_order(symbol, "b")
    position = 0
    submissions = []

    def read(op):
        return native_store_call(native_database, "execution_read", {"op": op, "account_id": 1})

    def append_event(**kwargs):
        if (
            case == "checkpoint"
            and kwargs["event_type"] == ExecutionEventType.POSITION_CHECKPOINT
            and (kwargs["details"] or {}).get("expected_volume") == 2
        ):
            return False
        return native_store_call(
            native_database, "append_execution_event", to_payload(build_execution_event(**kwargs), mode="json")
        )

    def run(attempt, reported=0):
        owner = _TestExecutor()
        planned = False

        def assets():
            nonlocal planned, position
            planned = True
            if case == "callback" and not position:
                position = 2
                orders["a"] = replace(orders["a"], status=OrderStatus.FILLED, filled_volume=2)
                owner.account_orders.apply(orders["a"])
            return _assets(positions=[(symbol, reported, PositionDirection.LONG)] if reported else [])

        owner.get_account_assets = assets
        context = {"account_id": 1, "execution_id": f"round-{attempt}", "algorithm": "SINGLE-MAKER"}
        owner.set_audit_context(context)
        owner.set_audit_sink(SimpleNamespace(append_event=append_event, append_artifact=lambda **kw: True))

        def pending(_symbol):
            nonlocal position
            if (case == "history" or case == "full" and planned) and not position:
                position = 2
                orders["a"] = replace(orders["a"], status=OrderStatus.FILLED, filled_volume=2)
            if case == "partial" and not position:
                position = 2
                orders["a"] = replace(orders["a"], filled_volume=2, status=OrderStatus.PARTIALLY_FILLED)
            return [o for o in orders.values() if o.is_active()]

        def cancel(_symbol, key):
            nonlocal position
            if key == "b" and attempt == 1:
                return False
            if orders[key].is_completed():
                return False
            fill = {"a": 2, "c": 1}.get(key, 0)
            position += fill - orders[key].filled_volume
            orders[key] = replace(orders[key], status=OrderStatus.CANCELED, filled_volume=fill)
            return True

        _configure_history(owner, case, orders)
        owner._get_pending_orders_impl = pending
        owner.cancel_order = cancel
        owner.reconcile_terminal_order = lambda _, key: orders[key] if orders[key].is_completed() else None

        def submit(*args, **kwargs):
            submissions.append(args)
            raise AssertionError("持仓回报滞后时不应重复报单")

        owner._place_order_impl = submit
        request = UnifiedStandardInput(
            channel_type=owner.channel_type,
            account_config=owner.account_config,
            target_mode="quantity",
            curr_target={symbol: 3 if case == "mixed" else 2},
            algorithm={"method": "SINGLE-MAKER"},
            extra={
                "audit": context,
                "pending_order_terminals": read("pending_order_terminals"),
                "pending_positions": read("pending_positions"),
            },
        )
        return ExecutionEngine(owner).run(request).symbol_results[symbol]

    return SimpleNamespace(run=run, read=read, submissions=submissions, orders=orders, position=lambda: position)


@pytest.mark.parametrize("case", ["partial", "batch", "checkpoint", "normal", "full", "callback", "history"])
def test_cancel_fill_before_dispatch(market, case):
    if case == "normal":
        assert market.run(1).status == ExecutionStatus.BLOCKED
    else:
        with pytest.raises(RuntimeError, match={"batch": "撤单失败", "checkpoint": "终态未保存"}.get(case, "起始持仓")):
            market.run(1)
    assert market.position() == 2
    assert market.run(2).status == ExecutionStatus.BLOCKED
    fresh = market.run(3, reported=2)
    assert fresh.status == (
        ExecutionStatus.BLOCKED if case in {"partial", "full", "callback", "history"} else ExecutionStatus.NOOP
    )
    assert not market.submissions


@pytest.mark.parametrize("case", ["mixed"])
def test_combined_cancel_fills_saved_before_replan(market, monkeypatch):
    with pytest.raises(RuntimeError, match="撤单失败"):
        market.run(1)
    assert market.position() == 2
    market.orders["c"] = replace(_resting_order("ag2612", "c"), volume=4)
    original = ExecutionEngine._build_symbol_algorithm_plans

    def replan(self, request):
        if market.position() == 3:
            raise TimeoutError("重新规划超时")
        return original(self, request)

    with monkeypatch.context() as patch:
        patch.setattr(ExecutionEngine, "_build_symbol_algorithm_plans", replan)
        with pytest.raises(TimeoutError, match="重新规划超时"):
            market.run(2)
    assert market.read("pending_positions") == {"ag2612": 3}
    assert market.run(3, reported=2).status == ExecutionStatus.BLOCKED
    assert market.run(4, reported=3).status == ExecutionStatus.NOOP
    assert not market.submissions

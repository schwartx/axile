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


@pytest.mark.parametrize("case", ["partial", "batch", "checkpoint", "normal"])
def test_cancel_fill_before_dispatch(native_database, case):
    seed_account(native_database)
    symbol = "ag2612"
    orders = {"a": replace(_resting_order(symbol, "a"), volume=5)}
    if case == "batch":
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

    def run(attempt):
        owner = _TestExecutor()
        if attempt == 3:
            owner.get_account_assets = lambda: _assets(positions=[(symbol, position, PositionDirection.LONG)])
        context = {"account_id": 1, "execution_id": f"round-{attempt}", "algorithm": "SINGLE-MAKER"}
        owner.set_audit_context(context)
        owner.set_audit_sink(SimpleNamespace(append_event=append_event, append_artifact=lambda **kw: True))

        def pending(_symbol):
            nonlocal position
            if case == "partial" and not position:
                position = 2
                orders["a"] = replace(orders["a"], filled_volume=2, status=OrderStatus.PARTIALLY_FILLED)
            return [o for o in orders.values() if o.is_active()]

        def cancel(_symbol, key):
            nonlocal position
            if key == "b" and attempt == 1:
                return False
            if key == "a":
                position = 2
            orders[key] = replace(orders[key], status=OrderStatus.CANCELED, filled_volume=2 if key == "a" else 0)
            return True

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
            curr_target={symbol: 2},
            algorithm={"method": "SINGLE-MAKER"},
            extra={
                "audit": context,
                "pending_order_terminals": read("pending_order_terminals"),
                "pending_positions": read("pending_positions"),
            },
        )
        return ExecutionEngine(owner).run(request).symbol_results[symbol]

    if case == "normal":
        assert run(1).status == ExecutionStatus.BLOCKED
    else:
        with pytest.raises(RuntimeError):
            run(1)
    assert position == 2 and not submissions
    assert run(2).status == ExecutionStatus.BLOCKED
    assert run(3).status == (ExecutionStatus.BLOCKED if case == "partial" else ExecutionStatus.NOOP)
    assert not submissions

"""人工终止只能清理本轮委托，连接恢复错误必须穿透。"""

from unittest.mock import Mock

import pytest

from axile.executor.ctp.ctp_execute import CtpSessionRecoveryRequired
from axile.executor.order_submission_context import validate_order_submission
from axile.executor.termination import ExecutionSignal, ExecutionTerminated, ExecutionTerminationController
from tests.trading.test_execution_phase_settlement import SELL, assets, engine, inputs, sell_order


def send(*args):
    validate_order_submission()
    return sell_order()


@pytest.fixture
def termination(monkeypatch):
    e = engine([assets(900)])
    event = ExecutionSignal()
    e.owner.set_termination_controller(
        ExecutionTerminationController(
            cancel_event=event, reason_provider=lambda: "manual stop", mode_provider=lambda: "cancel_pending"
        )
    )
    order = sell_order()

    async def strategy(ctx):
        await ctx.submit(price=ctx.quote.ask)
        event.set()
        await ctx.sleep(60)

    monkeypatch.setattr("axile.executor.execution_engine.resolve_algorithm", lambda *_: strategy)
    e.owner._place_order_impl = send
    replies = iter([[], [order]])
    e.owner._get_pending_orders_impl = lambda *_: next(replies)
    e.owner._cancel_order_impl = Mock(return_value=False)
    return e


@pytest.mark.parametrize("operation", ["query", "cancel"])
def test_cancel_pending_propagates_session_recovery(operation, termination):
    e = termination
    recovery = CtpSessionRecoveryRequired("ReqQryOrder同步拒绝: return_code=-2", return_code=-2)
    if operation == "query":
        e.owner._get_pending_orders_impl = Mock(side_effect=[[], recovery])
    else:
        e.owner._cancel_order_impl.side_effect = recovery
    with pytest.raises(CtpSessionRecoveryRequired, match="return_code=-2"):
        e.run(inputs(e, buy=False))


def test_interrupt_cancels_owned_orders_and_reports_uncertain_status(termination):
    e = termination
    with pytest.raises(ExecutionTerminated) as stopped:
        e.run(inputs(e, buy=False))
    assert stopped.value.reason == "manual stop"
    assert stopped.value.acked_at is not None
    assert stopped.value.mode == "cancel_pending"
    assert stopped.value.cancel_failed_order_ids == [SELL]
    e.owner._cancel_order_impl.assert_called_once_with(SELL, SELL)
    assert e.clock.time() < 60

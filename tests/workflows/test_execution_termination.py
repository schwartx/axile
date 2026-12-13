"""验证人工终止时的撤单和会话恢复。"""

from threading import Event
from unittest.mock import Mock

import pytest

from axile.executor.algorithms.utils import clock
from axile.executor.ctp.ctp_execute import CtpSessionRecoveryRequired
from axile.executor.execution_session import ExecutionSession
from axile.executor.models.unified_order import UnifiedOrder
from axile.executor.termination import ExecutionTerminated, ExecutionTerminationController
from tests.support.algorithm_fakes import ClockStub
from tests.trading.test_base_executor_symbol_dispatch import _TestExecutor


@pytest.fixture
def termination():
    executor = _TestExecutor()
    event = Event()
    executor.set_termination_controller(
        ExecutionTerminationController(
            cancel_event=event,
            reason_provider=lambda: "manual stop",
            mode_provider=lambda: "cancel_pending",
        )
    )
    order = UnifiedOrder(
        order_id="order-fail",
        symbol="ag2612",
        direction="BUY",
        order_type="LIMIT",
        volume=1,
        price=9000,
        status="待成交",
    )
    executor._get_pending_orders_impl = lambda symbol: [order]
    executor._cancel_order_impl = Mock(return_value=False)
    return ExecutionSession(owner=executor, symbol=order.symbol), executor, event


@pytest.mark.parametrize("operation", ["query", "cancel"])
def test_execution_session_cancel_pending_propagates_session_recovery(operation, termination):
    session, executor, event = termination
    event.set()
    recovery = CtpSessionRecoveryRequired("ReqQryOrder同步拒绝: return_code=-2", return_code=-2)

    method = "get_pending_orders" if operation == "query" else "cancel_order"
    setattr(session, method, Mock(side_effect=recovery))
    with pytest.raises(CtpSessionRecoveryRequired, match="return_code=-2"):
        session.handle_termination_checkpoint()

    executor._cancel_order_impl.assert_not_called()


class _WakeClock(ClockStub):
    def event_wait(self, event: Event, timeout: float) -> bool:
        event.set()
        return True


def test_session_sleep_or_terminate_interrupts_and_cancels_pending_orders(termination, monkeypatch) -> None:
    """session 片间等待被 terminate 唤醒时，应走 symbol 维度 cancel_pending 再抛出."""
    session, executor, _ = termination
    executor.prepare_execution_runtime()
    monkeypatch.setattr(clock, "_default_clock", _WakeClock())
    with pytest.raises(ExecutionTerminated) as exc_info:
        session.sleep_or_terminate(60.0)
    assert exc_info.value.reason == "manual stop"
    assert exc_info.value.acked_at is not None
    assert exc_info.value.mode == "cancel_pending"
    assert exc_info.value.cancel_failed_order_ids == ["order-fail"]
    executor._cancel_order_impl.assert_called_once_with("ag2612", "order-fail")

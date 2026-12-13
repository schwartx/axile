"""账户总时限耗尽后不得继续执行。"""

from threading import Event

import pytest

from axile.executor.algorithms.utils import clock
from axile.executor.termination import ExecutionTerminated, ExecutionTerminationController
from tests.support.algorithm_fakes import ClockStub
from tests.trading.test_base_executor_symbol_dispatch import _TestExecutor


@pytest.mark.parametrize("trigger", ["timeout", "operator"])
def test_deadline_stops_execution_and_respects_operator_cancel(monkeypatch, trigger):
    now = ClockStub()
    monkeypatch.setattr(clock, "_default_clock", now)
    executor = _TestExecutor()
    cancel = Event()
    executor.set_termination_controller(
        ExecutionTerminationController(cancel_event=cancel, mode_provider=lambda: "cancel_pending")
    )
    runtime = executor.prepare_execution_runtime()
    runtime.reset_for_execute(execution_timeout=180)
    now.sleep(181)
    if trigger == "operator":
        cancel.set()
    with pytest.raises(ExecutionTerminated) as stopped:
        runtime.handle_termination_checkpoint("ag2612")
    assert stopped.value.trigger == trigger
    assert trigger != "operator" or stopped.value.mode == "cancel_pending"

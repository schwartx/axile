"""worker backend manager 的单元测试。"""

from __future__ import annotations

import asyncio
from datetime import UTC, datetime
from threading import Event, Thread
from types import SimpleNamespace
from zoneinfo import ZoneInfo

import pytest

from axile.channels.gm_sessions import SHANGHAI
from axile.common.serialization import to_payload
from axile.common.trade_channel import TradeChannel
from axile.executor.account_control.models import AccountControlContextKind, AccountControlSource
from axile.executor.algorithms.utils import clock as clock_module
from axile.executor.instrument_catalog_records import Instrument
from axile.executor.models.execution_result import ExecutionStatus
from axile.executor.models.unified_account_assets import UnifiedAccountAssets
from axile.executor.termination import ExecutionTerminated, ExecutionTerminationController
from axile.server.execution.worker_backend import manager as worker_manager_module
from axile.server.execution.worker_backend.manager import (
    WorkerBackendExecutionError,
    WorkerBackendManager,
    WorkerBackendTimeoutError,
    _WorkerBackendHandle,
)
from axile.server.execution.worker_backend.protocol import (
    WorkerBackendErrorPayload,
    WorkerBackendRequest,
    WorkerBackendResponse,
)
from axile.server.portfolio_function import PortfolioFunctionError
from tests.unit.server._execution_test_support import build_account


class _FakeProcess:
    def __init__(self, *, is_alive: bool = True, join_stops: bool = True, exitcode: int | None = None) -> None:
        self._is_alive = is_alive
        self._join_stops = join_stops
        self.exitcode = exitcode
        self.join_calls: list[float] = []
        self.terminate_called = False
        self.kill_called = False

    def is_alive(self) -> bool:
        return self._is_alive

    def join(self, timeout: float | None = None) -> None:
        self.join_calls.append(0.0 if timeout is None else timeout)
        if self._join_stops:
            self._is_alive = False

    def terminate(self) -> None:
        self.terminate_called = True
        self._is_alive = False

    def kill(self) -> None:
        self.kill_called = True
        self._is_alive = False


class _FakeConnection:
    def __init__(self, *, poll_result: bool = True) -> None:
        self.closed = False
        self.sent_commands: list[str] = []
        self.last_request_id = ""
        self.poll_result = poll_result
        self.poll_calls: list[float | None] = []

    def send(self, payload: object) -> None:
        command = getattr(payload, "command", None)
        if isinstance(command, str):
            self.sent_commands.append(command)
        request_id = getattr(payload, "request_id", None)
        if isinstance(request_id, str):
            self.last_request_id = request_id

    def poll(self, timeout: float | None = None) -> bool:
        self.poll_calls.append(timeout)
        return self.poll_result

    def recv(self) -> WorkerBackendResponse:
        return WorkerBackendResponse(
            request_id=self.last_request_id,
            kind="result",
            output_payload={"shutdown": True},
        )

    def close(self) -> None:
        self.closed = True


class _FakeControlConnection:
    def __init__(self) -> None:
        self.closed = False
        self.sent: list[object] = []

    def send(self, payload: object) -> None:
        self.sent.append(payload)

    def close(self) -> None:
        self.closed = True


class _FakeHandle(_WorkerBackendHandle):
    catalog = None
    instruments = None

    def __init__(
        self,
        *,
        is_alive: bool = True,
        poll_result: bool = True,
        join_stops: bool = True,
    ) -> None:
        super().__init__(
            account_id=2,
            process=_FakeProcess(is_alive=is_alive, join_stops=join_stops),
            connection=_FakeConnection(poll_result=poll_result),
            control_connection=_FakeControlConnection(),
        )


def test_manager_recreates_dead_worker_before_execute(monkeypatch: pytest.MonkeyPatch) -> None:
    """manager 不应复用已死亡的 worker handle。"""
    manager = WorkerBackendManager()
    dead_handle = _FakeHandle(is_alive=False)
    manager._workers[2] = dead_handle

    created: list[_FakeHandle] = []

    def fake_spawn_worker(account_id: int) -> _FakeHandle:
        assert account_id == 2
        handle = _FakeHandle(is_alive=True)
        created.append(handle)
        return handle

    monkeypatch.setattr(manager, "_spawn_worker", fake_spawn_worker)

    handle = manager._get_or_create_worker(account_id=2)

    assert handle is created[0]
    assert dead_handle.connection.closed is True


def _execute_request() -> WorkerBackendRequest:
    return WorkerBackendRequest(
        request_id="req-exec",
        command="execute_trade",
        account_payload={},
        execution_id=None,
        payload={},
    )


def test_worker_restart_flag_preserves_error_and_never_replays_current_request(monkeypatch):
    manager = WorkerBackendManager()
    old = _FakeHandle()
    replacement = _FakeHandle()
    manager._workers[2] = old
    original = WorkerBackendErrorPayload(type="timeout_error", message="original instrument timeout")
    old.connection.recv = lambda: WorkerBackendResponse(
        request_id="req-exec",
        kind="error",
        error=original,
        requires_worker_restart=True,
    )
    spawn = []

    def spawn_worker(account_id):
        spawn.append(account_id)
        return replacement

    monkeypatch.setattr(manager, "_spawn_worker", spawn_worker)
    response = manager._request_blocking(2, _execute_request(), timeout=1)
    assert response.error is original
    assert old.process.terminate_called
    assert 2 not in manager._workers
    assert spawn == []
    assert old.connection.sent_commands == ["execute_trade"]
    manager._request_blocking(2, _execute_request(), timeout=1)
    assert spawn == [2]
    assert manager._workers[2] is replacement
    manager.close()


def test_request_blocking_timeout_force_kills_and_releases_lock() -> None:
    """worker 存活但卡死（poll 超时）应强制终止进程、移出注册表并释放请求锁。"""
    manager = WorkerBackendManager()
    handle = _FakeHandle(is_alive=True, poll_result=False)
    manager._workers[2] = handle

    with pytest.raises(WorkerBackendTimeoutError):
        manager._request_blocking(2, _execute_request(), timeout=0.01)

    # 进程被强制终止且从注册表移除，避免下次复用卡死 worker。
    assert handle.process.terminate_called is True
    assert manager._workers == {}
    # request_lock 必须已释放，否则该账户 worker 将永久不可用。
    assert handle.request_lock.acquire(blocking=False) is True
    handle.request_lock.release()


def test_request_blocking_eof_reports_exception_type_request_and_exitcode() -> None:
    """空消息 EOFError 也应带回可定位的 worker 退出信息。"""
    manager = WorkerBackendManager()
    handle = _FakeHandle(is_alive=True, join_stops=False)
    handle.process.exitcode = 7
    manager._workers[2] = handle

    def raise_eof() -> WorkerBackendResponse:
        raise EOFError

    handle.connection.recv = raise_eof  # type: ignore[method-assign]

    with pytest.raises(
        WorkerBackendExecutionError,
        match=r"EOFError.*request_id=req-exec.*worker_exitcode=7",
    ):
        manager._request_blocking(2, _execute_request(), timeout=1.0)

    assert manager._workers == {}


@pytest.mark.parametrize(("execution_timeout", "recv_timeout"), [(0, 600.0), (45, 105.0), (180, 240.0)])
def test_execute_trade_drops_ctp_worker_after_session_recovery_without_replay(
    monkeypatch: pytest.MonkeyPatch,
    execution_timeout: int,
    recv_timeout: float,
) -> None:
    manager = WorkerBackendManager()
    account = build_account(id=2)
    commands: list[str] = []

    async def fake_prepare(*_args: object, **_kwargs: object) -> dict[str, object]:
        return {"ready": True}

    async def fake_to_thread(func: object, *args: object) -> WorkerBackendResponse:
        del func
        request = args[1]
        assert args[2] == recv_timeout
        assert isinstance(request, WorkerBackendRequest)
        commands.append(request.command)
        return WorkerBackendResponse(
            request_id=request.request_id,
            kind="error",
            channel_type=TradeChannel("ctp"),
            error=WorkerBackendErrorPayload(
                type="ctp_session_recovery_required",
                message="ReqQryTradingAccount同步拒绝: return_code=-2",
                retryable=True,
            ),
        )

    monkeypatch.setattr(manager, "prepare_account", fake_prepare)
    monkeypatch.setattr(asyncio, "to_thread", fake_to_thread)

    output, normalized = asyncio.run(
        manager.execute_trade(
            account=account,
            standard_input_dict={"execution_timeout": execution_timeout},
            audit_input={},
            execution_id="exec-1",
            trigger_source="manual",
        )
    )

    assert commands == ["execute_trade"]
    assert normalized is None
    assert output.success is False
    assert output.extra["worker_error"]["type"] == "ctp_session_recovery_required"


@pytest.mark.parametrize("execution_timeout", [0, 180, 3600, 86400])
def test_gm_worker_receive_timeout_uses_configured_budget(monkeypatch, execution_timeout):
    manager = WorkerBackendManager(execute_recv_timeout=600)
    account = build_account(id=2, trade_channel=TradeChannel("gm"))
    now = datetime(2026, 9, 1, 9, 15, tzinfo=SHANGHAI)
    standard_input = SimpleNamespace(
        channel_type=TradeChannel("gm"),
        execution_timeout=execution_timeout,
        extra={"audit": {"gm_session": {"wait_until": now.replace(minute=30).isoformat()}}},
    )
    received_timeouts = []

    async def prepare(*_, **__):
        return {"ready": True}

    async def respond(_func, _account_id, request, timeout, _termination):
        received_timeouts.append(timeout)
        return WorkerBackendResponse(
            request_id=request.request_id,
            kind="error",
            channel_type=TradeChannel("gm"),
            error=WorkerBackendErrorPayload(type="test_error", message="test"),
        )

    monkeypatch.setattr(manager, "prepare_account", prepare)
    monkeypatch.setattr(asyncio, "to_thread", respond)
    monkeypatch.setattr("axile.executor.algorithms.utils.clock.clock_now", lambda **_: now)
    asyncio.run(
        manager.execute_trade(
            account=account,
            standard_input_dict={"execution_timeout": execution_timeout, "extra": standard_input.extra},
            audit_input={},
            execution_id="auction",
            trigger_source="scheduler",
        )
    )
    expected = (
        600 if execution_timeout == 0 else execution_timeout + worker_manager_module._EXECUTION_TIMEOUT_GRACE_SECONDS
    )
    assert received_timeouts == [expected]


def test_empty_positions_keeps_paused_gm_session(monkeypatch: pytest.MonkeyPatch) -> None:
    """清仓结束后保留登录会话，供当前委托查询及后续执行复用。"""
    manager = WorkerBackendManager()
    account = build_account(id=2, trade_channel=TradeChannel("gm"), is_started=False)
    dropped = []

    async def prepare(*_args, **_kwargs):
        return {"ready": True}

    async def to_thread(_func, *args):
        request = args[1]
        return WorkerBackendResponse(
            request_id=request.request_id,
            kind="result",
            output_payload={
                "success": True,
                "status": "SUCCEEDED",
                "channel_type": "gm",
                "account_assets": to_payload(UnifiedAccountAssets.unavailable(), mode="json"),
                "symbol_results": {},
            },
        )

    async def drop(account_id):
        dropped.append(account_id)

    monkeypatch.setattr(manager, "prepare_account", prepare)
    monkeypatch.setattr(asyncio, "to_thread", to_thread)
    monkeypatch.setattr(manager, "drop_account", drop)

    output = asyncio.run(
        manager.empty_positions(account=account, empty_kwargs={}, audit_input={}, execution_id="clear")
    )

    assert output.success
    assert dropped == []


def test_clear_positions_preserves_termination_during_prepare(monkeypatch: pytest.MonkeyPatch) -> None:
    """清仓准备期间的协作终止须穿过 worker IPC，不能降级为普通执行错误。"""
    import pickle

    from axile.server.execution.worker_backend import worker

    manager = WorkerBackendManager()
    account = build_account(id=2, trade_channel=TradeChannel("ctp"))
    state = worker._WorkerBackendState(account_id=2)
    termination = ExecutionTerminated(
        reason="operator_cancel",
        mode="cancel_pending",
        acked_at="2026-10-25T10:00:00+08:00",
        cancel_failed_order_ids=["pending-order"],
        forced=False,
        cancel_attempted=True,
        cancel_unconfirmed=True,
    )
    commands = []

    def resolve(**kwargs):
        assert kwargs["execution_id"] == "clear-prepare"
        assert kwargs["termination_controller"] is not None
        raise termination

    def request_blocking(account_id, request, timeout, termination_controller):
        assert account_id == 2
        commands.append(request.command)
        return pickle.loads(pickle.dumps(worker._handle_worker_request(request, state)))

    monkeypatch.setattr(manager, "_current_session", lambda _account: {"worker_alive": True})
    monkeypatch.setattr(manager, "_request_blocking", request_blocking)
    monkeypatch.setattr(worker, "_resolve_prepared_executor", resolve)

    with pytest.raises(ExecutionTerminated) as caught:
        asyncio.run(
            manager.empty_positions(account=account, empty_kwargs={}, audit_input={}, execution_id="clear-prepare")
        )

    assert caught.value.__dict__ == termination.__dict__
    assert commands == ["prepare"]
    assert state.active_execution_id is None
    assert not state.termination_event.is_set()


def test_empty_positions_drops_ctp_worker_after_session_recovery(monkeypatch: pytest.MonkeyPatch) -> None:
    manager = WorkerBackendManager()
    account = build_account(id=2)
    commands: list[str] = []

    async def fake_prepare(*_args: object, **_kwargs: object) -> dict[str, object]:
        return {"ready": True}

    async def fake_to_thread(func: object, *args: object) -> WorkerBackendResponse:
        del func
        request = args[1]
        assert isinstance(request, WorkerBackendRequest)
        commands.append(request.command)
        return WorkerBackendResponse(
            request_id=request.request_id,
            kind="error",
            channel_type=TradeChannel("ctp"),
            error=WorkerBackendErrorPayload(
                type="ctp_session_recovery_required",
                message="ReqQryTradingAccount同步拒绝: return_code=-2",
                retryable=True,
            ),
        )

    monkeypatch.setattr(manager, "prepare_account", fake_prepare)
    monkeypatch.setattr(asyncio, "to_thread", fake_to_thread)

    result = asyncio.run(
        manager.empty_positions(
            account=account,
            empty_kwargs={},
            audit_input={},
            execution_id="exec-clear-1",
        )
    )

    assert commands == ["empty_positions"]
    assert result.success is False


def test_empty_positions_keeps_replacement_after_ctp_session_recovery(monkeypatch: pytest.MonkeyPatch) -> None:
    manager = WorkerBackendManager()
    account = build_account(id=2, is_started=False)
    dropped: list[int] = []

    async def fake_prepare(*_args: object, **_kwargs: object) -> dict[str, object]:
        return {"ready": True}

    async def fake_to_thread(func: object, *args: object) -> WorkerBackendResponse:
        del func
        request = args[1]
        assert isinstance(request, WorkerBackendRequest)
        return WorkerBackendResponse(
            request_id=request.request_id,
            kind="error",
            channel_type=TradeChannel("ctp"),
            error=WorkerBackendErrorPayload(
                type="ctp_session_recovery_required",
                message="ReqQryOrder同步拒绝: return_code=-2",
                retryable=True,
            ),
        )

    async def fake_drop_account(account_id: int) -> None:
        dropped.append(account_id)

    monkeypatch.setattr(manager, "prepare_account", fake_prepare)
    monkeypatch.setattr(asyncio, "to_thread", fake_to_thread)
    monkeypatch.setattr(manager, "drop_account", fake_drop_account)

    result = asyncio.run(
        manager.empty_positions(account=account, empty_kwargs={}, audit_input={}, execution_id="exec-clear-recovery")
    )

    assert result.success is False
    assert dropped == []


def test_session_recovery_rebuilds_worker_only_for_the_next_request(monkeypatch: pytest.MonkeyPatch) -> None:
    manager = WorkerBackendManager()
    monkeypatch.setattr(manager, "_check_read_session", lambda _: None)
    account = build_account(id=2)
    stale = _FakeHandle()
    replacement = _FakeHandle()
    manager._workers[2] = stale
    spawned: list[int] = []

    def stale_response() -> WorkerBackendResponse:
        if stale.connection.sent_commands[-1] == "get_account_assets":
            return WorkerBackendResponse(
                request_id=stale.connection.last_request_id,
                kind="error",
                channel_type=TradeChannel("ctp"),
                error=WorkerBackendErrorPayload(
                    type="ctp_session_recovery_required",
                    message="ReqQryTradingAccount同步拒绝: return_code=-2",
                    retryable=True,
                ),
            )
        return WorkerBackendResponse(
            request_id=stale.connection.last_request_id,
            kind="result",
            output_payload={"shutdown": True},
        )

    def replacement_response() -> WorkerBackendResponse:
        if replacement.connection.sent_commands[-1] == "get_account_assets":
            return WorkerBackendResponse(
                request_id=replacement.connection.last_request_id,
                kind="result",
                output_payload={
                    "available_cash": 800.0,
                    "total_asset": 1200.0,
                    "market_value": 400.0,
                    "positions": [],
                },
            )
        return WorkerBackendResponse(
            request_id=replacement.connection.last_request_id,
            kind="result",
            output_payload={"shutdown": True},
        )

    def spawn(account_id: int) -> _FakeHandle:
        spawned.append(account_id)
        return replacement

    stale.connection.recv = stale_response  # type: ignore[method-assign]
    replacement.connection.recv = replacement_response  # type: ignore[method-assign]
    monkeypatch.setattr(manager, "_spawn_worker", spawn)

    with pytest.raises(WorkerBackendExecutionError, match="return_code=-2"):
        asyncio.run(manager.get_account_assets(account))
    assets = asyncio.run(manager.get_account_assets(account))

    assert stale.connection.sent_commands == ["get_account_assets"]
    assert spawned == [2]
    assert replacement.connection.sent_commands == ["get_account_assets"]
    assert assets.total_asset == 1200.0


def test_dispose_handle_shutdown_timeout_falls_back_to_terminate() -> None:
    """shutdown 确认超时时不得永久阻塞，应回退到强制终止进程。"""
    manager = WorkerBackendManager(shutdown_recv_timeout=0.01)
    handle = _FakeHandle(is_alive=True, poll_result=False, join_stops=False)

    manager._dispose_handle(handle)

    assert handle.connection.sent_commands == ["shutdown"]
    assert handle.connection.closed is True
    assert handle.process.terminate_called is True


def test_dispose_handle_preserves_worker_draining_replay() -> None:
    manager = WorkerBackendManager(shutdown_recv_timeout=0.01)
    handle = _FakeHandle(is_alive=True, join_stops=False)
    handle.connection.recv = lambda: WorkerBackendResponse(
        request_id=handle.connection.last_request_id,
        kind="result",
        output_payload={"shutdown": True, "replay_draining": True},
    )
    manager._dispose_handle(handle)
    assert handle.replay_draining is True
    assert handle.process.is_alive()
    assert not handle.process.terminate_called


def test_manager_maps_structured_error_to_failed_output() -> None:
    """结构化错误响应应转换为失败输出，而不是抛出裸字符串异常。"""
    response = WorkerBackendResponse(
        request_id="req-1",
        kind="error",
        channel_type=TradeChannel("ctp"),
        error=WorkerBackendErrorPayload(
            type="runtime_error",
            message="boom",
            retryable=False,
        ),
    )

    output = WorkerBackendManager._handle_response(response)

    assert output.success is False
    assert output.status == ExecutionStatus.FAILED
    assert output.channel_type == TradeChannel("ctp")
    assert output.get_error_message() == "boom"
    assert output.account_assets.source == "unavailable"
    assert output.extra["worker_error"] == {
        "type": "runtime_error",
        "message": "boom",
        "retryable": False,
    }


@pytest.mark.parametrize("overrides", [None, {"long_leverage": 4.0, "short_leverage": 0.0}])
def test_calculate_portfolio_keeps_replacement_after_ctp_session_recovery(monkeypatch, overrides) -> None:
    manager = WorkerBackendManager()
    monkeypatch.setattr(manager, "_check_read_session", lambda _: None)
    account = build_account(id=2)
    dropped: list[int] = []

    async def fake_to_thread(func: object, *args: object) -> WorkerBackendResponse:
        del func
        request = args[1]
        assert isinstance(request, WorkerBackendRequest)
        assert request.account_payload == to_payload(account, mode="json")
        assert request.payload == {"code": "code", **({"leverage_overrides": overrides} if overrides else {})}
        return WorkerBackendResponse(
            request_id=request.request_id,
            kind="error",
            channel_type=TradeChannel("ctp"),
            error=WorkerBackendErrorPayload(
                type="ctp_session_recovery_required",
                message="ReqQryTradingAccount同步拒绝: return_code=-2",
                retryable=True,
            ),
        )

    async def fake_drop_account(account_id: int) -> None:
        dropped.append(account_id)

    monkeypatch.setattr(asyncio, "to_thread", fake_to_thread)
    monkeypatch.setattr(manager, "drop_account", fake_drop_account)

    with pytest.raises(WorkerBackendExecutionError, match="return_code=-2"):
        asyncio.run(manager.calculate_portfolio(account, "code", leverage_overrides=overrides))

    assert dropped == []


def test_request_blocking_force_terminates_unresponsive_worker_after_cancel(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """worker 不响应协作终止时应强杀并返回结构化 terminated，而非永久占槽."""
    manager = WorkerBackendManager()
    handle = _FakeHandle(is_alive=True, poll_result=False)
    manager._workers[2] = handle
    cancel_event = Event()
    cancel_event.set()
    controller = ExecutionTerminationController(
        cancel_event=cancel_event,
        reason_provider=lambda: "operator stop",
        mode_provider=lambda: "cancel_pending",
    )
    request = _execute_request()
    request.execution_id = "exec-force-stop"
    monkeypatch.setattr(worker_manager_module, "_TERMINATION_GRACE_SECONDS", 0.05)
    # 真实 Pipe.poll 会释放执行线程，让控制发送线程在宽限期内下发终止。
    monkeypatch.setattr(handle.connection, "poll", Event().wait)

    with pytest.raises(ExecutionTerminated) as caught:
        manager._request_blocking(2, request, timeout=10.0, termination_controller=controller)

    assert caught.value.forced is True
    assert caught.value.cancel_unconfirmed is True
    assert caught.value.mode == "cancel_pending"
    assert handle.process.terminate_called is True
    assert manager._workers == {}
    assert len(handle.control_connection.sent) == 1


def test_shutdown_does_not_wait_indefinitely_for_account_recovery_lock():
    """服务退出时，即使账户准备仍持有请求锁，也应回收该 worker。"""
    manager = WorkerBackendManager(shutdown_recv_timeout=0.01)
    handle = _FakeHandle(join_stops=False)
    manager._workers[5] = handle
    handle.request_lock.acquire()
    stopped = Event()

    def shutdown():
        try:
            manager.shutdown_all()
        finally:
            stopped.set()

    thread = Thread(target=shutdown, daemon=True)
    thread.start()
    try:
        assert stopped.wait(1), "关停不应等待账户初始化请求锁"
        assert handle.process.terminate_called
        assert handle.connection.closed
        assert handle.connection.sent_commands == []
    finally:
        handle.request_lock.release()
        thread.join(timeout=1)


def test_execution_activity_does_not_reenable_paused_catalog_source():
    from unittest.mock import Mock

    manager = WorkerBackendManager()
    handle = _FakeHandle()
    handle.catalog = Mock()
    manager._workers[2] = handle
    paused = build_account(id=2, is_started=False)
    try:
        manager.configure_catalog_account(paused, last_execution="2026-10-13 20:00:00")
        manager._record_catalog_execution(2)
        assert manager._catalog_accounts[2][1] is False
        assert handle.catalog.configure.call_args.kwargs["enabled"] is False
        assert manager._catalog_accounts[2][2] >= "2026-10-13T20:00:00"
    finally:
        manager.close()


def test_execution_activity_keeps_latest_catalog_source_in_negative_timezone(monkeypatch):
    frozen = datetime(2026, 10, 30, 13, 30, 0, 123456, tzinfo=UTC)

    class FixedClock(clock_module.RealClock):
        def time_us(self):
            return int(frozen.timestamp()) * 1_000_000 + frozen.microsecond

    real_now = clock_module.clock_now

    def local_now(clock=None, tz=None):
        current = real_now(clock, tz=tz or ZoneInfo("America/New_York"))
        return current if tz is not None else current.replace(tzinfo=None)

    monkeypatch.setattr(clock_module, "_default_clock", FixedClock())
    monkeypatch.setattr(clock_module, "clock_now", local_now)
    manager = WorkerBackendManager()
    calls = []
    instrument = Instrument("SHFE", "rb2701", "FUTURE", 10, 1)
    try:
        for account_id, last_execution in [(1, "12:00:00"), (2, "13:00:00")]:
            manager.configure_catalog_account(
                build_account(id=account_id, trade_channel=TradeChannel("ctp"), is_started=True),
                last_execution=f"2026-10-30T{last_execution}.000000Z",
            )
        manager._record_catalog_execution(1)
        for account_id, (channel, enabled, last_execution) in manager._catalog_accounts.items():

            def query(symbols, timeout, source=account_id):
                calls.append(source)
                return [instrument]

            manager.instrument_catalog.register(
                str(account_id), query, channel=channel, enabled=enabled, last_execution=last_execution
            )
        assert manager.instrument_catalog.ensure([instrument.key])[instrument.key] == instrument
        assert calls == [1]
        assert manager._catalog_accounts[1][2] == "2026-10-30T13:30:00.123456Z"
    finally:
        manager.close()


@pytest.mark.parametrize(
    ("trial", "error_scope", "expected_drops"),
    [(True, None, []), (True, "account_connection", [2]), (False, None, [2])],
)
def test_calculate_portfolio_preserves_trial_connection_after_script_error(
    monkeypatch: pytest.MonkeyPatch, trial: bool, error_scope: str | None, expected_drops: list[int]
) -> None:
    manager = WorkerBackendManager()
    monkeypatch.setattr(manager, "_check_read_session", lambda _: None)
    account = build_account(id=2)
    dropped: list[int] = []
    error = PortfolioFunctionError("boom", error_line=2, error_type="RuntimeError", error_scope=error_scope)

    async def fake_to_thread(func: object, *args: object) -> WorkerBackendResponse:
        del func
        request = args[1]
        assert isinstance(request, WorkerBackendRequest)
        return WorkerBackendResponse(
            request_id=request.request_id,
            kind="result",
            output_payload={"portfolio_result": error},
        )

    async def fake_drop_account(account_id: int) -> None:
        dropped.append(account_id)

    monkeypatch.setattr(asyncio, "to_thread", fake_to_thread)
    monkeypatch.setattr(manager, "drop_account", fake_drop_account)

    with pytest.raises(PortfolioFunctionError) as caught:
        asyncio.run(manager.calculate_portfolio(account, "code", trial=trial))
    assert caught.value is error and caught.value.error_line == 2
    assert dropped == expected_drops


def test_calculate_portfolio_drops_worker_after_worker_error(monkeypatch: pytest.MonkeyPatch) -> None:
    manager = WorkerBackendManager()
    monkeypatch.setattr(manager, "_check_read_session", lambda _: None)
    account = build_account(id=2)
    dropped: list[int] = []

    async def fake_to_thread(func: object, *args: object) -> WorkerBackendResponse:
        del func
        request = args[1]
        assert isinstance(request, WorkerBackendRequest)
        return WorkerBackendResponse(
            request_id=request.request_id,
            kind="error",
            error=WorkerBackendErrorPayload(type="RuntimeError", message="prepare failed"),
        )

    async def fake_drop_account(account_id: int) -> None:
        dropped.append(account_id)

    monkeypatch.setattr(asyncio, "to_thread", fake_to_thread)
    monkeypatch.setattr(manager, "drop_account", fake_drop_account)

    with pytest.raises(WorkerBackendExecutionError, match="prepare failed"):
        asyncio.run(manager.calculate_portfolio(account, "code"))

    assert dropped == [2]


@pytest.mark.parametrize(
    "payload, error_type",
    [
        ({}, KeyError),
        ({"ok": True, "target": "invalid"}, KeyError),
        ({"portfolio_result": []}, TypeError),
        ({"portfolio_result": {"x": True}}, TypeError),
        ({"portfolio_result": {"x": float("nan")}}, ValueError),
    ],
)
def test_calculate_portfolio_drops_worker_after_invalid_result(
    monkeypatch: pytest.MonkeyPatch, payload, error_type
) -> None:
    manager = WorkerBackendManager()
    monkeypatch.setattr(manager, "_check_read_session", lambda _: None)
    account = build_account(id=2)
    dropped: list[int] = []

    async def fake_to_thread(func: object, *args: object) -> WorkerBackendResponse:
        del func
        request = args[1]
        assert isinstance(request, WorkerBackendRequest)
        return WorkerBackendResponse(
            request_id=request.request_id,
            kind="result",
            output_payload=payload,
        )

    async def fake_drop_account(account_id: int) -> None:
        dropped.append(account_id)

    monkeypatch.setattr(asyncio, "to_thread", fake_to_thread)
    monkeypatch.setattr(manager, "drop_account", fake_drop_account)

    with pytest.raises(error_type):
        asyncio.run(manager.calculate_portfolio(account, "code"))

    assert dropped == [2]


@pytest.mark.parametrize("busy", [None, "queued", "running", "ipc"])
def test_drop_idle_account_only_retires_an_idle_worker(monkeypatch: pytest.MonkeyPatch, busy) -> None:
    from axile.server.execution import registry

    monkeypatch.setattr(registry, "get_queued_execution_id", lambda _: "execution" if busy == "queued" else None)
    monkeypatch.setattr(registry, "get_running_execution_id", lambda _: "execution" if busy == "running" else None)
    manager = WorkerBackendManager()
    handle = _FakeHandle()
    manager._workers[2] = handle
    if busy == "ipc":
        handle.request_lock.acquire()
    try:
        dropped = asyncio.run(manager.drop_idle_account(2))
    finally:
        if busy == "ipc":
            handle.request_lock.release()

    assert dropped is (busy is None)
    assert manager._workers == ({} if dropped else {2: handle})
    assert handle.connection.sent_commands == (["shutdown"] if dropped else [])


def test_drop_account_disposes_registered_worker(monkeypatch: pytest.MonkeyPatch) -> None:
    manager = WorkerBackendManager()
    handle = _FakeHandle()
    manager._workers[2] = handle
    disposed: list[object] = []
    monkeypatch.setattr(manager, "_dispose_handle", disposed.append)

    asyncio.run(manager.drop_account(2))

    assert manager._workers == {}
    assert disposed == [handle]


@pytest.mark.parametrize(("succeeded", "saved"), [(False, True), (True, False), (True, True)])
def test_disconnect_only_retires_the_confirmed_worker_after_releasing_request_lock(monkeypatch, succeeded, saved):
    manager = WorkerBackendManager()
    old, replacement = _FakeHandle(), _FakeHandle()
    manager._workers[2] = old
    account = build_account(id=2)
    monkeypatch.setattr(manager, "_bind_connection_request", lambda *_: account)
    monkeypatch.setattr(manager, "configure_catalog_account", lambda *_: None)
    monkeypatch.setattr(manager, "_is_manually_disconnected", lambda *_: saved)
    old.connection.recv = lambda: WorkerBackendResponse(
        request_id=old.connection.last_request_id,
        kind="result" if succeeded else "error",
        error=None if succeeded else WorkerBackendErrorPayload(type="logout_failed", message="注销失败"),
    )
    disposed = []

    def dispose(handle):
        disposed.append(handle)
        assert 2 not in manager._workers
        assert handle.request_lock.acquire(blocking=False)
        handle.request_lock.release()
        manager._workers[2] = replacement
        handle.process.terminate()

    monkeypatch.setattr(manager, "_dispose_handle", dispose)
    if succeeded and saved:
        asyncio.run(manager.disconnect_account(account))
        assert disposed == [old]
        assert manager._workers[2] is replacement
        assert not old.process.is_alive() and not manager._retiring_workers
    else:
        with pytest.raises(WorkerBackendExecutionError, match="注销失败" if not succeeded else "状态未保存"):
            asyncio.run(manager.disconnect_account(account))
        assert not disposed
        assert manager._workers[2] is old and not old.retired
    manager._workers.clear()
    manager.close()


def test_disconnect_keeps_recording_drain_tracked_without_terminating_worker(monkeypatch):
    manager = WorkerBackendManager()
    handle = _FakeHandle(join_stops=False)
    manager._workers[2] = handle
    account = build_account(id=2)
    monkeypatch.setattr(manager, "_bind_connection_request", lambda *_: account)
    monkeypatch.setattr(manager, "configure_catalog_account", lambda *_: None)
    monkeypatch.setattr(manager, "_is_manually_disconnected", lambda *_: True)
    handle.connection.recv = lambda: WorkerBackendResponse(
        request_id=handle.connection.last_request_id,
        kind="result",
        output_payload={"replay_draining": handle.connection.sent_commands[-1] == "shutdown"},
    )
    try:
        asyncio.run(manager.disconnect_account(account))
        assert handle.connection.sent_commands == ["disconnect", "shutdown"]
        assert not manager._workers and manager._retiring_workers[2] == [handle]
        assert handle.process.is_alive() and not handle.process.terminate_called
    finally:
        handle.process.terminate()
        manager.close()


def test_query_waiting_on_disconnected_worker_cannot_use_or_recreate_it(monkeypatch):
    from axile.server.execution.resident_connection import AccountConnectionUnavailable

    manager = WorkerBackendManager()
    handle = _FakeHandle()
    manager._workers[2] = handle
    disconnected = [False]
    monkeypatch.setattr(manager, "_is_manually_disconnected", lambda *_: disconnected[0])
    entered = Event()
    get_worker = manager._get_or_create_worker
    failures = []

    def get_then_wait(*args):
        worker = get_worker(*args)
        entered.set()
        return worker

    def query():
        request = WorkerBackendRequest(
            "late", "get_account_assets", to_payload(build_account(id=2), mode="json"), None, {}
        )
        try:
            manager._request_blocking(2, request, 1)
        except Exception as exc:
            failures.append(exc)

    monkeypatch.setattr(manager, "_get_or_create_worker", get_then_wait)
    handle.request_lock.acquire()
    thread = Thread(target=query, daemon=True)
    thread.start()
    try:
        assert entered.wait(2)
        disconnected[0] = True
        with manager._lock:
            manager._retire_worker_locked(2, handle)
    finally:
        handle.request_lock.release()
        thread.join(2)
        manager.close()
    assert not thread.is_alive()
    assert len(failures) == 1 and isinstance(failures[0], AccountConnectionUnavailable)
    assert handle.connection.sent_commands == ["shutdown"]
    assert not manager._workers


@pytest.mark.parametrize("mode", ["success", "script_error", "prepare_error"])
@pytest.mark.parametrize("overrides", [None, {"long_leverage": 4.0, "short_leverage": 0.0}])
@pytest.mark.parametrize("execution_id", [None, "execution"])
def test_calculate_worker_keeps_script_and_prepare_error_channels(monkeypatch, mode, overrides, execution_id):
    from axile.executor.ctp.ctp_execute import CtpSessionRecoveryRequired
    from axile.server.execution.worker_backend import worker
    from axile.server.execution.worker_backend.worker_state import _WorkerBackendState

    watches = []
    finalized = []
    prepared = []
    executor = SimpleNamespace(get_valuation_quote=None, closed_portfolio_symbol=None)

    class Watchdog:
        def __init__(self, *, args, **kwargs):
            watches.append(args[0])

        def start(self):
            pass

    def prepare(**kwargs):
        prepared.append(kwargs)
        if mode == "prepare_error":
            raise CtpSessionRecoveryRequired("return_code=-2", return_code=-2)
        return executor

    monkeypatch.setattr(worker.threading, "Thread", Watchdog)
    monkeypatch.setattr(worker, "_resolve_prepared_executor", prepare)
    monkeypatch.setattr(worker, "_finalize_with_orders", lambda actual, state: finalized.append(actual))
    code = (
        "def calculate_portfolio(context):\n"
        "    return {'x': 0.25, 'long': context.settings.long_leverage,\n"
        "            'short': context.settings.short_leverage, 'precision': context.settings.weight_precision}\n"
    )
    if mode == "script_error":
        code = "def calculate_portfolio(context):\n    raise ValueError('broken script')\n"
    request = WorkerBackendRequest(
        request_id="portfolio",
        command="calculate_portfolio",
        execution_id=execution_id,
        account_payload=to_payload(
            build_account(id=2, long_leverage=2.0, short_leverage=0.5, weight_precision=0.001), mode="json"
        ),
        payload={"code": code, **({"leverage_overrides": overrides} if overrides else {})},
    )
    state = _WorkerBackendState()
    response = worker._handle_calculate_portfolio(request, state)
    assert len(prepared) == 1
    kwargs = prepared[0]
    if execution_id is None:
        assert kwargs["execution_id"] == request.request_id
        assert kwargs["context_kind"] is AccountControlContextKind.ACCOUNT_OPERATION
        assert kwargs["source"] is AccountControlSource.ACCOUNT_ASSETS
        assert not kwargs["allow_connect"]
    else:
        assert kwargs["execution_id"] == execution_id
        assert kwargs["context_kind"] is AccountControlContextKind.EXECUTION
        assert kwargs["source"] is AccountControlSource.ALGORITHM
        assert kwargs["allow_connect"]
    assert kwargs["audit_context"]["execution_id"] == execution_id
    assert len(finalized) == 1
    if mode == "prepare_error":
        assert response.kind == "error" and response.error.type == "ctp_session_recovery_required"
        assert response.error.retryable is True and watches == [] and finalized == [None]
    else:
        assert finalized == [executor] and len(watches) == 1 and watches[0].is_set()
        assert response.kind == "result"
        result = response.output_payload["portfolio_result"]
        if mode == "script_error":
            assert isinstance(result, PortfolioFunctionError)
            assert result.error_line == 2 and result.error_type == "ValueError"
        else:
            expected_long = overrides["long_leverage"] if overrides else 2.0
            expected_short = overrides["short_leverage"] if overrides else 0.5
            assert result == {
                "mode": "weight",
                "targets": {"x": 0.25, "long": expected_long, "short": expected_short, "precision": 0.001},
            }
            assert request.account_payload["long_leverage"] == 2.0
            assert request.account_payload["short_leverage"] == 0.5
            request.payload.pop("leverage_overrides", None)
            again = worker._handle_calculate_portfolio(request, state)
            assert again.output_payload["portfolio_result"]["targets"]["long"] == 2.0
            assert again.output_payload["portfolio_result"]["targets"]["short"] == 0.5


@pytest.mark.parametrize("mode", ["trial", "refresh", "gm_refresh", "execution_open", "execution_closed"])
def test_calculate_portfolio_reference_quote_for_trial_and_refresh(monkeypatch, mode):
    pytest.importorskip("openctp_ctp")
    from axile.executor.ctp.ctp_execute import CTPExecutor
    from axile.server.execution.worker_backend import worker
    from axile.server.execution.worker_backend.worker_state import _WorkerBackendState
    from tests.unit.executor.ctp._quote_test_support import fresh_quote

    executor = CTPExecutor(TradeChannel("ctp"))
    current = fresh_quote("c2701", "20261204")
    reference = fresh_quote("c2701", "20261204")
    reference.timestamp -= 30 * 60 * 1000
    reference.update_time = datetime.fromtimestamp(reference.timestamp / 1000, tz=ZoneInfo("Asia/Shanghai")).isoformat()
    reference.last_price = 3000
    executor._valuation_quotes[reference.symbol] = reference
    monkeypatch.setattr(executor, "_require_session_ready", lambda: None)

    def market_data(symbols):
        assert mode != "refresh", "手动重算不得等待实时行情"
        return {symbol: current for symbol in symbols}

    monkeypatch.setattr(executor, "get_market_data", market_data)
    monkeypatch.setattr(
        executor, "closed_portfolio_symbol", lambda symbol: symbol if mode == "execution_closed" else None
    )
    monkeypatch.setattr(worker, "_resolve_prepared_executor", lambda **kwargs: executor)
    monkeypatch.setattr(worker, "_finalize_with_orders", lambda *args: None)

    manager = WorkerBackendManager()
    state = _WorkerBackendState()
    monkeypatch.setattr(manager, "_check_read_session", lambda account: None)
    monkeypatch.setattr(
        manager,
        "_request_blocking",
        lambda account_id, request, *args: worker._handle_calculate_portfolio(request, state),
    )
    code = (
        "from loguru import logger\n"
        "def calculate_portfolio(context):\n"
        "    print('常驻组合试跑')\n"
        "    logger.warning('组合日志')\n"
        "    if context.skip_if_session_closed('c2701'):\n"
        "        return {}\n"
        "    reference = context.get_quote('c2701', allow_stale=True)\n"
        "    default = context.get_quote('c2701')\n"
        "    strict = context.get_quote('c2701', allow_stale=False)\n"
        "    return {'reference': reference.last_price, 'default': default.last_price, 'strict': strict.last_price}\n"
    )
    try:
        output = {}
        target = asyncio.run(
            manager.calculate_portfolio(
                build_account(trade_channel=TradeChannel("gm" if mode == "gm_refresh" else "ctp")),
                code,
                trial=mode == "trial",
                execution_id="execution" if mode.startswith("execution_") else None,
                output=output,
            )
        )
        uses_reference = mode in {"trial", "refresh"}
        default_price = 3000 if mode == "refresh" else 3036
        expected = {"reference": 3000 if uses_reference else 3036, "default": default_price, "strict": default_price}
        assert target.targets == ({} if mode == "execution_closed" else expected)
        assert target.closed_symbols == (["c2701"] if mode == "execution_closed" else [])
        assert target.reference_quotes == (
            {"c2701": {"symbol": "c2701", "update_time": reference.update_time}} if uses_reference else {}
        )
        assert output["stdout"] == "常驻组合试跑\n"
        assert "组合日志" in output["stderr"]
    finally:
        manager.close()


def test_termination_cancellation_facts_survive_worker_response_and_manager():
    from axile.server.execution.worker_backend.worker_responses import _build_terminated_response

    outcomes = {
        "ag2612:1": {"request_status": "restricted", "reason": "当前不可撤单", "terminal": False, "query_error": None}
    }
    original = ExecutionTerminated(
        reason="stop", mode="cancel_pending", cancel_outcomes=outcomes, cancel_unconfirmed=True
    )
    response = _build_terminated_response(request_id="test", account=build_account(id=2), exc=original)
    with pytest.raises(ExecutionTerminated) as caught:
        WorkerBackendManager._handle_response(response)
    assert caught.value.cancel_outcomes == outcomes
    assert caught.value.cancel_failed_order_ids == []
    assert caught.value.cancel_unconfirmed

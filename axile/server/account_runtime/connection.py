"""账户连接准备与核对。只读操作只借用同代已核对的执行器。"""

from __future__ import annotations

import math
import traceback
from contextlib import contextmanager
from typing import TYPE_CHECKING
from uuid import uuid4

from loguru import logger

from axile.executor.algorithms.utils.clock import clock_monotonic, clock_now_iso
from axile.executor.connection_progress import (
    ConnectionProgressTracker,
    connection_progress_scope,
    connection_step_error,
)
from axile.executor.connection_state import ConnectionObservation, ConnectionStatus, connection_observer_scope
from axile.server.account_runtime import replay
from axile.server.account_runtime.quota import _prepare_executor
from axile.server.connection_state import AccountConnectionUnavailable, connection_config_key

if TYPE_CHECKING:
    from axile.executor.abstract_executor.base import AbstractExecutor
    from axile.server.account_runtime.runtime import AccountRuntime

_RECONNECT_COOLDOWN_SECONDS = 30.0


def _observe(runtime: AccountRuntime, status: ConnectionStatus, message: str | None = None) -> None:
    try:
        replay.sync_replay_connection(runtime, status == "ok")
    except Exception:
        logger.warning("录制连接观察失败，交易连接状态保持原状")
    logger.bind(account_id=runtime.account_id).info("账户会话状态更新 status={}", status)
    labels = {
        "connecting": "正在准备",
        "recovering": "正在恢复",
        "cooldown": "暂不可用",
        "disconnected": "已断开连接",
    }
    evidence = None
    source = getattr(runtime.connection_error, "_connection_observation", None)
    presentation = source.presentation if isinstance(source, ConnectionObservation) else None
    label = source.label if isinstance(source, ConnectionObservation) and source.label else labels.get(status)
    if status == "cooldown" and runtime.connection_error is not None:
        evidence = dict(source.error or {}) if isinstance(source, ConnectionObservation) else {}
        trace = "".join(traceback.format_exception(runtime.connection_error))
        evidence.setdefault("technical_detail", str(runtime.connection_error))
        evidence.setdefault("traceback", trace)
        if trace != evidence["traceback"]:
            evidence["propagation_traceback"] = trace
        evidence["retry_after_seconds"] = max(0, math.ceil(runtime.next_connect_at - clock_monotonic()))
    runtime.state.observe_session(
        ConnectionObservation(status, clock_now_iso(), message, evidence, label, presentation)
    )


def unavailable(runtime: AccountRuntime) -> AccountConnectionUnavailable:
    """保留原始失败证据和剩余冷却时间。"""
    remaining = max(0, runtime.next_connect_at - clock_monotonic())
    if runtime.disconnected:
        message = "账户连接已主动断开，请重新连接；当前委托状态待确认"
    elif remaining > 0:
        message = f"账户连接恢复冷却中，{math.ceil(remaining)} 秒后可重试；当前委托状态待确认"
    else:
        message = "账户连接不可用，请重新连接；当前委托状态待确认"
    return AccountConnectionUnavailable(message, cause=runtime.connection_error, retry_after=remaining)


def _failed(runtime: AccountRuntime, error: BaseException) -> None:
    runtime.connection_attempted = True
    runtime.connection_error = error
    runtime.next_connect_at = clock_monotonic() + _RECONNECT_COOLDOWN_SECONDS
    _observe(runtime, "cooldown", str(getattr(error, "execution_error", None) or "账户连接准备失败"))


def _connected(executor: AbstractExecutor) -> bool:
    if getattr(executor, "_requires_connection_initialization", False):
        return False
    return bool(executor._verify_connection())


def require_ready(runtime: AccountRuntime, account):
    """调用方持有资源锁；只读请求不得创建、登录或恢复执行器。"""
    executor = runtime.executor
    if executor is None or not runtime.ready or runtime._unhealthy(executor):
        raise AccountConnectionUnavailable("账户尚未完成核对")
    if (
        account.id != runtime.account_id
        or connection_config_key(account.trade_channel, account.account_config) != runtime.state.binding.config_key
    ):
        raise unavailable(runtime)
    try:
        if _connected(executor):
            return executor
    except Exception as exc:
        _failed(runtime, exc)
        raise unavailable(runtime) from exc
    _failed(runtime, ConnectionError("账户交易连接已断开"))
    raise unavailable(runtime) from runtime.connection_error


def connect(runtime: AccountRuntime, force: bool, expected: str):
    """账户槽已串行化连接尝试；资源锁隔离同步 SDK 和人工委托操作。"""
    with runtime.resource_lock, connection_observer_scope(runtime.state.observe):
        if runtime.disconnected and not force:
            raise AccountConnectionUnavailable("账户已主动断开，请显式连接")
        if runtime.ready and not runtime._unhealthy(runtime.executor):
            try:
                executor = require_ready(runtime, runtime.account)
            except AccountConnectionUnavailable:
                if not force:
                    raise
            else:
                _check_day(runtime, executor, expected)
                return
        if not force and clock_monotonic() < runtime.next_connect_at:
            raise unavailable(runtime) from runtime.connection_error

        runtime.reconciled = False
        try:
            connected = runtime.executor is not None and _connected(runtime.executor)
            with _progress(runtime, connected) as tracker:
                _establish(runtime, connected)
                tracker.step("ready", "running")
                tracker.step("ready", "passed")
        except Exception as exc:
            _failed(runtime, exc)
            raise
        finally:
            runtime._finish()
        _check_day(runtime, runtime.executor, expected)


def _check_day(runtime, executor, expected):
    if expected and str(runtime.account.trade_channel) == "ctp" and executor._trading_day != expected:
        raise AccountConnectionUnavailable("柜台交易日与预期不符")


@contextmanager
def _progress(runtime, connected):
    monitor = getattr(runtime.executor, "_connection_monitor", None)
    tracker = getattr(monitor, "progress", None)
    if not connected or tracker is None or tracker.run.status != "running":
        tracker = ConnectionProgressTracker(
            str(runtime.account.trade_channel),
            "recovery" if connected else "connect",
            observer=lambda data: runtime.state.observe(
                ConnectionObservation("connecting", clock_now_iso(), kind="progress", progress=data)
            ),
        )
    with connection_progress_scope(tracker):
        if connected:
            tracker.step("recover_connection", "running")
            tracker.step("recover_connection", "passed")
        try:
            yield tracker
            tracker.finish()
        except Exception as exc:
            tracker.finish("failed", connection_step_error(exc))
            raise


def _establish(runtime: AccountRuntime, connected: bool):
    previous = runtime.executor
    if not connected:
        _observe(runtime, "recovering" if runtime.connection_attempted else "connecting")
        if previous is not None:
            runtime._close(previous)
        runtime.disconnected = False
        runtime.reconciled_revision = None
        runtime.executor = runtime._create()

    executor = runtime.executor
    assert executor is not None
    runtime.connection_attempted = True
    replay.bind_replay_resources(runtime, runtime.account, executor)
    _prepare_executor(
        account=runtime.account,
        executor=executor,
        execution_id=uuid4().hex,
        trigger_source="prepare",
        context_kind="account_operation",
        source="connection_prepare",
    )
    if not connected and not _connected(executor):
        if executor.account_config is None:
            raise RuntimeError("执行器缺少账户配置")
        executor._initialize_connection(executor.account_config)
        setattr(executor, "_requires_connection_initialization", False)
    if not _connected(executor):
        raise ConnectionError("账户连接初始化结束，但交易通道尚未就绪")
    revision = getattr(executor, "connection_revision", None)
    runtime._reconcile(executor)
    if revision != getattr(executor, "connection_revision", None):
        raise AccountConnectionUnavailable("核对期间连接已变化，请重新核对")
    if executor is previous and revision != runtime.reconciled_revision:
        runtime.generation += 1
    runtime.reconciled_revision = revision
    runtime.reconciled = True
    runtime.disconnected = False
    runtime.connection_error, runtime.next_connect_at = None, 0
    _observe(runtime, "ok")


def disconnect(runtime: AccountRuntime):
    """主动断开保留用户意愿，只有显式连接可解除。"""
    with runtime.resource_lock:
        runtime.disconnected = True
        executor = runtime.executor
        if executor is not None:
            try:
                try:
                    logout = getattr(executor, "graceful_logout", None)
                    if callable(logout):
                        logout()
                finally:
                    runtime._close(executor)
            except Exception as exc:
                _failed(runtime, exc)
                raise
        runtime.reconciled = False
        runtime.reconciled_revision = None
        runtime.connection_attempted = True
        runtime.connection_error, runtime.next_connect_at = None, 0
        _observe(runtime, "disconnected", "账户连接已主动断开")

"""账户连接准备与核对。只读操作只借用同代已核对的执行器。"""

from __future__ import annotations

import math
import traceback
from contextlib import contextmanager
from functools import partial
from typing import TYPE_CHECKING

from loguru import logger

from axile.channels import get_channel
from axile.common.serialization import parse_input
from axile.executor.algorithms.utils.clock import clock_monotonic, clock_now_iso
from axile.executor.connection_progress import (
    ConnectionProgressTracker,
    connection_progress_scope,
    connection_step_error,
)
from axile.executor.connection_state import (
    ConnectionObservation,
    ConnectionStatus,
    connection_monitor,
    connection_observer_scope,
)
from axile.executor.models.order_channel_health import OrderChannelHealth
from axile.executor.trading_calendar import ShinnyTradingCalendar
from axile.server.account_orders_runtime import terminal_order
from axile.server.account_runtime import replay
from axile.server.account_runtime.quota import ResidentQuota, close_session
from axile.server.connection_state import AccountConnectionUnavailable, connection_config_key
from axile.server.execution.notification_state import record_notification_result
from axile.server.order_submissions import create_order_submission_recorder

if TYPE_CHECKING:
    from axile.executor.abstract_executor.base import AbstractExecutor
    from axile.server.account_runtime.runtime import AccountRuntime

_RECONNECT_COOLDOWN_SECONDS = 30.0


def _create(runtime: AccountRuntime):
    account = runtime.account
    try:
        plugin = get_channel(account.trade_channel)
    except KeyError as exc:
        raise ValueError(f"未注册交易渠道: {account.trade_channel}") from exc
    if plugin.create_executor is None:
        raise ValueError("该渠道不支持交易执行")
    config = parse_input(plugin.account_config_model, {**account.account_config, "channel_type": account.trade_channel})
    executor = plugin.create_executor(config)
    executor.resident_quota = ResidentQuota(runtime, executor)

    def observe(observation):
        if runtime.executor is not executor:
            return
        runtime.state.observe(observation)
        if observation.status == "error":
            executor.account_orders.invalidate("账户连接异常，委托状态待确认")
            replay.sync_replay_connection(runtime, False)

    try:
        if str(account.trade_channel) == "ctp":
            executor.logger = executor.logger.bind(account_id=account.id)
            setattr(
                executor,
                "order_submission_recorder",
                create_order_submission_recorder(runtime.account_id, source="main_program"),
            )
        setattr(executor, "_notification_result_callback", partial(record_notification_result, runtime.account_id))
        setattr(executor, "_requires_connection_initialization", plugin.requires_pre_connect_guard)
        executor.set_trading_calendar(ShinnyTradingCalendar())
        calendar = plugin.descriptor.calendar
        executor.set_channel_calendar(calendar.calendar_id if calendar is not None else None)
        provider = getattr(executor, "set_instrument_catalog_provider", None)
        if provider:
            provider(runtime.catalog)
        connection_monitor(executor).bind(observe)
        runtime.generation += 1
        return executor
    except BaseException:
        try:
            _release(executor)
        except Exception:
            logger.exception("初始化失败后释放渠道资源失败")
        raise


def _release(executor):
    connection_monitor(executor).close()
    try:
        try:
            close_session(executor.get_control_session())
        finally:
            executor.resident_quota.flush_idle(force=True)
    finally:
        stop = getattr(executor, "stop", None)
        release = stop if callable(stop) else getattr(executor, "close", None)
        if callable(release):
            release()


def close(runtime: AccountRuntime):
    """保留尚未核清的订单身份，旧代回调不能更新新连接。"""
    executor = runtime.executor
    if executor is None:
        return
    runtime.unresolved_orders.update((row.symbol, row.order_id) for row in executor.account_orders.snapshot()["data"])
    replay.sync_replay_connection(runtime, False)
    runtime.executor = None
    try:
        runtime.catalog.close()
    finally:
        _release(executor)


def _reconcile(runtime, executor):
    from axile.executor.connection_reconciliation import reconcile_account_connection

    reconcile_account_connection(executor, terminal_order)
    snapshot = executor.account_orders.snapshot()
    active = {(row.symbol, row.order_id) for row in snapshot["data"] if row.is_active()}
    resolved = {(row.symbol, row.order_id) for row in snapshot["resolved"]}
    runtime.unresolved_orders.update((row.symbol, row.order_id) for row in snapshot["data"])
    runtime.unresolved_orders.difference_update(active, resolved)
    for key in tuple(runtime.unresolved_orders):
        if terminal_order(executor, *key) is not None:
            runtime.unresolved_orders.remove(key)
    if runtime.unresolved_orders or not snapshot["complete"] or unhealthy(executor):
        executor.account_orders.invalidate("委托尚未完成核对")
        raise AccountConnectionUnavailable("订单回报通道或跨会话委托尚未核清")


def unhealthy(executor):
    """回报通道失效时禁止新交易，交给账户维护任务核对。"""
    health = getattr(executor, "get_order_channel_health", None)
    return health and health() in (OrderChannelHealth.DOWN, OrderChannelHealth.DEGRADED)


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
    if executor is None or not runtime.ready or unhealthy(executor):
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
        if runtime.ready and not unhealthy(runtime.executor):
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
        close(runtime)
        runtime.disconnected = False
        runtime.reconciled_revision = None
        runtime.executor = _create(runtime)

    executor = runtime.executor
    assert executor is not None
    runtime.connection_attempted = True
    replay.bind_replay_resources(runtime, runtime.account, executor)
    with executor.resident_quota.operation(runtime.account, "connection_prepare"):
        if not connected and not _connected(executor):
            if executor.account_config is None:
                raise RuntimeError("执行器缺少账户配置")
            executor._initialize_connection(executor.account_config)
            setattr(executor, "_requires_connection_initialization", False)
        if not _connected(executor):
            raise ConnectionError("账户连接初始化结束，但交易通道尚未就绪")
        revision = getattr(executor, "connection_revision", None)
        _reconcile(runtime, executor)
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
                    close(runtime)
            except Exception as exc:
                _failed(runtime, exc)
                raise
        runtime.reconciled = False
        runtime.reconciled_revision = None
        runtime.connection_attempted = True
        runtime.connection_error, runtime.next_connect_at = None, 0
        _observe(runtime, "disconnected", "账户连接已主动断开")

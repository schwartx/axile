"""账户连接准备与核对。只读操作只借用同代已核对的执行器。"""

from __future__ import annotations

import json
import math
import traceback
from contextlib import contextmanager
from typing import TYPE_CHECKING

from loguru import logger

from axile.channels import get_channel
from axile.common.serialization import parse_input
from axile.executor.account_orders import AccountEvent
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
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime import replay
from axile.server.account_runtime.orders import terminal_order
from axile.server.account_runtime.quota import close_session
from axile.server.connection_state import AccountConnectionUnavailable, connection_config_key
from axile.server.order_submissions import create_order_submission_recorder

if TYPE_CHECKING:
    from axile.executor.abstract_executor.base import Broker
    from axile.server.account_runtime.runtime import AccountRuntime

_RECONNECT_COOLDOWN_SECONDS = 30.0


def _create(runtime: AccountRuntime) -> None:
    account = runtime.config
    try:
        plugin = get_channel(account.trade_channel)
    except KeyError as exc:
        raise ValueError(f"未注册交易渠道: {account.trade_channel}") from exc
    if plugin.create_executor is None:
        raise ValueError("该渠道不支持交易执行")
    config = parse_input(plugin.account_config_model, {**account.account_config, "channel_type": account.trade_channel})
    # 部分渠道在工厂返回之前已登录并上报 SDK 观察。
    with connection_observer_scope(runtime.state.observe):
        executor = plugin.create_executor(config)
    runtime.broker = executor
    executor.resident_quota = runtime.risk

    def observe(observation):
        if runtime.closing or runtime.disconnected or runtime.broker is not executor:
            return
        runtime.state.observe(observation)
        if observation.status == "error":
            executor.account_orders.invalidate("账户连接异常，委托状态待确认")
            replay.sync_replay_connection(runtime, False)

    topic = pb.WatchRequest
    topics = {
        AccountEvent.QUOTE: (topic.ESTIMATE,),
        AccountEvent.BALANCE: (topic.ASSETS, topic.ESTIMATE),
        AccountEvent.TRADE: (topic.ACTIVITY, topic.ORDERS, topic.ASSETS, topic.ESTIMATE),
        AccountEvent.ORDER: (topic.ORDERS, topic.ACTIVITY, topic.ASSETS, topic.ESTIMATE),
        AccountEvent.FAILURE: (topic.ACTIVITY,),
    }

    def changed(source):
        if runtime.closing or runtime.disconnected or runtime.broker is not executor:
            return
        if source == AccountEvent.SESSION:
            runtime.state.session_changed()
        else:
            runtime.state.notify(*topics[source])

    def market_changed():
        if not runtime.closing and not runtime.disconnected and runtime.broker is executor:
            runtime.state.notify(topic.CONNECTION, topic.ESTIMATE)

    try:
        if str(account.trade_channel) == "ctp":
            executor.logger = executor.logger.bind(account_id=account.id)
            setattr(
                executor,
                "order_submission_recorder",
                create_order_submission_recorder(runtime.account_id, source="main_program"),
            )
        setattr(executor, "_requires_connection_initialization", plugin.requires_pre_connect_guard)
        if bind := getattr(executor, "bind_account", None):
            bind(account, runtime.catalog)
        provider = getattr(executor, "set_instrument_catalog_provider", None)
        if provider:
            provider(runtime.catalog)
        executor.account_orders.on_event = changed
        connection_monitor(executor).on_market_change = market_changed
        connection_monitor(executor).bind(observe)
        runtime.generation += 1
    except BaseException:
        try:
            _release(executor)
        except Exception:
            logger.exception("初始化失败后释放渠道资源失败")
        runtime.broker = None
        raise


def _release(executor):
    connection_monitor(executor).close()
    executor.account_orders.on_event = None
    try:
        try:
            close_session(executor.primary_quota)
        finally:
            executor.resident_quota.flush_idle(force=True)
    finally:
        stop = getattr(executor, "stop", None)
        release = stop if callable(stop) else getattr(executor, "close", None)
        if callable(release):
            release()


def close(runtime: AccountRuntime, orders):
    """保留尚未核清的订单身份，旧代回调不能更新新连接。"""
    executor = runtime.broker
    try:
        if executor is not None:
            runtime.unresolved_orders.update(
                (row.symbol, row.order_id) for row in executor.account_orders.snapshot()["data"]
            )
        if orders is not None:
            if runtime.unresolved_orders:
                temporary = orders.with_suffix(".tmp")
                temporary.write_text(json.dumps(sorted(runtime.unresolved_orders)), encoding="ascii")
                temporary.replace(orders)
            else:
                orders.unlink(missing_ok=True)
        if executor is not None:
            replay.sync_replay_connection(runtime, False)
            runtime.catalog.close()
    finally:
        if executor is not None:
            try:
                _release(executor)
            finally:
                runtime.broker = None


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
    runtime.state.observe(
        ConnectionObservation(status, clock_now_iso(), message, evidence, label, presentation, kind="session")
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
    runtime.connection_error = error
    runtime.next_connect_at = clock_monotonic() + _RECONNECT_COOLDOWN_SECONDS
    _observe(runtime, "cooldown", str(getattr(error, "execution_error", None) or "账户连接准备失败"))


def _connected(executor: Broker) -> bool:
    if getattr(executor, "_requires_connection_initialization", False):
        return False
    return bool(executor._verify_connection())


def require_ready(runtime: AccountRuntime, account):
    """调用方持有资源锁；只读请求不得创建、登录或恢复执行器。"""
    executor = runtime.broker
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


class RestartRequired(ConnectionError):
    """后台恢复需重建已失效的交易会话。"""

    reason_code = "ACCOUNT_RESTART_REQUIRED"


def connect(runtime: AccountRuntime, force: bool, expected: str):
    """账户槽已串行化连接尝试；资源锁隔离同步 SDK 和人工委托操作。"""
    with runtime.resource_lock:
        if runtime.ready and not unhealthy(runtime.broker):
            try:
                executor = require_ready(runtime, runtime.config)
            except AccountConnectionUnavailable:
                if not force:
                    raise
            else:
                _check_day(runtime, executor, expected)
                return
        if not force and clock_monotonic() < runtime.next_connect_at:
            raise unavailable(runtime) from runtime.connection_error

        runtime.reconciled = False
        if getattr(runtime.broker, "connection_recovery_in_progress", False):
            raise AccountConnectionUnavailable("渠道正在恢复连接")
        try:
            connected = runtime.broker is not None and _connected(runtime.broker)
            if runtime.connection_attempted and not connected:
                if not force:
                    raise RestartRequired("交易会话已失效，需重建账户进程")
                _release_session(runtime)
            with _progress(runtime, connected) as tracker:
                _establish(runtime, connected)
                tracker.step("ready", "running")
                tracker.step("ready", "passed")
        except RestartRequired:
            raise
        except Exception as exc:
            _failed(runtime, exc)
            raise
        _check_day(runtime, runtime.broker, expected)


def _check_day(runtime, executor, expected):
    if expected and str(runtime.config.trade_channel) == "ctp" and executor._trading_day != expected:
        raise AccountConnectionUnavailable("柜台交易日与预期不符")


@contextmanager
def _progress(runtime, connected):
    monitor = getattr(runtime.broker, "_connection_monitor", None)
    tracker = getattr(monitor, "progress", None)
    if not connected or tracker is None or tracker.run.status != "running":
        tracker = ConnectionProgressTracker(
            str(runtime.config.trade_channel),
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
    if not connected:
        _observe(runtime, "connecting")
        runtime.connection_attempted = True
        runtime.disconnected = False
        runtime.reconciled_revision = None
        _create(runtime)

    executor = runtime.broker
    assert executor is not None
    with runtime.risk.operation(runtime.config, "connection_prepare"):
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
        if connected and revision != runtime.reconciled_revision:
            runtime.generation += 1
        runtime.reconciled_revision = revision
        runtime.reconciled = True
        runtime.disconnected = False
        runtime.connection_error, runtime.next_connect_at = None, 0
        _observe(runtime, "ok")


def _release_session(runtime: AccountRuntime):
    # 先交接未决委托和额度，再允许同一进程创建下一代 Broker。
    try:
        close(runtime, None)
    except BaseException:
        runtime.retired = True
        raise
    runtime.connection_attempted = False
    runtime.reconciled_revision = None


def disconnect(runtime: AccountRuntime):
    """释放当前会话，下次交易按需连接。"""
    with runtime.resource_lock:
        runtime.disconnected = True
        runtime.reconciled = False
        runtime.connection_error, runtime.next_connect_at = None, 0
        _observe(runtime, "disconnected", "账户连接已主动断开")
        logout = getattr(runtime.broker, "graceful_logout", None)
        try:
            if callable(logout):
                logout()
        finally:
            _release_session(runtime)

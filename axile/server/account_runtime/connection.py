"""账户连接准备与核对。只读操作只借用同代已核对的交易账户。"""

from __future__ import annotations

import json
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
)
from axile.ledger import AccountEvent, Ledger
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime import replay
from axile.server.account_runtime.orders import terminal_order
from axile.server.account_runtime.quota import close_session
from axile.server.connection_state import AccountConnectionUnavailable, connection_config_key

if TYPE_CHECKING:
    from axile.server.account_runtime.runtime import AccountRuntime

RECONNECT_COOLDOWN_SECONDS = 30.0


def _create(runtime: AccountRuntime) -> None:
    account = runtime.config
    try:
        plugin = get_channel(account.trade_channel)
    except KeyError as exc:
        raise ValueError(f"未注册交易渠道: {account.trade_channel}") from exc
    if plugin.create_broker is None or plugin.bind_channel is None or plugin.read_assets is None:
        raise ValueError("该渠道不支持交易执行")
    config = parse_input(plugin.account_config_model, {**account.account_config, "channel_type": account.trade_channel})
    ledger = Ledger()
    broker = plugin.create_broker(config)
    _bind_channel(runtime, plugin, broker, ledger)
    if str(account.trade_channel) == "ctp":
        runtime.logger = runtime.logger.bind(account_id=account.id)
    if bind := getattr(broker, "bind_account", None):
        bind(account, runtime.catalog)
    _bind_notifications(runtime, broker, ledger)
    runtime.generation += 1


def _uncertain(ledger):
    if ledger.complete or not ledger.error:
        ledger.orders_uncertain("账户连接异常，委托状态待确认")


def recovery_delay(runtime):
    """异常会话只等 SDK 回调、冷却结束或下一交易窗。"""
    from axile.server.account_runtime.schedule import opening_delay

    if runtime.ready or (runtime.broker is not None and runtime.broker.connection_recovery_in_progress()):
        return None
    if runtime.unresolved_orders or (runtime.ledger and runtime.ledger.order_snapshot()[0]):
        return 0
    return opening_delay(runtime.config)


def _bind_notifications(runtime, broker, ledger):
    """按连接隔离柜台状态和账本变化。"""

    def observe(observation):
        if runtime.closing or runtime.disconnected or runtime.ledger is not ledger:
            return
        runtime.state.observe(observation)
        if observation.status == "error" or (observation.status == "recovering" and runtime.state.needs_reconciliation):
            _uncertain(ledger)
        if observation.status == "error":
            replay.sync_replay_connection(runtime, False)

    topic = pb.WatchRequest
    topics = {
        AccountEvent.QUOTE: (topic.ESTIMATE,),
        AccountEvent.BALANCE: (topic.ASSETS, topic.ESTIMATE),
        AccountEvent.ORDER: (topic.ORDERS, topic.ACTIVITY, topic.ASSETS, topic.ESTIMATE),
        AccountEvent.FAILURE: (topic.ACTIVITY,),
    }

    def changed(source):
        if runtime.closing or runtime.disconnected or runtime.ledger is not ledger:
            return
        if source == AccountEvent.SESSION:
            runtime.state.session_changed()
        else:
            runtime.state.notify(*topics[source])

    def market_changed():
        if not runtime.closing and not runtime.disconnected and runtime.ledger is ledger:
            runtime.state.notify(topic.CONNECTION, topic.ESTIMATE)

    ledger.on_event = changed
    broker.connection.on_market_change = market_changed
    broker.connection.bind(observe)


def _release(runtime):
    broker, ledger = runtime.broker, runtime.ledger
    runtime.broker = runtime.ledger = None
    runtime.plugin = None
    runtime.equity = None
    runtime._callback_dispatcher = None
    runtime.risk.request_links = None
    if ledger is not None:
        ledger.on_change = ledger.on_event = ledger.on_disconnect = None
    if broker is None:
        return
    runtime.state.cancel_observations.clear()
    try:
        try:
            close_session(runtime.risk.primary)
        finally:
            runtime.risk.primary = None
            runtime.risk.flush_idle(force=True)
    finally:
        broker.close()


def close(runtime: AccountRuntime, orders):
    """保留尚未核清的订单身份，旧代回调不能更新新连接。"""
    try:
        if runtime.ledger is not None:
            runtime.unresolved_orders.update((row.symbol, row.order_id) for row in runtime.ledger.order_snapshot()[0])
        if orders is not None:
            if runtime.unresolved_orders:
                temporary = orders.with_suffix(".tmp")
                temporary.write_text(json.dumps(sorted(runtime.unresolved_orders)), encoding="ascii")
                temporary.replace(orders)
            else:
                orders.unlink(missing_ok=True)
        if runtime.broker is not None:
            replay.sync_replay_connection(runtime, False)
            if runtime.catalog is not None:
                runtime.catalog.close()
    finally:
        _release(runtime)


def _reconcile(runtime):
    from axile.executor.connection_reconciliation import reconcile_account_connection

    reconcile_account_connection(runtime, terminal_order)
    snapshot = runtime.ledger.order_view()
    active = {(row.symbol, row.order_id) for row in snapshot["data"] if row.is_active()}
    resolved = {(row.symbol, row.order_id) for row in snapshot["resolved"]}
    runtime.unresolved_orders.update((row.symbol, row.order_id) for row in snapshot["data"])
    runtime.unresolved_orders.difference_update(active, resolved)
    for key in tuple(runtime.unresolved_orders):
        if terminal_order(runtime, *key) is not None:
            runtime.unresolved_orders.remove(key)
    if (
        runtime.unresolved_orders
        or not snapshot["complete"]
        or not runtime.broker.is_connected()
        or runtime.ledger.error
    ):
        runtime.ledger.orders_uncertain("委托尚未完成核对")
        raise AccountConnectionUnavailable("订单回报通道或跨会话委托尚未核清")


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
    runtime.next_connect_at = clock_monotonic() + RECONNECT_COOLDOWN_SECONDS
    _observe(runtime, "cooldown", str(getattr(error, "execution_error", None) or "账户连接准备失败"))


def require_ready(runtime: AccountRuntime, account):
    """调用方持有资源锁；只读请求不得创建、登录或恢复交易账户。"""
    if not runtime.ready:
        raise AccountConnectionUnavailable("账户尚未完成核对")
    if (
        account.id != runtime.account_id
        or connection_config_key(account.trade_channel, account.account_config) != runtime.state.binding.config_key
    ):
        raise unavailable(runtime)
    try:
        connected = runtime.broker.is_connected()
    except Exception as exc:
        _uncertain(runtime.ledger)
        _failed(runtime, exc)
        raise unavailable(runtime) from exc
    # 检查连接时可能触发断流回调，交由已有恢复流程核对，避免额外冷却。
    if not runtime.ready:
        raise AccountConnectionUnavailable("账户尚未完成核对")
    if connected:
        return
    _uncertain(runtime.ledger)
    _failed(runtime, ConnectionError("账户交易连接已断开"))
    raise unavailable(runtime) from runtime.connection_error


class RestartRequired(ConnectionError):
    """后台恢复需重建已失效的交易会话。"""

    reason_code = "ACCOUNT_RESTART_REQUIRED"


def connect(runtime: AccountRuntime, force: bool):
    """账户槽已串行化连接尝试；资源锁隔离同步 SDK 和人工委托操作。"""
    with runtime.resource_lock:
        if runtime.ready:
            try:
                require_ready(runtime, runtime.config)
            except AccountConnectionUnavailable:
                if not force:
                    raise
            else:
                return
        if not force and clock_monotonic() < runtime.next_connect_at:
            raise unavailable(runtime) from runtime.connection_error

        runtime.reconciled = False
        if runtime.broker is not None and runtime.broker.connection_recovery_in_progress():
            raise AccountConnectionUnavailable("渠道正在恢复连接")
        try:
            connected = runtime.broker is not None and runtime.broker.is_connected()
            if runtime.connection_attempted and not connected:
                if not force:
                    raise RestartRequired("交易会话已失效，需重建账户进程")
                _release_session(runtime)
            with _progress(runtime, connected) as tracker:
                try:
                    _establish(runtime, connected)
                except BaseException:
                    if not connected and runtime.broker is not None:
                        try:
                            close(runtime, None)
                        except Exception:
                            runtime.retired = True
                            logger.exception("初始化失败后释放账户资源失败")
                    raise
                tracker.step("ready", "running")
                tracker.step("ready", "passed")
        except RestartRequired:
            raise
        except Exception as exc:
            _failed(runtime, exc)
            raise


@contextmanager
def _progress(runtime, connected):
    tracker = runtime.broker.connection.progress if connected else None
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

    with runtime.risk.operation(runtime.config, "connection_prepare") as guard:
        if not connected:
            runtime.broker.connect(request=guard.dispatch)
        if not runtime.broker.is_connected():
            raise ConnectionError("账户连接初始化结束，但交易通道尚未就绪")
        revision = runtime.broker.connection_revision()
        _reconcile(runtime)
        if revision != runtime.broker.connection_revision():
            raise AccountConnectionUnavailable("核对期间连接已变化，请重新核对")
        if connected and revision != runtime.reconciled_revision:
            runtime.generation += 1
        runtime.reconciled_revision = revision
        runtime.reconciled = True
        runtime.disconnected = False
        runtime.connection_error, runtime.next_connect_at = None, 0
        _observe(runtime, "ok")


def _release_session(runtime: AccountRuntime):
    # 先交接未决委托和额度，再允许同一进程创建下一代柜台连接。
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
        _release_session(runtime)


def _bind_channel(runtime, plugin, broker, ledger):
    """一次连接只绑定当前代的柜台、回报和行情。"""
    from axile.executor.callbacks import CallbackDispatcher, on_quote

    runtime.plugin = plugin
    runtime.broker = broker
    runtime.ledger = ledger
    runtime.logger = logger
    runtime._callback_dispatcher = CallbackDispatcher()
    broker.on_quote = partial(on_quote, runtime, ledger)
    runtime.equity = plugin.bind_channel(runtime)
    ledger.on_disconnect = partial(interrupt, runtime, ledger)


def interrupt(runtime, ledger, reason):
    """断线时中断当前执行并唤醒这次连接的额度等待者。"""
    if runtime.ledger is not ledger:
        return
    if runtime.executor:
        runtime.executor.controller.disconnect(reason)
    with ledger.control_lock:
        for event in ledger.control_signals.values():
            event.set()

"""账户连接准备与核对。只读操作只借用同代已核对的交易账户。"""

from __future__ import annotations

import asyncio
import math
import traceback
from contextlib import ExitStack, contextmanager
from functools import partial
from typing import TYPE_CHECKING

from loguru import logger

from axile.channels import get_channel
from axile.common.serialization import from_payload, parse_input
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
from axile.ledger import AccountEvent
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.orders import settle_cancellations
from axile.server.connection_state import AccountConnectionUnavailable, connection_config_key

if TYPE_CHECKING:
    from axile.executor.broker import Broker
    from axile.server.account_runtime.runtime import AccountRuntime

RECONNECT_COOLDOWN_SECONDS = 30.0


def _create(runtime: AccountRuntime) -> Broker:
    account = runtime.config
    try:
        plugin = get_channel(account.trade_channel)
    except KeyError as exc:
        raise ValueError(f"未注册交易渠道: {account.trade_channel}") from exc
    create_broker = plugin.trading_broker_factory
    if create_broker is None:
        raise ValueError("该渠道不支持交易执行")
    config = parse_input(plugin.account_config_model, {**account.account_config, "channel_type": account.trade_channel})
    broker = create_broker(config)
    _bind_channel(runtime, plugin, broker)
    _bind_notifications(runtime)
    return broker


def _uncertain(ledger):
    if ledger.complete or not ledger.error:
        ledger.orders_uncertain("账户连接异常，委托状态待确认")


def ready_broker(runtime: AccountRuntime):
    """只返回已核对的当前柜台会话，SDK 自行恢复期间不可用。"""
    broker = runtime.broker
    if (
        not runtime.retired
        and not runtime.closing
        and broker is not None
        and not runtime.state.disconnected
        and runtime.connection_error is None
        and not runtime.state.needs_reconciliation
        and runtime.reconciled_revision == broker.connection_revision()
        and not broker.connection_recovery_in_progress()
        and not runtime.ledger.error
    ):
        return broker
    return None


def recovery_delay(runtime):
    """异常会话只等 SDK 回调、冷却结束或下一交易窗。"""
    from axile.server.account_runtime.schedule import opening_delay

    if runtime.ready or (runtime.broker is not None and runtime.broker.connection_recovery_in_progress()):
        return None
    if runtime.ledger.has_outstanding_orders:
        return 0
    return opening_delay(runtime.config)


def _bind_notifications(runtime):
    """按连接隔离柜台状态和账本变化。"""
    broker, ledger = runtime.broker, runtime.ledger

    def active():
        return not runtime.closing and not runtime.state.disconnected and runtime.broker is broker

    def observe(observation):
        if not active():
            return
        runtime.state.observe(observation)
        if observation.status == "error" or (observation.status == "recovering" and runtime.state.needs_reconciliation):
            _uncertain(ledger)
        if observation.status == "error":
            runtime.replay_recorder.attach(None)

    topic = pb.WatchRequest
    topics = {
        AccountEvent.QUOTE: (topic.ESTIMATE,),
        AccountEvent.BALANCE: (topic.ASSETS, topic.ESTIMATE),
        AccountEvent.ORDER: (topic.ORDERS, topic.ACTIVITY, topic.ASSETS, topic.ESTIMATE),
        AccountEvent.FAILURE: (topic.ACTIVITY, topic.ORDERS),
    }

    def changed(source):
        if not active():
            return
        if runtime.state.cancel_commands and source in (AccountEvent.ORDER, AccountEvent.FAILURE):
            runtime.state.loop.call_soon_threadsafe(settle_cancellations, runtime)
        if source == AccountEvent.SESSION:
            runtime.state.session_changed()
        else:
            runtime.state.notify(*topics[source])

    def market_changed():
        if active():
            runtime.state.notify(topic.CONNECTION, topic.ESTIMATE)

    ledger.on_event = changed
    broker.connection.on_market_change = market_changed
    broker.connection.bind(observe)


def close(runtime: AccountRuntime):
    """先停柜台并排空已接收的回报，旧回调只在解绑后失效。"""
    broker = runtime.broker
    if broker is None:
        return
    ledger = runtime.ledger

    def unbind():
        runtime.broker = None
        runtime.plugin = runtime.equity = runtime._callback_dispatcher = None
        ledger.on_change = ledger.on_event = ledger.on_disconnect = None

    with ExitStack() as cleanup:
        cleanup.callback(runtime.risk.close)
        cleanup.callback(runtime.replay_recorder.attach, None)
        cleanup.callback(ledger.disconnected, "账户连接已释放")
        cleanup.callback(unbind)
        cleanup.callback(broker.close)
        runtime.catalog.close()


def _reconcile(runtime):
    from axile.executor.connection_reconciliation import reconcile_account_connection

    reconcile_account_connection(runtime)
    # 使用钱包余额校准的渠道不会随持仓返回逐笔，重连时补查柜台可见窗口。
    if runtime.plugin.history_trades is not None:
        from axile.server.account_runtime.activity import sync_activity

        for issue in sync_activity(runtime, None, frozenset({pb.TRADES})):
            logger.warning("账户成交补查未完成 {}", issue)
    snapshot = runtime.ledger.order_view()
    if not snapshot["complete"] or not runtime.broker.is_connected() or runtime.ledger.error:
        runtime.ledger.orders_uncertain("委托尚未完成核对")
        raise AccountConnectionUnavailable("订单回报通道或跨会话委托尚未核清")


def _observe(runtime: AccountRuntime, status: ConnectionStatus, message: str | None = None) -> None:
    runtime.replay_recorder.attach(runtime.ledger if status == "ok" else None)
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
    if runtime.state.disconnected:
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
    _advance_day(runtime)
    broker = ready_broker(runtime)
    if broker is None:
        raise AccountConnectionUnavailable("账户尚未完成核对")
    _confirm_connection(runtime, account, broker)


def _confirm_connection(runtime, account, broker):
    if (
        account.id != runtime.account_id
        or connection_config_key(account.trade_channel, account.account_config) != runtime.state.binding.config_key
    ):
        raise unavailable(runtime)
    try:
        connected = broker.is_connected()
    except Exception as exc:
        _uncertain(runtime.ledger)
        _failed(runtime, exc)
        raise unavailable(runtime) from exc
    # 检查连接时可能触发断流回调，交由已有恢复流程核对，避免额外冷却。
    if ready_broker(runtime) is not broker:
        raise AccountConnectionUnavailable("账户尚未完成核对")
    if connected:
        return
    _uncertain(runtime.ledger)
    _failed(runtime, ConnectionError("账户交易连接已断开"))
    raise unavailable(runtime) from runtime.connection_error


class RestartRequired(ConnectionError):
    """后台恢复需重建已失效的交易会话。"""

    reason_code = "ACCOUNT_RESTART_REQUIRED"


async def maintain(runtime: AccountRuntime):
    """仅在会话异常时恢复。后台重试节流与柜台连接失败的冷却各自生效。"""
    if (
        (runtime.broker is None and runtime.connection_error is None)
        or runtime.state.disconnected
        or runtime.closing
        or runtime.task
        or runtime.ready
    ):
        return None
    due = max(runtime.retry_at, runtime.next_connect_at)
    if due > clock_monotonic():
        return due
    try:
        delay = await asyncio.to_thread(recovery_delay, runtime)
        if delay is None:
            return None
        if delay > 0:
            return clock_monotonic() + delay
        if runtime.task or runtime.slot.locked() or runtime.state.disconnected or runtime.retired or runtime.closing:
            return clock_monotonic()
        runtime.retry_at = clock_monotonic() + RECONNECT_COOLDOWN_SECONDS
        await runtime.connect()
    except RestartRequired:
        raise
    except Exception:
        logger.exception("账户核对未完成 account_id={}", runtime.account_id)
        runtime.retry_at = clock_monotonic() + RECONNECT_COOLDOWN_SECONDS
        return runtime.retry_at
    return None


async def connect(runtime: AccountRuntime, force: bool, *, connect_account: bool, cooldown: float):
    """串行连接。显式终端登录与柜台初始化各自享有完整超时。"""
    from axile.server.native_store import native_call

    if connect_account and not force:
        raise ValueError("登录交易账户需要显式连接")
    # 等锁期间刚发生的失败不能被同批请求绕过。
    if runtime.next_connect_at > cooldown and clock_monotonic() < runtime.next_connect_at:
        raise unavailable(runtime) from runtime.connection_error
    if connect_account:
        plugin = get_channel(runtime.config.trade_channel)
        if plugin.connect_account is None:
            raise NotImplementedError("当前渠道不支持连接交易账户")
        config = from_payload(plugin.account_config_model, runtime.config.account_config)
        await native_call(plugin.connect_account, config)
    await native_call(_connect, runtime, force)


def _advance_day(runtime):
    """无柜台交易日事件的渠道在操作入口换日，先于核对、额度和执行绑定。"""
    channel = runtime.channel_type
    if channel not in ("gm", "tq"):
        return
    from zoneinfo import ZoneInfo

    from axile.common.trading_calendar import trading_day
    from axile.executor.algorithms.utils.clock import clock_now

    local = clock_now(tz=ZoneInfo("Asia/Shanghai")).replace(tzinfo=None)
    day = trading_day(local) if channel == "tq" else local.date()
    if runtime.ledger.trading_day(day.strftime("%Y%m%d")):
        runtime.reconciled_revision = None


def _connect(runtime: AccountRuntime, force: bool):
    """账户槽已串行化连接尝试；资源锁隔离同步 SDK 和人工委托操作。"""
    with runtime.resource_lock:
        _advance_day(runtime)
        if (broker := ready_broker(runtime)) is not None:
            try:
                _confirm_connection(runtime, runtime.config, broker)
            except AccountConnectionUnavailable:
                if not force:
                    raise
            else:
                return
        if not force and clock_monotonic() < runtime.next_connect_at:
            raise unavailable(runtime) from runtime.connection_error

        broker = runtime.broker
        if broker is not None and broker.connection_recovery_in_progress():
            raise AccountConnectionUnavailable("渠道正在恢复连接")
        try:
            connected = broker if broker is not None and broker.is_connected() else None
            if connected is None and (broker is not None or runtime.connection_error is not None):
                if not force:
                    raise RestartRequired("交易会话已失效，需重建账户进程")
                _release_session(runtime)
            with _progress(runtime, connected) as tracker:
                try:
                    _establish(runtime, connected)
                except BaseException:
                    if connected is None and runtime.broker is not None:
                        try:
                            close(runtime)
                        except Exception:
                            runtime.retire()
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
    tracker = connected.connection.progress if connected is not None else None
    if tracker is None or tracker.run.status != "running":
        tracker = ConnectionProgressTracker(
            str(runtime.config.trade_channel),
            "recovery" if connected is not None else "connect",
            observer=lambda data: runtime.state.observe(
                ConnectionObservation("connecting", clock_now_iso(), kind="progress", progress=data)
            ),
        )
    with connection_progress_scope(tracker):
        if connected is not None:
            tracker.step("recover_connection", "running")
            tracker.step("recover_connection", "passed")
        try:
            yield tracker
            tracker.finish()
        except Exception as exc:
            tracker.finish("failed", connection_step_error(exc))
            raise


def _establish(runtime: AccountRuntime, connected: Broker | None):
    broker = connected
    if broker is None:
        _observe(runtime, "connecting")
        runtime.reconciled_revision = None
        broker = _create(runtime)

    with runtime.risk.operation(runtime.config, "connection_prepare") as guard:
        if connected is None:
            broker.connect(request=guard.dispatch)
        if not broker.is_connected():
            raise ConnectionError("账户连接初始化结束，但交易通道尚未就绪")
        revision = broker.connection_revision()
        _reconcile(runtime)
        if runtime.broker is not broker or revision != broker.connection_revision():
            raise AccountConnectionUnavailable("核对期间连接已变化，请重新核对")
        if revision != runtime.reconciled_revision:
            runtime.state.cancel_commands = {}
            runtime.generation += 1
        runtime.reconciled_revision = revision
        runtime.connection_error, runtime.next_connect_at, runtime.retry_at = None, 0, 0
        _observe(runtime, "ok")


def _release_session(runtime: AccountRuntime):
    # 先释放旧柜台和额度，再创建下一代连接。
    try:
        close(runtime)
    except BaseException:
        runtime.retire()
        raise
    runtime.reconciled_revision = None


def disconnect(runtime: AccountRuntime):
    """释放当前会话，下次交易按需连接。"""
    with runtime.resource_lock:
        runtime.connection_error, runtime.next_connect_at, runtime.retry_at = None, 0, 0
        _release_session(runtime)
        _observe(runtime, "disconnected", "账户连接已主动断开")


def _bind_channel(runtime, plugin, broker):
    """一次连接只绑定当前代的柜台、回报和行情。"""
    from axile.executor.callbacks import CallbackDispatcher, on_quote

    ledger = runtime.ledger
    runtime.plugin = plugin
    runtime.broker = broker
    runtime.logger = logger
    runtime._callback_dispatcher = CallbackDispatcher()
    broker.on_quote = partial(on_quote, runtime, ledger)
    runtime.equity = plugin.bind_channel(runtime)

    # 旧柜台可能已取走回调，关闭后仍会到达。
    def current(callback):
        def deliver(*args, **kwargs):
            if runtime.broker is broker:
                return callback(*args, **kwargs)

        return deliver

    broker.on_order = current(broker.on_order)
    broker.on_trade = current(broker.on_trade)
    broker.on_account_change = current(broker.on_account_change)
    broker.on_connection = current(broker.on_connection)
    broker.on_quote = current(broker.on_quote)
    ledger.on_disconnect = partial(interrupt, runtime, broker)


def interrupt(runtime, broker, reason):
    """断线时中断当前执行并唤醒这次连接的额度等待者。"""
    if runtime.broker is not broker:
        return
    if runtime.executor and runtime.executor.execution_context:
        runtime.executor.controller.disconnect(reason)
    runtime.risk.interrupt()

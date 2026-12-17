# -*- coding: utf-8 -*-
"""
Axile GM Callback Bridge Strategy.

这是策略桥接器使用的固定策略文件，用于接收掘金的回调事件。
由 GMStrategyBridge 动态调用。
"""

# pyright: reportAttributeAccessIssue=false, reportUndefinedVariable=false, reportCallIssue=false, reportArgumentType=false

import queue
import time
from datetime import datetime
from typing import Any, TypeAlias

from gm.api import *  # type: ignore  # noqa: F401, F403
from gm.api._errors import GmError
from gm.csdk.c_sdk import TickLikeDict2  # type: ignore
from gm.model import DictLikeAccountStatus, DictLikeExecRpt, DictLikeOrder  # type: ignore
from gm.model.storage import Context  # type: ignore

from axile.executor import replay as recording
from axile.executor.algorithms.utils.clock import clock_monotonic
from axile.executor.gm import replay
from axile.executor.gm.common import (
    AccConnectionState,
    convert_gm_trade_to_trade_record,
    from_gm_price,
)
from axile.executor.gm.connection import (
    GMAccountNotFoundError,
    GMAccountStartupError,
    report_account_status,
    report_gm_failure,
    report_runtime_failure,
)
from axile.executor.gm.core.api_bridge import GM_MARKET_OPERATIONS, GMApiBridge, GMBridgeOperation
from axile.executor.gm.core.bridge_context import GMStrategyRuntimeContext, get_gm_strategy_runtime_context
from axile.executor.gm.core.callback_dispatcher import GMRuntimeLogLevel
from axile.executor.market_data_validation import MarketDataUnavailableError
from axile.executor.models.unified_order import TradeRecord, UnifiedOrder
from axile.executor.models.unified_price import UnifiedPriceData

_StartupDetailValue: TypeAlias = str | int | float | bool | None


def _get_bridge_context() -> GMStrategyRuntimeContext | None:
    """返回当前 GM bridge 已注册的运行时上下文."""
    return get_gm_strategy_runtime_context()


def _capture_replay_receipt() -> tuple[object | None, recording.ReplayReceipt | None]:
    """在回调入口固定账户观察者，不依赖算法监听器。"""
    context = _get_bridge_context()
    owner = getattr(getattr(context, "dispatcher", None), "_replay_owner", None)
    return owner, recording.capture_receipt(owner)


def _observe_replay_connection(receipt: recording.ReplayReceipt | None, reason: str, connected: bool) -> None:
    """连接恢复不证明订单已完整同步，失效只交付原录制段。"""
    recording.observe_receipt(
        receipt,
        "/connection",
        {
            "source": "gm.connection",
            "connected": connected,
            "available": connected,
            "synchronized": False,
            "reason": reason,
        },
    )


def _observe_replay_tick(owner: object, receipt: recording.ReplayReceipt | None, tick: object) -> None:
    """代码解析也属于录制旁路，异常不能跳过正常 tick 分发。"""
    if receipt is None:
        return
    try:
        symbol = replay.symbol(tick)
        if symbol:
            replay.capture(owner, f"/quote/{symbol}", lambda: replay.quote(tick, source="gm.tick"), receipt=receipt)
    except Exception:  # noqa: BLE001 - 代码解析故障仍交付原观察者
        recording.observe_receipt(
            receipt, "/connection", {"source": "gm.replay", "available": False, "reason": "normalization_failed"}
        )


def _observe_native_request(request, phase: str, *, result: object = None, error: BaseException | None = None) -> None:
    """仅在实际消费队列时记录原生动作，取消或过期请求不冒充已发送。"""
    if request.operation not in {"order_volume", "order_cancel"}:
        return
    replay.capture(
        request.replay_owner,
        "/command",
        lambda: replay.command(
            request.operation,
            request.kwargs,
            phase=phase,
            command_id=request.replay_command_id,
            result=result,
            error_type=type(error).__name__ if error is not None else None,
        ),
        receipt=request.replay_receipt,
    )


def _get_bridge_stats() -> dict[str, int] | None:
    """返回 bridge 共享统计信息."""
    context = _get_bridge_context()
    if context is None:
        return None
    return context.stats


def _update_startup_phase(phase: str, **details: _StartupDetailValue) -> None:
    """记录 GM bridge startup phase，供主线程超时诊断使用."""
    context = _get_bridge_context()
    if context is None:
        return
    state = context.startup_state

    entry: dict[str, _StartupDetailValue] = {"phase": phase, "ts": time.time()}
    if details:
        entry.update(details)

    history = state.setdefault("history", [])
    if isinstance(history, list):
        history.append(entry)
    state["phase"] = phase
    state["last"] = entry


def _increment_error_stat() -> None:
    """增加 bridge 错误统计计数."""
    stats = _get_bridge_stats()
    if stats:
        stats["errors"] += 1


def _emit_runtime_log(level: GMRuntimeLogLevel, message: str) -> None:
    """
    输出 GM runtime 日志.

    Parameters
    ----------
    level : GMRuntimeLogLevel
        日志级别。
    message : str
        日志正文。

    Notes
    -----
    仅 ``error`` 级别保留 ``print`` 输出；其余级别静默，
    与旧分发器可用时的可观测行为一致。
    """
    if level == "error":
        print(message, flush=True)


def _convert_order_to_unified(order: DictLikeOrder) -> UnifiedOrder:
    """将GM订单对象转换为统一订单模型."""
    from axile.executor.gm.common import convert_gm_order_to_unified

    fields = (
        "cl_ord_id",
        "order_id",
        "ex_ord_id",
        "symbol",
        "side",
        "order_type",
        "volume",
        "price",
        "status",
        "filled_volume",
        "filled_vwap",
        "filled_amount",
        "created_at",
        "updated_at",
        "account_id",
        "order_style",
        "order_business",
        "position_effect",
        "position_side",
        "ord_rej_reason",
        "ord_rej_reason_detail",
        "order_duration",
        "order_qualifier",
        "stop_price",
        "value",
        "percent",
        "target_volume",
        "target_value",
        "target_percent",
        "algo_order_id",
    )
    raw = (
        dict(order)
        if hasattr(order, "__iter__")
        else {key: getattr(order, key) for key in fields if hasattr(order, key)}
    )
    return convert_gm_order_to_unified(raw)


def _convert_execrpt_to_trade(execrpt: DictLikeExecRpt) -> TradeRecord | None:
    """将GM执行回报转换为统一成交记录."""
    trade_time = execrpt.created_at
    if isinstance(trade_time, datetime):
        trade_time = trade_time.isoformat()

    trade = convert_gm_trade_to_trade_record(
        {
            "exec_id": getattr(execrpt, "exec_id", None),
            "cl_ord_id": getattr(execrpt, "cl_ord_id", None),
            "order_id": getattr(execrpt, "order_id", None),
            "symbol": str(getattr(execrpt, "symbol", "") or ""),
            "created_at": str(trade_time) if trade_time else "",
            "exec_type": getattr(execrpt, "exec_type", None),
            "commission": getattr(execrpt, "commission", None),
            "side": getattr(execrpt, "side", None),
            "position_effect": getattr(execrpt, "position_effect", None),
            "volume": getattr(execrpt, "volume", None),
            "price": getattr(execrpt, "price", None),
            "account_id": getattr(execrpt, "account_id", None),
        }
    )
    if trade is None:
        return None
    if hasattr(execrpt, "__iter__"):
        trade.extra["raw_trade_data"].update(dict(execrpt))
    return trade


def _convert_tick_to_unified(tick: TickLikeDict2) -> UnifiedPriceData:
    """将GM tick数据转换为统一价格数据."""
    quotes = getattr(tick, "quotes", []) or []
    bid_prices: list[float] = [q.bid_p for q in quotes if hasattr(q, "bid_p") and q.bid_p > 0]
    ask_prices: list[float] = [q.ask_p for q in quotes if hasattr(q, "ask_p") and q.ask_p > 0]
    bid_volumes: list[float] = [q.bid_v for q in quotes if hasattr(q, "bid_p") and q.bid_p > 0]
    ask_volumes: list[float] = [q.ask_v for q in quotes if hasattr(q, "ask_p") and q.ask_p > 0]

    created_at = getattr(tick, "created_at", None)
    if isinstance(created_at, datetime):
        dt_str = created_at.strftime("%Y-%m-%d %H:%M:%S.%f")[:-3]
        timestamp_ms = int(created_at.timestamp() * 1000)
    else:
        dt_str = str(created_at) if created_at else ""
        timestamp_ms = 0

    return from_gm_price(
        {
            "symbol": str(getattr(tick, "symbol", "")),
            "price": float(getattr(tick, "price", 0)),
            "bid_price": bid_prices,
            "ask_price": ask_prices,
            "bid_volume": bid_volumes,
            "ask_volume": ask_volumes,
            "volume": getattr(tick, "last_volume", None),
            "timestamp": timestamp_ms,
            "dt": dt_str,
        },
        include_raw_data=False,
    )


def init(_context: Context) -> None:
    """策略初始化."""
    _update_startup_phase("init_entered")
    context = _get_bridge_context()
    timer_result = timer(_process_bridge_requests, period=1, start_delay=0)  # noqa: F405
    timer_status = int(timer_result.get("status", 0))
    if timer_status != 0:
        raise RuntimeError(f"GM bridge 请求定时器启动失败: status={timer_status}")
    timer_id = int(timer_result.get("timer_id", 0))
    if context is not None:
        context.timer_id = timer_id
    _update_startup_phase("timer_started", timer_id=timer_id)

    # 订阅行情（如果有配置）
    subscribe_symbols = [] if context is None else list(context.subscribe_symbols)
    if subscribe_symbols:
        for symbol in subscribe_symbols:
            subscribe(symbols=symbol, frequency="tick")  # noqa: F405
            _emit_runtime_log("info", f"订阅行情: {symbol}")
    _update_startup_phase("subscriptions_ready", subscribed_count=len(subscribe_symbols or []))

    # init 回调可能发生在 SDK 账户加载之前；在事件泵的首次定时回调中验证账户。
    if context is not None:
        context.strategy_initialized = True
        if context.connection_monitor is not None:
            context.connection_monitor.step("runtime", "passed")
            context.connection_monitor.step("account_login", "running")
        _update_startup_phase("account_validation_pending")

    # 记录初始化
    _emit_runtime_log("info", "策略初始化完成，等待交易账户登录确认")


def _apply_account_startup_status(context: GMStrategyRuntimeContext, status: dict) -> None:
    """只有已登录账户可以打开就绪门，首次断开快照不作为最终失败原因。"""
    state = status.get("state", 0)
    context.startup_state["account_state"] = state
    _update_startup_phase("account_status_checked", account_state=state)
    if state != AccConnectionState.DISCONNECTED:
        context.account_disconnected_at = None
    if state == AccConnectionState.LOGGEDIN:
        if context.connection_monitor is not None:
            context.connection_monitor.succeeded()
        if context.strategy_initialized:
            context.account_was_ready = True
            if context.connection_monitor is not None:
                context.connection_monitor.step("account_login", "passed")
            context.ready_event.set()
            _update_startup_phase("ready_signaled", account_state=state)
    elif state == AccConnectionState.DISCONNECTED:
        disconnected_at = getattr(context, "account_disconnected_at", None)
        if disconnected_at is None:
            context.account_disconnected_at = clock_monotonic()
        elif clock_monotonic() - disconnected_at >= 2.0:
            error = GMAccountStartupError(context.account_id, status)
            error.execution_error = "GM 交易账户未连接，请先连接交易账户"
            capability = getattr(context, "can_connect_account", None)
            if context.connection_monitor is not None:
                report_account_status(
                    context.connection_monitor,
                    error,
                    context.account_id,
                    status,
                    can_connect=bool(capability and capability()),
                )
            raise error
    elif state == AccConnectionState.ERROR:
        error = GMAccountStartupError(context.account_id, status)
        if context.connection_monitor is not None:
            report_account_status(context.connection_monitor, error, context.account_id, status)
        raise error


def _fail_account_startup(context: GMStrategyRuntimeContext, error: Exception) -> None:
    """把 timer/callback 中的验证失败明确送回启动线程，不依赖 SDK 传播回调异常。"""
    context.startup_failed = True
    if context.connection_monitor is not None:
        context.connection_monitor.failed(error)
    _update_startup_phase("account_validation_failed", error=str(error))
    if context.startup_failure_handler is not None:
        context.startup_failure_handler(error)
    _emit_runtime_log("error", str(error))
    _stop_bridge_timer()
    _request_soft_runtime_stop()


def _check_account_startup(context: GMStrategyRuntimeContext) -> bool:
    """初始断开快照两秒后复核；连接中、登录中的后续结果由账户回调推进。"""
    if context.startup_failed:
        return False
    if not context.account_id or context.ready_event.is_set():
        return True
    if not context.strategy_initialized:
        return False
    if context.account_checked:
        disconnected_at = getattr(context, "account_disconnected_at", None)
        if disconnected_at is None or clock_monotonic() - disconnected_at < 2.0:
            return False
    context.account_checked = True
    try:
        status = GMApiBridge.get_account_status(context.account_id)
        if status is None:
            error = GMAccountNotFoundError(context.account_id)
            if context.connection_monitor is not None:
                report_runtime_failure(context.connection_monitor, error)
            raise error
        if context.account_was_ready and status.get("state") != AccConnectionState.LOGGEDIN:
            return False
        _apply_account_startup_status(context, status)
    except Exception as error:
        if context.connection_monitor is not None and getattr(error, "status", None) in {1000, 1026}:
            report_runtime_failure(context.connection_monitor, error)
        if context.connection_monitor is not None and not isinstance(error, GMAccountStartupError):
            report_gm_failure(
                context.connection_monitor,
                error,
                "账户状态读取失败",
                "初始交易账户状态读取过程报告异常。",
                facts={"目标账户": context.account_id, "失败阶段": "初始账户状态读取"},
                steps=("检查当前 GM 服务及目标账户的访问权限。",),
            )
        _fail_account_startup(context, error)
    return context.ready_event.is_set()


def on_tick(_context: Context, tick: TickLikeDict2) -> None:
    """
    Tick 数据推送事件.

    当订阅的标的有新的 tick 数据时触发此回调。
    """
    owner, receipt = _capture_replay_receipt()
    if _is_stopped():
        return

    _observe_replay_tick(owner, receipt, tick)

    try:
        context = _get_bridge_context()
        dispatcher = None if context is None else context.dispatcher
        stats = _get_bridge_stats()

        if stats:
            stats["tick_received"] += 1

        if dispatcher:
            unified_price = _convert_tick_to_unified(tick)
            unified_price.extra.update(source="gm.subscription", time_basis="exchange")
            dispatcher.dispatch_price_data(unified_price)
            if context is not None and context.equity.monitoring:
                context.equity.tick(unified_price)

    except Exception as e:
        _emit_runtime_log("error", f"处理 tick 回调出错: {e}")
        stats = _get_bridge_stats()
        if stats:
            stats["errors"] += 1


def on_order_status(_context: Context, order: DictLikeOrder) -> None:
    """
    委托状态更新事件.

    当委托状态变化时（已报、部成、已成、撤单等）触发此回调。
    """
    owner, receipt = _capture_replay_receipt()
    if _is_stopped():
        return

    replay.capture(owner, "/order", lambda: replay.order(order, source="gm.order_return"), receipt=receipt)

    try:
        context = _get_bridge_context()
        dispatcher = None if context is None else context.dispatcher
        stats = _get_bridge_stats()

        if stats:
            stats["order_status_received"] += 1

        if dispatcher:
            unified_order = _convert_order_to_unified(order)
            if owner is None or unified_order.account_id == owner.account_id:
                dispatcher.dispatch_order_update(unified_order)

    except Exception as e:
        _emit_runtime_log("error", f"处理订单状态回调出错: {e}")
        stats = _get_bridge_stats()
        if stats:
            stats["errors"] += 1


def on_execution_report(_context: Context, execrpt: DictLikeExecRpt) -> None:
    """
    委托执行回报事件.

    当订单产生新的成交时触发此回调。
    """
    owner, receipt = _capture_replay_receipt()
    if _is_stopped():
        return

    replay.capture(owner, "/trade", lambda: replay.trade(owner, execrpt, source="gm.trade_return"), receipt=receipt)

    try:
        context = _get_bridge_context()
        dispatcher = None if context is None else context.dispatcher
        stats = _get_bridge_stats()

        if stats:
            stats["execution_report_received"] += 1

        if dispatcher:
            trade_record = _convert_execrpt_to_trade(execrpt)
            if trade_record is not None and (owner is None or owner.record_trade(trade_record)):
                dispatcher.dispatch_trade_record(trade_record)

    except Exception as e:
        _emit_runtime_log("error", f"处理成交回报出错: {e}")
        stats = _get_bridge_stats()
        if stats:
            stats["errors"] += 1


def on_account_status(_context: Context, account: DictLikeAccountStatus) -> None:
    """交易账户状态更新事件."""
    owner, receipt = _capture_replay_receipt()
    if _is_stopped():
        return
    _emit_runtime_log("info", f"账户状态更新: {account}")
    context = _get_bridge_context()
    if context is None or context.connection_monitor is None or account.get("account_id") != context.account_id:
        return
    if getattr(context, "startup_failed", False):
        return
    status = account.get("status") or {}
    if (
        getattr(context, "strategy_initialized", False)
        and not context.ready_event.is_set()
        and not context.account_was_ready
    ):
        try:
            _apply_account_startup_status(context, status)
        except Exception as error:
            _fail_account_startup(context, error)
        return
    state = status.get("state")
    if state in {AccConnectionState.LOGGEDIN, AccConnectionState.ERROR, AccConnectionState.DISCONNECTED}:
        _observe_replay_connection(receipt, "account_status", state == AccConnectionState.LOGGEDIN)
    if state == AccConnectionState.LOGGEDIN:
        if context.strategy_initialized:
            context.ready_event.set()
        context.connection_monitor.succeeded()
    elif state in {AccConnectionState.ERROR, AccConnectionState.DISCONNECTED}:
        if context.ready_event.is_set():
            context.stats["connection_revision"] = context.stats.get("connection_revision", 0) + 1
        context.ready_event.clear()
        if owner is not None:
            owner.trading_disconnected("GM 账户连接已断开")
        report_account_status(
            context.connection_monitor,
            RuntimeError(f"账户连接异常: {status}"),
            context.account_id,
            status,
            can_connect=bool(
                state == AccConnectionState.DISCONNECTED
                and getattr(context, "can_connect_account", None)
                and context.can_connect_account()
            ),
        )


def on_error(_context: Context, code: str, info: str | bytes) -> None:
    """将 SDK 明确的鉴权错误送回启动线程，其他错误只保留日志。"""
    _, receipt = _capture_replay_receipt()
    if _is_stopped():
        return
    _emit_runtime_log("error", f"错误: code={code}, info={info}")
    _increment_error_stat()
    try:
        status = int(code)
    except (TypeError, ValueError):
        return
    if status not in {1000, 1026}:
        return
    _observe_replay_connection(receipt, "authentication_error", False)
    context = _get_bridge_context()
    if context is None or context.startup_failed:
        return
    message = info.decode("utf-8", errors="replace") if isinstance(info, bytes) else info
    error = GmError(status, message, "on_error")
    if context.connection_monitor is not None:
        report_runtime_failure(context.connection_monitor, error)
    if not context.account_was_ready:
        _fail_account_startup(context, error)
        return
    if context.ready_event.is_set():
        context.stats["connection_revision"] = context.stats.get("connection_revision", 0) + 1
    context.ready_event.clear()


def on_trade_data_connected(_context: Context) -> None:
    """交易通道网络连接成功事件."""
    _, receipt = _capture_replay_receipt()
    if _is_stopped():
        return
    _observe_replay_connection(receipt, "trade_transport_connected", True)
    _update_startup_phase("trade_connected")
    _emit_runtime_log("info", "交易通道已连接")
    context = _get_bridge_context()
    if context is not None and context.account_was_ready:
        context.equity.frame = None
        context.account_checked = False
        if context.connection_monitor is not None:
            context.connection_monitor.begin_recovery()


def on_trade_data_disconnected(_context: Context) -> None:
    """交易通道网络连接断开事件."""
    owner, receipt = _capture_replay_receipt()
    if _is_stopped():
        return
    _observe_replay_connection(receipt, "trade_transport_disconnected", False)
    _emit_runtime_log("warning", "交易通道已断开")
    context = _get_bridge_context()
    if context is None:
        return
    if context.ready_event.is_set():
        context.stats["connection_revision"] = context.stats.get("connection_revision", 0) + 1
    context.ready_event.clear()
    if owner is not None:
        owner.trading_disconnected("GM 交易通道已断开")
    if context.connection_monitor is not None:
        report_gm_failure(
            context.connection_monitor,
            ConnectionError("交易通道已断开"),
            "交易通道断开",
            "已收到 GM 交易数据通道断开回调。",
            facts={"断开对象": "交易数据通道", "证据": "on_trade_data_disconnected"},
            facts_title="断线证据",
            steps_title="交易服务检查",
            steps=("检查 GM 交易服务和网络访问情况。", "该回调无法确认本地终端进程是否退出。"),
        )


def on_market_data_connected(_context: Context) -> None:
    """行情通道恢复只确认连接，不补造未观察的盘口。"""
    _, receipt = _capture_replay_receipt()
    if not _is_stopped():
        context = _get_bridge_context()
        if context is not None:
            context.stats["market_connected"] = 1
        _observe_replay_connection(receipt, "market_transport_connected", True)


def on_market_data_disconnected(_context: Context) -> None:
    """行情断流使回放覆盖失效，不触发额外订阅或查询。"""
    _, receipt = _capture_replay_receipt()
    if not _is_stopped():
        context = _get_bridge_context()
        if context is not None:
            context.stats["market_connected"] = 0
            context.equity.clear_quotes()
        _observe_replay_connection(receipt, "market_transport_disconnected", False)


def _process_bridge_requests(_context: Context) -> None:
    """在 GM run() 上下文中执行 bridge 请求."""
    if _is_stopped():
        _stop_bridge_timer()
        _request_soft_runtime_stop()
        return

    context = _get_bridge_context()
    if context is None:
        return
    trade_ready = _check_account_startup(context)
    if not trade_ready and context.startup_failed:
        return
    request_queue = context.request_queue

    while True:
        try:
            request = request_queue.get_nowait()
        except queue.Empty:
            if trade_ready and context.equity.request is not None:
                try:
                    context.equity.update(
                        context.subscribe_symbols,
                        context.stats.get("market_connected") != 0,
                    )
                except Exception as exc:
                    _emit_runtime_log("error", f"GM 估值失败: {exc}")
            return

        # 原子地把 Future 从 PENDING 推进到 RUNNING：已被调用方取消时返回 False
        # （取代旧的 `cancelled()` 守卫），成功后调用方的 cancel() 不再生效，
        # 因此下面的 set_result / set_exception 不会与超时取消撞成 InvalidStateError。
        if not request.future.set_running_or_notify_cancel():
            continue

        # deadline 二次校验：调用方超时会 cancel Future，但「已 get_nowait 取出、
        # 尚未 dispatch」这段窗口取消标志覆盖不到。过期请求一律丢弃，绝不下发到
        # SDK——延迟执行一笔已被上层判定失败、且可能已经重试过的下单/撤单，
        # 风险远大于少执行一笔。
        if request.is_expired():
            request.future.set_exception(TimeoutError(f"GM bridge 请求已过期，跳过执行: operation={request.operation}"))
            continue

        operation = request.operation
        if operation not in GM_MARKET_OPERATIONS and (
            not trade_ready or getattr(context, "account_id", "") and not context.ready_event.is_set()
        ):
            request.future.set_exception(ConnectionError("掘金交易会话尚未就绪"))
            continue
        if operation in {"order_volume", "current"} and getattr(context, "stats", {}).get("market_connected") == 0:
            request.future.set_exception(
                MarketDataUnavailableError(str(request.kwargs.get("symbol", "")), "掘金行情通道已断开")
            )
            continue

        try:
            _observe_native_request(request, "native_request")
            result = _dispatch_bridge_request(request.operation, request.kwargs)
        except Exception as exc:
            _observe_native_request(request, "native_error", error=exc)
            request.future.set_exception(exc)
        else:
            _observe_native_request(request, "native_return", result=result)
            request.future.set_result(result)


def _subscribe_runtime_symbols(symbols: list[str]) -> list[str]:
    """在当前 GM runtime 中补充订阅新的 tick 标的."""
    requested_symbols = list(
        dict.fromkeys(str(symbol or "").strip() for symbol in symbols if str(symbol or "").strip())
    )
    if not requested_symbols:
        return []

    context = _get_bridge_context()
    if context is None:
        return []

    existing_symbols = [str(symbol or "").strip() for symbol in context.subscribe_symbols if str(symbol or "").strip()]
    existing_symbol_set = set(existing_symbols)
    new_symbols = [symbol for symbol in requested_symbols if symbol not in existing_symbol_set]
    if not new_symbols:
        return []

    for symbol in new_symbols:
        subscribe(symbols=symbol, frequency="tick")  # noqa: F405
        _emit_runtime_log("info", f"动态订阅行情: {symbol}")

    context.subscribe_symbols[:] = existing_symbols + new_symbols
    return new_symbols


def _dispatch_bridge_request(operation: GMBridgeOperation, kwargs: dict[str, Any]):
    """分发 bridge 请求到对应的 GM SDK 调用。"""
    if operation == "subscribe_symbols":
        return _subscribe_runtime_symbols(kwargs["symbols"])
    return GMApiBridge.execute_request(operation, **kwargs)


def _stop_bridge_timer() -> None:
    """停止 bridge 请求定时器."""
    context = _get_bridge_context()
    timer_id = 0 if context is None else context.timer_id
    if timer_id:
        timer_stop(timer_id)  # noqa: F405
        if context is not None:
            context.timer_id = 0


def _request_soft_runtime_stop() -> None:
    """软停止 GM runtime 主循环，避免 gm.api.stop() 的 sys.exit(2) 语义."""
    try:
        from gm.api import basic as gm_basic  # type: ignore
    except Exception:
        return

    context = _get_bridge_context()
    stop_requested = None if context is None else context.runtime_stop_requested
    stop_lock = None if context is None else context.runtime_stop_lock

    unsubscribe_all = getattr(gm_basic, "_py_gmi_unsubscribe_all", None)
    if stop_requested is not None and stop_lock is not None:
        with stop_lock:
            first_request = not bool(stop_requested.is_set())
            stop_requested.set()
            if first_request and callable(unsubscribe_all):
                unsubscribe_all()
    elif callable(unsubscribe_all):
        unsubscribe_all()

    setattr(gm_basic, "running", False)


def _is_stopped() -> bool:
    """检查策略是否已停止."""
    context = _get_bridge_context()
    stop_event = None if context is None else context.stop_event
    return stop_event is not None and stop_event.is_set()


if __name__ == "__main__":
    # 此文件由 GMStrategyBridge 调用
    pass

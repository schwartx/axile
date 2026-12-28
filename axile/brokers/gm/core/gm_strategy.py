# -*- coding: utf-8 -*-
"""
Axile GM Callback Bridge Strategy.

这是策略桥接器使用的固定策略文件，用于接收掘金的回调事件。
由 GMStrategyBridge 动态调用。
"""

# pyright: reportAttributeAccessIssue=false, reportUndefinedVariable=false, reportCallIssue=false, reportArgumentType=false

import queue
from datetime import datetime
from typing import Any

from gm.api import *  # type: ignore  # noqa: F401, F403
from gm.api import ExecType_CancelRejected
from gm.api._errors import GmError
from gm.csdk.c_sdk import TickLikeDict2  # type: ignore
from gm.model import DictLikeAccountStatus, DictLikeExecRpt, DictLikeOrder  # type: ignore
from gm.model.storage import Context  # type: ignore

from axile.algorithms.utils.clock import clock_monotonic
from axile.brokers.gm.common import (
    AccConnectionState,
    convert_gm_trade_to_trade_record,
    from_gm_price,
    gm_actionable_order_id,
)
from axile.brokers.gm.connection import (
    AUTHENTICATION_ERRORS,
    GMAccountNotFoundError,
    GMAccountStartupError,
    report_account_status,
    report_runtime_failure,
)
from axile.brokers.gm.core.api_bridge import GM_MARKET_OPERATIONS, GMApiBridge, GMBridgeOperation
from axile.brokers.gm.core.bridge_context import GMStrategyRuntimeContext, get_gm_strategy_runtime_context
from axile.shared._native._core import gm_to_axile
from axile.shared._native._trading import Order, PriceData, Trade
from axile.shared.market_data import MarketDataUnavailableError
from axile.trace import bind as bind_trace
from axile.trace import invoke, report

trace = bind_trace(__file__)


def _get_bridge_context() -> GMStrategyRuntimeContext | None:
    """返回当前 GM bridge 已注册的运行时上下文."""
    return get_gm_strategy_runtime_context()


def _get_bridge_stats() -> dict[str, int] | None:
    """返回 bridge 共享统计信息."""
    context = _get_bridge_context()
    if context is None:
        return None
    return context.stats


def _increment_error_stat() -> None:
    """增加 bridge 错误统计计数."""
    stats = _get_bridge_stats()
    if stats:
        stats["errors"] += 1


def _convert_order(order: DictLikeOrder) -> Order:
    """将GM订单对象转换为统一订单模型."""
    from axile.brokers.gm.common import from_gm_order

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
    return from_gm_order(raw)


def _convert_execrpt_to_trade(execrpt: DictLikeExecRpt) -> Trade | None:
    """将GM执行回报转换为统一成交记录."""
    trade_time = execrpt.created_at
    if isinstance(trade_time, datetime):
        trade_time = trade_time.isoformat()

    return convert_gm_trade_to_trade_record(
        {
            **(dict(execrpt) if hasattr(execrpt, "__iter__") else {}),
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


def _convert_tick(tick: TickLikeDict2) -> PriceData:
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
        source="gm.subscription",
    )


def init(_context: Context) -> None:
    """策略初始化."""
    # @trace 开始初始化交易策略
    trace()
    context = _get_bridge_context()
    timer_result = timer(_process_bridge_requests, period=1, start_delay=0)  # noqa: F405
    timer_status = int(timer_result.get("status", 0))
    if timer_status != 0:
        # @summary 策略请求定时器启动失败
        trace(timer_status)
        raise RuntimeError(f"GM bridge 请求定时器启动失败: status={timer_status}")
    timer_id = int(timer_result.get("timer_id", 0))
    if context is not None:
        context.timer_id = timer_id
    # @trace 请求定时器已启动
    trace(timer_id)

    # 订阅行情（如果有配置）
    subscribe_symbols = [] if context is None else list(context.subscribe_symbols)
    if subscribe_symbols:
        for symbol in subscribe_symbols:
            subscribe(symbols=symbol, frequency="tick")  # noqa: F405
    # @trace 已提交行情订阅
    trace(len(subscribe_symbols or []))

    # init 回调可能发生在 SDK 账户加载之前；在事件泵的首次定时回调中验证账户。
    if context is not None:
        context.strategy_initialized = True
        if context.connection_monitor is not None:
            context.connection_monitor.step("runtime", "passed")
            context.connection_monitor.step("account_login", "running")
        # @trace 等待确认交易账户登录
        trace()


def _apply_account_startup_status(context: GMStrategyRuntimeContext, status: dict) -> None:
    """只有已登录账户可以打开就绪门，首次断开快照不作为最终失败原因。"""
    state = status.get("state", 0)
    # @trace 已取得交易账户状态
    trace(state if isinstance(state, int) else None)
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
            # @trace 交易账户登录成功
            trace()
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
    # @trace 交易账户登录未完成
    trace()
    if context.startup_failure_handler is not None:
        context.startup_failure_handler(error)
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
        if context.connection_monitor is not None and getattr(error, "status", None) in AUTHENTICATION_ERRORS:
            report_runtime_failure(context.connection_monitor, error)
        if context.connection_monitor is not None and not isinstance(error, GMAccountStartupError):
            # @trace 未能读取交易账户状态
            trace(context.account_id)
            context.connection_monitor.failed(error)
        _fail_account_startup(context, error)
    return context.ready_event.is_set()


def on_tick(_context: Context, tick: TickLikeDict2) -> None:
    """
    Tick 数据推送事件.

    当订阅的标的有新的 tick 数据时触发此回调。
    """
    if _is_stopped():
        return

    try:
        context = _get_bridge_context()
        broker = None if context is None else context.broker
        stats = _get_bridge_stats()

        if stats:
            stats["tick_received"] += 1

        if broker:
            price_data = _convert_tick(tick)
            broker.quotes.update(price_data)
            broker.on_quote(price_data)

    except Exception:
        # @trace 行情回调处理失败
        trace()
        stats = _get_bridge_stats()
        if stats:
            stats["errors"] += 1


@report
def on_order_status(_context: Context, order: DictLikeOrder) -> None:
    """
    委托状态更新事件.

    当委托状态变化时（已报、部成、已成、撤单等）触发此回调。
    """
    if _is_stopped():
        return

    try:
        context = _get_bridge_context()
        broker = None if context is None else context.broker
        stats = _get_bridge_stats()

        if stats:
            stats["order_status_received"] += 1

        if broker:
            report = _convert_order(order)
            if report.account_id == broker.account_id:
                broker.on_order(report)

    except Exception:
        # @trace 委托回报处理失败
        trace()
        stats = _get_bridge_stats()
        if stats:
            stats["errors"] += 1


@report
def on_execution_report(_context: Context, execrpt: DictLikeExecRpt) -> None:
    """
    委托执行回报事件.

    当订单产生新的成交时触发此回调。
    """
    if _is_stopped():
        return

    try:
        context = _get_bridge_context()
        broker = None if context is None else context.broker
        stats = _get_bridge_stats()

        if stats:
            stats["execution_report_received"] += 1

        if broker:
            if execrpt.exec_type == ExecType_CancelRejected:
                row = dict(execrpt)
                order_id = gm_actionable_order_id(row)
                if broker.account_id and row.get("account_id") == broker.account_id and order_id and row.get("symbol"):
                    report_id = row.get("exec_id") or row.get("sno") or row.get("created_at")
                    reason = row.get("ord_rej_reason_detail") or "掘金拒绝撤单"
                    broker.on_cancel_rejected(gm_to_axile(row["symbol"]), order_id, str(report_id), str(reason))
                return
            trade_record = _convert_execrpt_to_trade(execrpt)
            if trade_record is not None and trade_record.account_id == broker.account_id:
                broker.on_trade(trade_record)

    except Exception:
        # @trace 成交回报处理失败
        trace()
        stats = _get_bridge_stats()
        if stats:
            stats["errors"] += 1


def on_account_status(_context: Context, account: DictLikeAccountStatus) -> None:
    """交易账户状态更新事件."""
    if _is_stopped():
        return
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
    if state == AccConnectionState.LOGGEDIN:
        if context.strategy_initialized:
            context.ready_event.set()
        context.connection_monitor.succeeded()
    elif state in {AccConnectionState.ERROR, AccConnectionState.DISCONNECTED}:
        if context.ready_event.is_set():
            context.stats["connection_revision"] = context.stats.get("connection_revision", 0) + 1
        context.ready_event.clear()
        context.broker.on_connection("disconnected", "GM 账户连接已断开")
        report_account_status(
            context.connection_monitor,
            GMAccountStartupError(context.account_id, status),
            context.account_id,
            status,
            can_connect=bool(
                state == AccConnectionState.DISCONNECTED
                and getattr(context, "can_connect_account", None)
                and context.can_connect_account()
            ),
        )


def on_error(_context: Context, code: str, info: str | bytes) -> None:
    """将 SDK 明确的鉴权错误送回启动线程，其他错误只记录柜台编号。"""
    if _is_stopped():
        return
    _increment_error_stat()
    try:
        status = int(code)
    except (TypeError, ValueError):
        return
    # @trace GM 服务报告错误
    trace(status)
    if status not in AUTHENTICATION_ERRORS:
        return
    context = _get_bridge_context()
    if context is None or context.startup_failed:
        return
    error = GmError(status, "GM 服务报告鉴权故障", "on_error")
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
    if _is_stopped():
        return
    # @trace 交易通道已连接
    trace()
    context = _get_bridge_context()
    if context is not None and context.account_was_ready:
        if context.broker:
            context.broker.quotes.clear()
        context.account_checked = False
        if context.connection_monitor is not None:
            context.connection_monitor.begin_recovery()


def on_trade_data_disconnected(_context: Context) -> None:
    """交易通道网络连接断开事件."""
    if _is_stopped():
        return
    context = _get_bridge_context()
    if context is None:
        return
    if context.ready_event.is_set():
        context.stats["connection_revision"] = context.stats.get("connection_revision", 0) + 1
    context.ready_event.clear()
    context.broker.on_connection("disconnected", "GM 交易通道已断开")
    if context.connection_monitor is not None:
        # @trace GM 交易通道断开
        trace()
        context.connection_monitor.failed(ConnectionError("交易通道已断开"))


def on_market_data_connected(_context: Context) -> None:
    """行情通道恢复只确认连接，不补造未观察的盘口。"""
    if not _is_stopped():
        context = _get_bridge_context()
        if context is not None:
            context.stats["market_connected"] = 1
            if context.connection_monitor is not None:
                context.connection_monitor.market_changed()


def on_market_data_disconnected(_context: Context) -> None:
    """清空断流后的失效行情。"""
    if not _is_stopped():
        context = _get_bridge_context()
        if context is not None:
            context.stats["market_connected"] = 0
            if context.broker:
                context.broker.quotes.clear()
            if context.connection_monitor is not None:
                context.connection_monitor.market_changed()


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
                    context.equity.update(context.subscribe_symbols)
                except Exception:
                    # @trace 估值未完成
                    trace()
            return

        if not request.future.set_running_or_notify_cancel():
            request.owner = None
            continue
        try:
            result = invoke(request.owner, _send_request, context, request, trade_ready)
        except Exception as exc:
            request.future.set_exception(exc)
        else:
            request.future.set_result(result)
        finally:
            request.owner = None


def _send_request(context: GMStrategyRuntimeContext, request, trade_ready: bool):
    request.check_deadline()
    operation = request.operation
    if operation not in GM_MARKET_OPERATIONS and (
        not trade_ready or getattr(context, "account_id", "") and not context.ready_event.is_set()
    ):
        raise ConnectionError("掘金交易会话尚未就绪")
    if operation in {"order_volume", "current"} and getattr(context, "stats", {}).get("market_connected") == 0:
        raise MarketDataUnavailableError(str(request.kwargs.get("symbol", "")), "掘金行情通道已断开")
    if request.authorize is not None:
        request.authorize()
        request.check_deadline()
    return _dispatch_bridge_request(operation, request.kwargs)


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

    context.subscribe_symbols[:] = existing_symbols + new_symbols
    return new_symbols


def _dispatch_bridge_request(operation: GMBridgeOperation, kwargs: dict[str, Any]):
    """分发 bridge 请求到对应的 GM SDK 调用。"""
    trace(operation)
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

"""将跨执行核对需要的订单事实同步交给原生账本。"""

from __future__ import annotations

from functools import partial
from typing import TYPE_CHECKING, Any

from loguru import logger

from axile.executor.algorithms.utils.clock import clock_now_ms
from axile.executor.quota import dispatch
from axile.executor.termination import ExecutionTerminated
from axile.executor.termination_cleanup import cleanup_timeout
from axile.server._native._trading import Order, Trade
from axile.server.native_store import native_operation_sync

if TYPE_CHECKING:
    from axile.server._native._trading import Order


def order_terminal_details(order: Order, position_side: str | None = None) -> dict[str, object]:
    """保存恢复未确认持仓所需的柜台终态。"""
    return {
        "order": {
            "direction": str(order.direction),
            "order_type": str(order.order_type),
            "status": order.status,
            "terminal_status": order.status,
            "volume": float(order.volume),
            "filled_volume": float(order.filled_volume),
            "price": float(order.price),
            "avg_price": float(order.avg_price),
            "offset": order.offset or None,
            "position_side": order.position_side or position_side,
        },
        "exchange": {"client_order_id": order.client_order_id or None},
    }


def save_recovery(
    *,
    account_id: object,
    execution_id: str,
    algorithm: str,
    symbol: str,
    kind: str,
    details: dict[str, object],
    order_id: str | None = None,
) -> bool:
    """等待持久化确认；失败由调用方阻止新下单或保留终态待重试。"""
    try:
        return bool(
            native_operation_sync(
                "save_order_recovery",
                dict(
                    account_id=account_id,
                    execution_id=execution_id,
                    algorithm=algorithm,
                    symbol=symbol,
                    kind=kind,
                    order_id=order_id,
                    details=details,
                    occurred_at_ms=clock_now_ms(),
                ),
            )
        )
    except Exception:
        logger.exception("保存订单恢复状态失败 execution_id={} symbol={} kind={}", execution_id, symbol, kind)
        return False


def get_pending_orders(runtime, symbol=None):
    """核对委托后返回对应品种的账本视图。"""
    normalized = refresh_pending_orders(runtime, symbol)
    return runtime.ledger.pending(normalized)


def refresh_pending_orders(runtime, symbol: str | None = None, *, _reservation: int | None = None) -> str | None:
    """一次柜台查询更新同一账户委托索引，执行引擎无需导出订单列表。"""
    normalized = None if symbol is None else runtime.broker._normalize_symbol(symbol)

    def refresh():
        watermark = runtime.ledger.order_version
        orders = _read_pending(runtime, normalized)
        runtime.ledger.accept_orders(orders, watermark, symbol=normalized)

    dispatch(
        runtime,
        "query_order",
        refresh,
        symbol=normalized,
        ticket=_reservation,
        metadata={"query_scope": "snapshot" if symbol is None else "symbol"},
    )
    return normalized


def _read_pending(runtime, symbol: str | None = None) -> list[Order]:
    if runtime.channel_type == "ctp":
        return _read_recent_orders(runtime, symbol, timeout=cleanup_timeout())
    if runtime.channel_type == "gm":
        from axile.executor.gm import reports

        return reports.get_pending_orders(runtime, symbol)
    if runtime.channel_type == "tq":
        return runtime.broker.get_pending_orders(symbol, timeout=cleanup_timeout())
    return runtime.broker.get_pending_orders(symbol)


def query_trades(runtime, symbol, order_id, _reservation=None):
    """补查与组合查询使用同一笔授权。"""
    symbol = runtime.broker._normalize_symbol(symbol)
    return dispatch(
        runtime,
        "query_trades",
        lambda: _read_trades(runtime, symbol, order_id),
        symbol=symbol,
        ticket=_reservation,
        metadata={"order_id": str(order_id)},
    )


def _read_trades(runtime, symbol: str, order_id: str) -> list[Trade]:
    if runtime.channel_type == "ctp":
        return [trade for trade in _read_recent_trades(runtime, symbol) if trade.order_id == order_id]
    if runtime.channel_type == "gm":
        from axile.executor.gm import reports

        return reports.query_trades(runtime, symbol, order_id)
    return runtime.broker.query_trades(symbol, order_id)


def reconcile_terminal_order(
    runtime, symbol: str, order_id: str, *, _reservation: int | None = None, **kwargs: Any
) -> Order | None:
    """执行核对、管理查询及清理共用一次单笔查询授权。"""
    symbol = runtime.broker._normalize_symbol(symbol)

    def reconcile():
        watermark = runtime.ledger.order_version
        report = _read_order(runtime, symbol, order_id, **kwargs)
        return _accept_order_query(runtime, (symbol, order_id), report, watermark, project=_reservation is None)

    return dispatch(
        runtime, "query_order", reconcile, symbol=symbol, ticket=_reservation, metadata={"order_id": str(order_id)}
    )


def _read_order(runtime, symbol: str, order_id: str, **kwargs) -> Order | None:
    """返回柜台单笔事实。渠道无查询接口时账本沿用已确认的回报。"""
    if runtime.channel_type == "gm":
        from axile.executor.gm import reports

        return reports.reconcile_terminal_order(runtime, symbol, order_id, **kwargs)
    if runtime.channel_type in {"ctp", "tq"} and kwargs.get("timeout") is None:
        kwargs["timeout"] = cleanup_timeout()
    if runtime.channel_type == "ctp":
        return dispatch(
            runtime, "ReqQryOrder", partial(runtime.broker.reconcile_terminal_order, symbol, order_id, **kwargs)
        )
    return runtime.broker.reconcile_terminal_order(symbol, order_id, **kwargs)


def _accept_order_query(
    runtime, key: tuple[str, str], report: Order | None, watermark: int, *, project: bool
) -> Order | None:
    reconciled = getattr(runtime.broker, "order_reconciled", None)
    terminal, repair = runtime.ledger.accept_confirmation(
        key, report, watermark, project=project or reconciled is not None
    )
    if terminal is not None and reconciled is not None:
        reconciled(terminal)
    if repair:
        try:
            repair_order_trades(runtime, *key)
        except (MemoryError, ExecutionTerminated):
            raise
        except Exception as exc:
            runtime.logger.warning(f"订单 {key} 已确认终态，但成交明细补查失败: {exc}")
    return terminal


def repair_order_trades(runtime, symbol: str, order_id: str, *, reservation: int | None = None) -> None:
    """执行账本下发的成交补查，按实时成交入口逐笔交付。"""
    rows = query_trades(runtime, symbol, order_id, reservation)
    deliver_trades(runtime.broker, rows, symbol, order_id)


def deliver_trades(broker, rows, symbol, order_id):
    """按原委托身份校验补查结果并走实时回报入口。"""
    for trade in rows:
        if (trade.symbol, trade.order_id) != (symbol, order_id):
            raise ValueError("补查成交与查询委托身份不一致")
        broker.on_trade(trade)


def query_recent_orders(runtime, symbol: str | None = None) -> list[Order]:
    """读取渠道可查询的近期委托，具体时间范围由渠道声明。"""
    normalized = None if symbol is None else runtime.broker._normalize_symbol(symbol)
    return dispatch(runtime, "query_order", lambda: _read_recent_orders(runtime, normalized), symbol=normalized)


def _read_recent_orders(runtime, symbol: str | None = None, *, timeout=None) -> list[Order]:
    """外部渠道未实现历史查询时明确报告能力缺失。"""
    if runtime.channel_type == "ctp":
        broker = runtime.broker
        return dispatch(runtime, "ReqQryOrder", partial(broker.query_recent_orders, symbol, timeout=timeout))
    if runtime.channel_type == "gm":
        from axile.executor.gm import reports

        return reports.query_recent_orders(runtime, symbol)
    return runtime.broker.query_recent_orders(symbol)


def query_recent_trades(runtime, symbol: str | None = None) -> list[Trade]:
    """读取账户近期逐笔成交，不按某一次 execution 过滤。"""
    normalized = None if symbol is None else runtime.broker._normalize_symbol(symbol)
    return dispatch(runtime, "query_trades", lambda: _read_recent_trades(runtime, normalized), symbol=normalized)


def _read_recent_trades(runtime, symbol: str | None = None) -> list[Trade]:
    """外部渠道未实现历史查询时明确报告能力缺失。"""
    if runtime.channel_type == "ctp":
        from axile.executor.ctp import settlement

        return settlement.query_recent_trades(runtime, symbol)
    if runtime.channel_type == "gm":
        from axile.executor.gm import reports

        return reports.query_recent_trades(runtime, symbol)
    return runtime.broker.query_recent_trades(symbol)

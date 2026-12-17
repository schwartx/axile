"""将跨执行核对需要的订单事实同步交给原生账本。"""

from __future__ import annotations

from typing import TYPE_CHECKING

from loguru import logger

from axile.executor.algorithms.utils.clock import clock_now_ms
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

"""核验掘金调仓的逐笔柜台终态审计证据。"""

from sqlalchemy.ext.asyncio import AsyncSession
from sqlmodel import col, select

from axile.common.trade_channel import TradeChannel
from axile.domain.execution import ExecutionEventStatus, ExecutionEventType, ExecutionReasonFamily
from axile.executor.constants.order_status import OrderStatus
from axile.server.db.models.execution import ExecutionEvent, ExecutionReconciliationRequest

_TERMINAL_STATUS = {
    OrderStatus.FILLED: "filled",
    OrderStatus.CANCELED: "cancelled",
    OrderStatus.REJECTED: "rejected",
    OrderStatus.EXPIRED: "expired",
}


async def verify_reconciliation_orders(
    session: AsyncSession,
    account_id: int,
    execution_id: str,
    evidence: ExecutionReconciliationRequest,
) -> dict[str, str] | None:
    """返回逐笔匹配的柜台终态事件 ID，证据不完整或冲突时拒绝解除。"""
    rows = await session.scalars(
        select(ExecutionEvent)
        .where(
            ExecutionEvent.execution_id == execution_id,
            ExecutionEvent.account_id == account_id,
            ExecutionEvent.channel == TradeChannel.GM,
            col(ExecutionEvent.event_type).in_((ExecutionEventType.ORDER_SUBMITTED, ExecutionEventType.ORDER_TERMINAL)),
        )
        .order_by(col(ExecutionEvent.id))
    )
    known_ids: set[str] = set()
    terminal_events: dict[str, tuple[str, str]] = {}
    for row in rows:
        order_id = row.order_id or row.client_order_id
        if row.event_type == ExecutionEventType.ORDER_SUBMITTED:
            if not order_id:
                return None
            known_ids.add(order_id)
            continue
        # GM 的终态观察器只记录已登记给本次执行的柜台订单。策略层失败或撤单请求不证明终态。
        if (
            row.reason_family != ExecutionReasonFamily.EXCHANGE
            or row.reason_code != "COMMON.ORDER_TERMINAL"
            or row.status != ExecutionEventStatus.SUCCESS
        ):
            continue
        if not order_id:
            return None
        known_ids.add(order_id)
        order = row.details.get("order")
        native_status = order.get("terminal_status") if isinstance(order, dict) else None
        status = _TERMINAL_STATUS.get(native_status) if isinstance(native_status, str) else None
        if status is None:
            continue
        previous = terminal_events.get(order_id)
        if previous is not None and previous[0] != status:
            return None
        terminal_events[order_id] = (status, row.event_uid)

    requested = {order.broker_order_id: order.terminal_status for order in evidence.orders}
    if requested.keys() != known_ids or requested != {order_id: pair[0] for order_id, pair in terminal_events.items()}:
        return None
    return {order_id: pair[1] for order_id, pair in terminal_events.items()}

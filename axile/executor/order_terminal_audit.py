"""常驻连接内的订单终态审计与原执行归属。"""

from __future__ import annotations

import threading
from collections.abc import Callable
from dataclasses import dataclass
from queue import Queue
from typing import TYPE_CHECKING

from axile.domain.execution import ExecutionEventStatus, ExecutionEventType, ExecutionReasonFamily
from axile.executor.audit import audit_account_id

if TYPE_CHECKING:
    from loguru import Logger

    from axile.common.trade_channel import TradeChannel
    from axile.executor.account_orders import LedgerAdapter
    from axile.executor.audit import ExecutionAuditSink
    from axile.executor.execution_runtime import ExecutionRuntime
    from axile.server._native._trading import Order


def order_terminal_details(order: Order) -> dict[str, object]:
    """将已知终态转成共享的逐单审计证据。"""
    return {
        "order": {
            "direction": str(order.direction),
            "order_type": str(order.order_type),
            "status": order.status,
            "terminal_status": order.status,
            "volume": float(order.volume),
            "filled_volume": float(order.filled_volume),
            "remaining_volume": float(order.remaining_volume),
            "avg_price": float(order.avg_price),
            "filled_ratio": float(order.filled_ratio),
            "offset": order.offset or None,
        },
        "exchange": {
            "exchange_id": order.exchange_id or None,
            "last_msg": order.last_msg or None,
        },
    }


@dataclass(frozen=True, slots=True)
class _OrderOrigin:
    """提交前冻结归属和输出 sink，不读取下一轮 execution 的绑定。"""

    execution_id: str
    account_id: int
    algorithm: str
    sink: ExecutionAuditSink
    next_seq: Callable[[], int]


class OrderTerminalAudit:
    """回报与主动对账共享订单归属，按累计成交量去重并记录迟到的成交修正。"""

    def __init__(self, logger: Logger, channel: TradeChannel, book: LedgerAdapter) -> None:
        self._logger = logger
        self._channel = channel
        self._book = book
        self._book.on_audit = self._enqueue
        self._condition = threading.Condition()
        self._queue: Queue[tuple[Order, _OrderOrigin] | None] = Queue()
        self._worker: threading.Thread | None = None
        self._closed = False

    def register(
        self,
        order_id: str,
        runtime: ExecutionRuntime | None,
        audit_context: dict[str, object] | None,
        *,
        symbol: str,
    ) -> None:
        """冻结原执行的输出端，账本同时处理先于登记到达的终态。"""
        if runtime is None:
            return
        context = audit_context or runtime.audit_context
        execution_id = context.get("execution_id")
        account_id = audit_account_id(context.get("account_id"))
        algorithm = context.get("algorithm")
        sink = runtime.audit_sink
        if not execution_id or account_id is None or not algorithm or sink is None:
            return
        origin = _OrderOrigin(str(execution_id), account_id, str(algorithm), sink, runtime.audit_sequence.__next__)
        with self._condition:
            if not self._closed:
                self._book.deliver(self._book.ledger.register_audit((symbol, order_id), origin))

    def _enqueue(self, tasks: list[tuple[Order, _OrderOrigin]]) -> None:
        with self._condition:
            if self._closed:
                return
            if self._worker is None:
                self._worker = threading.Thread(
                    target=self._run, name=f"{str(self._channel)}-terminal-audit", daemon=True
                )
                self._worker.start()
            for task in tasks:
                self._queue.put(task)

    def flush(self, timeout: float = 5) -> bool:
        """等待当前已排队写入完成；用于离线验证，不在交易回报路径调用。"""
        with self._condition:
            return self._condition.wait_for(self._book.ledger.audit_idle, timeout)

    def close(self) -> None:
        """已交付的事件继续写入原执行。"""
        with self._condition:
            if self._closed:
                return
            self._closed = True
            self._book.on_audit = None
            self._book.ledger.close_audit()
            if self._worker is not None:
                self._queue.put(None)

    def _run(self) -> None:
        while (task := self._queue.get()) is not None:
            order, origin = task
            written = self._write(order, origin)
            with self._condition:
                self._book.ledger.finish_audit(order, origin, written)
                self._condition.notify_all()

    def _write(self, order: Order, origin: _OrderOrigin) -> bool:
        """独立线程写入；失败保留原归属，后续回报或快照可重新排队。"""
        try:
            written = origin.sink.append_event(
                execution_id=origin.execution_id,
                account_id=origin.account_id,
                channel=self._channel,
                algorithm=origin.algorithm,
                event_type=ExecutionEventType.ORDER_TERMINAL,
                status=ExecutionEventStatus.SUCCESS,
                reason_family=ExecutionReasonFamily.EXCHANGE,
                reason_code="COMMON.ORDER_TERMINAL",
                symbol=order.symbol,
                order_id=order.order_id,
                seq=origin.next_seq(),
                details=order_terminal_details(order),
            )
        except Exception:
            self._logger.exception("{} 订单终态审计写入失败 order_id={}", str(self._channel), order.order_id)
            return False
        if not written:
            self._logger.warning("{} 订单终态审计未写入，保留对账重试 order_id={}", str(self._channel), order.order_id)
        return written

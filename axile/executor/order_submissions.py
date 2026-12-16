"""记录原生报单调用事实；与发送前的风控额度用量独立。"""

from __future__ import annotations

from collections import OrderedDict
from collections.abc import Callable
from contextlib import AbstractContextManager, nullcontext
from dataclasses import dataclass
from threading import RLock
from typing import Literal
from uuid import uuid4

from loguru import logger

from axile.common.serialization import copy_data
from axile.executor.algorithms.utils.clock import clock_now_ms
from axile.server._native._simulation import AccountLedger


@dataclass(kw_only=True)
class OrderSubmissionFact:
    """一次原生调用的身份及结果；未知结果不能推断为柜台已受理。"""

    submission_uid: str
    account_id: int
    channel: str = "ctp"
    source: str
    operation: Literal["place_order", "cancel_order"] = "place_order"
    execution_id: str | None = None
    symbol: str
    order_id: str
    request_id: int
    occurred_at_ms: int
    revision: int = 0
    send_status: Literal["pending", "accepted", "rejected", "unknown", "not_sent"] = "pending"
    return_code: int | None = None
    broker_status: Literal["unknown", "acknowledged", "rejected"] = "unknown"
    error_id: int | None = None
    terminal: bool = False


class OrderSubmissionRecorder:
    """主程序和直连脚本共用的原生调用记录器。

    Notes
    -----
    sink 须按 submission_uid 幂等更新、按 revision 拒绝旧版本覆盖。
    调用前必须写入待确认事实；调用后的存储故障不改变下单返回值，避免误触重试。
    仅保留最近 4096 次调用的回调关联，持久化事实由 sink 保留。
    """

    def __init__(
        self,
        account_id: int,
        sink: Callable[[OrderSubmissionFact], None],
        *,
        source: str = "script",
        load_pending: Callable[[str], list[OrderSubmissionFact]] | None = None,
    ) -> None:
        self.account_id = account_id
        self.source = source
        self._sink = sink
        self._load_pending = load_pending
        self._ledger: AccountLedger | None = None
        self._lock = RLock()
        self._requests: OrderedDict[int, OrderSubmissionFact] = OrderedDict()
        self._orders: dict[str, int] = {}

    def restore(self, trading_day: str, ledger: AccountLedger | None = None) -> set[str]:
        """登录后仅按完整订单身份恢复，因为重启后原生请求编号会重复。"""
        if self._load_pending is None:
            return set()
        with self._lock:
            self._ledger = ledger if ledger is not None else AccountLedger()
            facts = {fact.order_id: fact for fact in self._load_pending(trading_day)}
            self._ledger.ctp_restore(facts)
            return set(facts)

    def submit(
        self,
        call: Callable[[], int],
        *,
        symbol: str,
        order_id: str,
        request_id: int,
        execution_id: str | None = None,
        source: str | None = None,
        operation: Literal["place_order", "cancel_order"] = "place_order",
        send_scope: AbstractContextManager[None] | None = None,
    ) -> int:
        """先落盘，再进入发送门禁并调用原生接口，保留提前到达的回报。"""
        fact = OrderSubmissionFact(
            submission_uid=uuid4().hex,
            account_id=self.account_id,
            source=source or self.source,
            operation=operation,
            execution_id=execution_id,
            symbol=symbol,
            order_id=order_id,
            request_id=request_id,
            occurred_at_ms=clock_now_ms(),
        )
        with self._lock:
            if request_id in self._requests:
                raise ValueError("同一记录器不能重复使用原生 request_id")
            self._sink(fact)
            # 初始待确认事实先落盘；已知发送结果采用紧邻原生调用的时间，避免写盘跨日误归桶。
            fact = copy_data(fact, update={"occurred_at_ms": clock_now_ms()})
            self._requests[request_id] = fact
            if operation == "place_order":
                self._orders[order_id] = request_id
            while len(self._requests) > 4096:
                _, old = self._requests.popitem(last=False)
                if self._orders.get(old.order_id) == old.request_id:
                    self._orders.pop(old.order_id, None)
        sent_at = None
        try:
            with send_scope if send_scope is not None else nullcontext():
                sent_at = clock_now_ms()
                code = int(call())
        except BaseException:
            if sent_at is None:
                self._update(request_id, send_status="not_sent")
            else:
                self._update(request_id, send_status="unknown", occurred_at_ms=sent_at)
            raise
        self._update(
            request_id, send_status="accepted" if code == 0 else "rejected", return_code=code, occurred_at_ms=sent_at
        )
        return code

    def broker_result(
        self, order_id: str, *, rejected: bool, terminal: bool = False, error_id: int | None = None
    ) -> None:
        """按完整订单身份关联回报，不把查询到的其他来源委托补算为本地发送。"""
        with self._lock:
            status = "rejected" if rejected else "acknowledged"
            changes = dict(broker_status=status, error_id=error_id, terminal=terminal or rejected)
            if self._ledger is not None and (data := self._ledger.ctp_submission(order_id)) is not None:
                updated = self._save_update(data, **changes)
                self._ledger.ctp_reported(order_id, None if updated.terminal else updated)
                return
            request_id = self._orders.get(order_id)
            if request_id is not None:
                self._update(request_id, **changes)

    def _update(self, request_id: int, **changes: object) -> None:
        with self._lock:
            fact = self._requests.get(request_id)
            if fact is None:
                # 极迟到的调用结果超过关联窗口时保留持久化待确认事实，不改变交易结果。
                return
            if fact.terminal and "broker_status" in changes:
                return
            self._requests[request_id] = self._save_update(fact, **changes)

    def _save_update(self, fact: OrderSubmissionFact, **changes: object) -> OrderSubmissionFact:
        updated = copy_data(fact, update={**changes, "revision": fact.revision + 1})
        try:
            self._sink(updated)
        except Exception:
            logger.exception("报单事实更新失败，保留待确认记录 submission_uid={}", fact.submission_uid)
        return updated

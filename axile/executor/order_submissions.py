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


class OrderSubmissionRecorder:
    """主程序和直连脚本共用的原生调用记录器。

    Notes
    -----
    sink 须按 submission_uid 幂等更新、按 revision 拒绝旧版本覆盖。
    调用前必须写入待确认事实；调用后的存储故障不改变下单返回值，避免误触重试。
    仅保留最近 4096 次调用的回调关联，持久化事实由 sink 保留。
    """

    def __init__(self, account_id: int, sink: Callable[[OrderSubmissionFact], None], *, source: str = "script") -> None:
        self.account_id = account_id
        self.source = source
        self._sink = sink
        self._lock = RLock()
        self._requests: OrderedDict[int, OrderSubmissionFact] = OrderedDict()
        self._orders: dict[str, int] = {}
        self._inflight: set[tuple[str | None, str]] = set()

    def bridge_submission(
        self,
        channel: str,
        context: dict[str, object] | None,
        symbol: str,
        order_id: str | None = None,
    ) -> BridgeSubmission:
        """GM/TQ 使用异步调用，不复用 CTP 的 request_id 和回报表。"""
        execution_id = (context or {}).get("execution_id")
        if not isinstance(execution_id, str) or not execution_id:
            raise RuntimeError("服务报单缺少执行身份")
        uid = uuid4().hex
        fact = OrderSubmissionFact(
            submission_uid=uid,
            account_id=self.account_id,
            source=self.source,
            channel=channel,
            execution_id=execution_id,
            symbol=symbol,
            order_id=order_id or f"unresolved:{uid}",
            request_id=0,
            occurred_at_ms=clock_now_ms(),
        )
        return BridgeSubmission(fact, self._bridge_sink)

    def _bridge_sink(self, fact: OrderSubmissionFact) -> None:
        key = (fact.execution_id, fact.symbol)
        with self._lock:
            if fact.send_status == "pending" and key in self._inflight:
                raise RuntimeError("上一笔报单结果未知，禁止本轮重复发送")
            self._sink(fact)
            if fact.send_status == "pending":
                self._inflight.add(key)
            else:
                self._inflight.discard(key)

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

    def broker_result(self, order_id: str, *, rejected: bool, error_id: int | None = None) -> None:
        """按完整订单身份关联回报，不把查询到的其他来源委托补算为本地发送。"""
        with self._lock:
            request_id = self._orders.get(order_id)
        if request_id is not None:
            self._update(request_id, broker_status="rejected" if rejected else "acknowledged", error_id=error_id)

    def _update(self, request_id: int, **changes: object) -> None:
        with self._lock:
            fact = self._requests.get(request_id)
            if fact is None:
                # 极迟到的调用结果超过关联窗口时保留持久化待确认事实，不改变交易结果。
                return
            if fact.broker_status == "rejected" and changes.get("broker_status") == "acknowledged":
                return
            updated = copy_data(fact, update={**changes, "revision": fact.revision + 1})
            self._requests[request_id] = updated
            try:
                self._sink(updated)
            except Exception:
                logger.exception("报单事实更新失败，保留待确认记录 submission_uid={}", fact.submission_uid)


@dataclass
class BridgeSubmission:
    """SDK 消费线程先写待确认，等待方收到可跟踪单号才更新同一事实。"""

    fact: OrderSubmissionFact
    sink: Callable[[OrderSubmissionFact], None]

    def begin(self, validate: Callable[[], None] | None) -> None:
        """写失败不调用 SDK；写盘期间失去授权是明确未发送。"""
        self.fact.occurred_at_ms = clock_now_ms()
        self.sink(self.fact)
        try:
            if validate is not None:
                validate()
        except BaseException:
            self._finish("not_sent", self.fact.order_id)
            raise

    def accepted(self, order_id: str) -> None:
        """仅代表同步返回单号，不代表已成交或终态。"""
        if not order_id.strip():
            raise ValueError("缺少真实委托号，保留待核对记录")
        self._finish("accepted", order_id)

    def _finish(self, status: str, order_id: str) -> None:
        try:
            self.sink(copy_data(self.fact, update={"revision": 1, "send_status": status, "order_id": order_id}))
        except Exception:  # noqa: BLE001 - 不把写失败转换为允许重试的报单失败
            logger.exception("报单结果保存失败，保留待核对记录 submission_uid={}", self.fact.submission_uid)

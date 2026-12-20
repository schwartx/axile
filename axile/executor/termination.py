"""执行器层的协作式终止抽象."""

from __future__ import annotations

import threading
from collections.abc import Callable
from dataclasses import dataclass, field

from axile.executor.algorithms.utils.clock import clock_monotonic, clock_now

TERMINATION_TRIGGER_OPERATOR = "operator"
TERMINATION_TRIGGER_DISCONNECT = "disconnect"
TERMINATION_TRIGGER_EXTERNAL_ORDER = "external_order"
TERMINATION_TRIGGER_TIMEOUT = "timeout"


def termination_ack_now() -> str:
    """沿用终止记录的本地 ISO 秒精度。"""
    return clock_now().isoformat(timespec="seconds")


class ExecutionTerminated(RuntimeError):
    """
    执行线程在检查点响应 terminate 请求或总超时时抛出的异常.

    Attributes
    ----------
    reason : str | None
        终止原因描述。
    mode : str | None
        终止模式；``cancel_pending`` 表示需要先撤挂单再退出。
    cancel_failed_order_ids : list[str]
        上游明确返回撤单失败的订单号列表，与订单终态分别记录。
    cancel_details : dict[str, str]
        以品种和订单号为键，保留不可撤单或终态未确认的原因。
    cancel_outcomes : dict[str, dict[str, object]]
        逐单记录撤单操作分类、终态是否确认及查询异常。
    raw_result : dict[str, object] | None
        终止前已取得的执行结果证据，供终止记录保存。
    acked_at : str | None
        执行线程首次确认终止的时间。
    trigger : str
        终止来源包括人工、总超时、交易断线和外部委托。

    Notes
    -----
    ``trigger`` 与 ``mode`` 是**正交**的两个维度：``mode`` 只回答「要不要撤挂单」，
    ``trigger`` 只回答「是谁终止的」。总超时在检查点终止本轮执行，其 ``mode`` 为 ``graceful``
    （不撤单，残留挂单交由下次执行开工前的 ``cancel_all_orders`` 清理）；人工终止的
    ``mode`` 由调用方指定。因此**不能靠 ``mode`` 反推 ``trigger``**，反之亦然。
    """

    def __init__(
        self,
        *,
        reason: str | None,
        mode: str | None,
        cancel_failed_order_ids: list[str] | None = None,
        acked_at: str | None = None,
        trigger: str = TERMINATION_TRIGGER_OPERATOR,
        forced: bool = False,
        cancel_attempted: bool | None = None,
        cancel_unconfirmed: bool = False,
        cancel_details: dict[str, str] | None = None,
        cancel_outcomes: dict[str, dict[str, object]] | None = None,
        raw_result: dict[str, object] | None = None,
    ) -> None:
        self.reason = reason
        self.mode = mode
        self.cancel_failed_order_ids = list(cancel_failed_order_ids or [])
        self.acked_at = acked_at
        self.trigger = trigger
        self.forced = forced
        self.cancel_attempted = cancel_attempted
        self.cancel_unconfirmed = cancel_unconfirmed
        self.cancel_details = dict(cancel_details or {})
        self.cancel_outcomes = dict(cancel_outcomes or {})
        self.raw_result: dict[str, object] | None = raw_result
        message_parts = ["execution terminated"]
        if trigger and trigger != TERMINATION_TRIGGER_OPERATOR:
            message_parts.append(f"trigger={trigger}")
        if mode:
            message_parts.append(f"mode={mode}")
        if reason:
            message_parts.append(f"reason={reason}")
        super().__init__(", ".join(message_parts))


class ExecutionSignal(threading.Event):
    """现有同步等待与运行中的账户事件循环共用同一终止信号。"""

    notify: Callable[[], None] | None = None

    def set(self) -> None:
        """同时通知同步等待者和正在驱动账户的事件循环。"""
        super().set()
        if (notify := self.notify) is not None:
            notify()


@dataclass
class ExecutionTerminationController:
    """协作式终止控制器."""

    cancel_event: ExecutionSignal = field(default_factory=ExecutionSignal)
    _started: float = field(default_factory=clock_monotonic, init=False)
    _timeout: int = field(default=0, init=False)
    _failure: str | None = field(default=None, init=False)
    reason: str | None = None
    mode: str | None = None
    _ack_lock: threading.Lock = field(default_factory=threading.Lock, init=False, repr=False)
    _operator_ack: str | None = field(default=None, init=False)
    _stop_ack: str | None = field(default=None, init=False)

    def start(self, seconds: int) -> None:
        """连接就绪才开始计算执行期限，保留准备阶段收到的终止信号。"""
        self._started = clock_monotonic()
        self._timeout = seconds

    @property
    def deadline(self) -> float | None:
        """本轮执行的截止时间，供执行引擎调度。"""
        return self._started + self._timeout if self._timeout > 0 else None

    def elapsed_seconds(self) -> float:
        """本次执行耗时。"""
        return clock_monotonic() - self._started

    def disconnect(self, reason: str) -> None:
        """断线只中止当前执行，重连不能撤销该信号。"""
        self._failure = reason
        self.cancel_event.set()

    def active(self, ledger) -> tuple[str, str | None, str | None] | None:
        """按断线、外部委托、人工、超时顺序确定终止原因。"""
        if self._failure is not None:
            return TERMINATION_TRIGGER_DISCONNECT, "graceful", self._failure
        if interruption := ledger.interruption:
            return TERMINATION_TRIGGER_EXTERNAL_ORDER, "graceful", interruption
        if self.cancel_event.is_set():
            return TERMINATION_TRIGGER_OPERATOR, self.mode, self.reason
        if (deadline := self.deadline) is not None and clock_monotonic() >= deadline:
            return TERMINATION_TRIGGER_TIMEOUT, "graceful", f"执行总超时（{self._timeout}s）"
        return None

    def checkpoint(self, ledger) -> None:
        """首次终止时间跨同步 SDK 调用和策略协程共享。"""
        active = self.active(ledger)
        if active is None:
            return
        trigger, mode, reason = active
        # 人工请求的首次确认独立于超时或断线，后到请求不能沿用更早的时间。
        with self._ack_lock:
            if trigger == TERMINATION_TRIGGER_OPERATOR:
                self._operator_ack = self._operator_ack or termination_ack_now()
                ack = self._operator_ack
            else:
                self._stop_ack = self._stop_ack or termination_ack_now()
                ack = self._stop_ack
        raise ExecutionTerminated(reason=reason, mode=mode, acked_at=ack, trigger=trigger)

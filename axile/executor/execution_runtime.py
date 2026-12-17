"""执行的外部绑定和终止信号。

超时从连接完成后的 reset_for_execute 单调时刻起算。Rust 停止派发新意图，
既有 SDK 调用仍需回收回执。人工终止可指定撤挂单，硬超时保留恢复证据。
"""

from __future__ import annotations

import threading
from collections.abc import Callable
from dataclasses import dataclass, field
from typing import TYPE_CHECKING
from uuid import uuid4

from axile.domain.execution import (
    ExecutionTerminateMode,
)
from axile.executor.algorithms.utils.clock import clock_monotonic, clock_now
from axile.executor.termination import (
    TERMINATION_TRIGGER_DISCONNECT,
    TERMINATION_TRIGGER_EXTERNAL_ORDER,
    TERMINATION_TRIGGER_OPERATOR,
    TERMINATION_TRIGGER_TIMEOUT,
    ExecutionSignal,
    ExecutionTerminated,
    ExecutionTerminationController,
    termination_ack_now,
)

if TYPE_CHECKING:
    from axile.executor.abstract_executor.base import ExecutionContext, Executor
    from axile.executor.quota import Quota


@dataclass(slots=True)
class ExecutionRuntimeBindings:
    """宿主与当前执行共享的外部绑定。"""

    execution_context: dict[str, object] = field(default_factory=dict)
    progress_observer: Callable[[str], None] | None = None
    control_session: Quota | None = None
    termination_controller: ExecutionTerminationController | None = None


@dataclass(frozen=True, slots=True)
class _ActiveTermination:
    """
    当前生效的终止视图.

    Attributes
    ----------
    trigger : str
        终止来源为人工、超时或交易断线。
    mode : str | None
        终止模式，决定下游是否撤挂单。
    reason : str | None
        终止原因描述。

    Notes
    -----
    这是一个**只读派生视图**，不是新的状态持有者：人工终止的真实状态在 controller 里
    （而 controller 自身也只是对服务端 ``_execution_tasks`` 的读透传），总超时则由
    ``start_time`` 与 ``execution_timeout`` 现算。把两个来源在同一处收敛成同一形状，
    是为了让各个终止入口不必各自重复一遍优先级判定。
    """

    trigger: str
    mode: str | None
    reason: str | None


class ExecutionRuntime:
    """单次 execution 的可变状态中心."""

    def __init__(self, *, owner: Executor, bindings: ExecutionRuntimeBindings) -> None:
        self.owner = owner
        self.channel_type = owner.channel_type
        self.logger = owner.logger
        self.bindings = bindings
        self.start_time = clock_now()
        self._started = clock_monotonic()
        # 默认 0（不启用）：只有 execute() 里的 reset_for_execute 会装入真实额度，
        # 因此绕过 execute() 直接构造 runtime 的路径（测试、只读查询）天然不受 deadline 影响。
        self.execution_timeout = 0
        self.memory: dict[str, object] = {}
        self._local_execution_id: str | None = None
        self._connection_failure: str | None = None
        self._wake = ExecutionSignal()
        self._deadline_acked_at: str | None = None
        self._deadline_ack_lock = threading.Lock()

    @property
    def execution_context(self) -> ExecutionContext:
        """临时执行编号只属于本轮，不写回跨请求复用的宿主。"""
        context = self.bindings.execution_context
        if self._local_execution_id and not context.get("execution_id"):
            return {**context, "execution_id": self._local_execution_id}
        return context

    def reset_for_execute(self, *, execution_timeout: int) -> None:
        """
        在真正执行前重置本次运行时的易失状态.

        Parameters
        ----------
        execution_timeout : int
            本次执行的总超时秒数；``<= 0`` 表示不启用 deadline。必填：
            该值决定本次执行的兜底额度，不给默认是为了逼调用方明确表态。

        Notes
        -----
        ``start_time`` 与 ``execution_timeout`` 必须在同一次调用里一起落地：
        二者共同构成 deadline，分开设置会留出「新执行的起点配旧执行的额度」的窗口。
        """
        self.start_time = clock_now(tz=self.start_time.tzinfo)
        self._started = clock_monotonic()
        self.execution_timeout = int(execution_timeout)
        self._local_execution_id = (
            None if self.bindings.execution_context.get("execution_id") else self.owner.ledger.execution or uuid4().hex
        )
        self.memory = {}
        with self._deadline_ack_lock:
            self._deadline_acked_at = None

    def elapsed_seconds(self) -> float:
        """返回当前 execution 已耗时秒数."""
        return clock_monotonic() - self._started

    @property
    def control_session(self) -> Quota | None:
        """当前 runtime 绑定的账户控制 guard."""
        return self.bindings.control_session

    @property
    def termination_controller(self) -> ExecutionTerminationController | None:
        """当前 runtime 绑定的协作式终止控制器."""
        return self.bindings.termination_controller

    @property
    def deadline(self) -> float | None:
        """从同一个单调时钟起点给引擎和外部调用划定截止时间。"""
        return self._started + self.execution_timeout if self.execution_timeout > 0 else None

    def deadline_remaining_seconds(self) -> float | None:
        """返回剩余秒数，未设置截止时间时返回 None。"""
        deadline = self.deadline
        return None if deadline is None else deadline - clock_monotonic()

    @property
    def wake_event(self) -> ExecutionSignal:
        """有人工终止控制器时复用同一个等待事件。"""
        controller = self.termination_controller
        return controller.cancel_event if controller is not None else self._wake

    def disconnect(self, reason: str) -> None:
        """只终止这一轮。重连不得清除正在运行的线程已经收到的断线信号。"""
        self._connection_failure = reason
        self.wake_event.set()

    def _current_termination(self) -> _ActiveTermination | None:
        """
        以统一优先级判定当前是否处于终止状态.

        Returns
        -------
        _ActiveTermination | None
            当前生效的终止；未终止时返回 ``None``。

        Notes
        -----
        人工 terminate 优先于总超时：前者携带调用方明确指定的 mode 与 reason，后者只是兜底。

        deadline 判定**不能**放在「无 controller 就早返回」之后：多进程 worker 路径根本不绑
        controller，那样会让总超时在该渠道上完全失效。这里没有任何按 controller 的早返回，
        两个来源各自独立判定。
        """
        if self._connection_failure is not None:
            return _ActiveTermination(
                TERMINATION_TRIGGER_DISCONNECT, ExecutionTerminateMode.GRACEFUL.value, self._connection_failure
            )
        if interruption := self.owner.ledger.interruption:
            return _ActiveTermination(
                TERMINATION_TRIGGER_EXTERNAL_ORDER,
                ExecutionTerminateMode.GRACEFUL.value,
                interruption,
            )
        controller = self.termination_controller
        if controller is not None and controller.is_requested():
            return _ActiveTermination(
                trigger=TERMINATION_TRIGGER_OPERATOR,
                mode=controller.mode(),
                reason=controller.reason(),
            )

        remaining = self.deadline_remaining_seconds()
        if remaining is None or remaining > 0.0:
            return None

        # 总超时是硬中断，不是「有序收尾」：它要防的就是渠道挂死，若还要等撤单往返回话，
        # 兜底本身就被架在了它要兜的东西上——渠道真卡住时 deadline 也跟着卡住。
        # 因此报 graceful，让执行引擎跳过撤单直接抛出；残留挂单交由下一次执行
        # 开工前的 cancel_all_orders 清理，或按账本里的订单号人工处理。
        return _ActiveTermination(
            trigger=TERMINATION_TRIGGER_TIMEOUT,
            mode=ExecutionTerminateMode.GRACEFUL.value,
            reason=f"执行总超时（{self.execution_timeout}s）",
        )

    def is_termination_requested(self) -> bool:
        """当前 execution 是否已收到 terminate 请求，或已超过总超时."""
        return self._current_termination() is not None

    def get_termination_mode(self) -> str | None:
        """读取当前 terminate 模式；总超时用 ``graceful``（不撤单）."""
        active = self._current_termination()
        return None if active is None else active.mode

    def report_progress(self, phase: str) -> None:
        """报告当前阶段；观测失败不能改变执行结果。"""
        observer = self.bindings.progress_observer
        if observer is not None:
            try:
                observer(phase)
            except Exception as exc:
                self.logger.warning(f"执行进度更新失败: {exc}")

    def handle_termination_checkpoint(self, symbol: str | None = None) -> None:
        """
        在 execution 检查点响应 terminate 请求或总超时.

        Parameters
        ----------
        symbol : str | None, optional
            当前检查点所属品种。

        Raises
        ------
        ExecutionTerminated
            已收到人工 terminate 请求，或本次执行已超过总超时。

        Notes
        -----
        终止的判定与优先级全部收敛在 :meth:`_current_termination`；这里只负责
        「首次确认后抛出」。区分人工与超时一律读 ``trigger``。
        """
        active = self._current_termination()
        if active is None:
            return

        raise ExecutionTerminated(
            reason=active.reason,
            mode=active.mode,
            acked_at=self._acknowledge(active),
            trigger=active.trigger,
        )

    def _acknowledge(self, active: _ActiveTermination) -> str | None:
        """并发检查点复用首次确认时间，人工终止仍由控制器推进状态。"""
        if active.trigger != TERMINATION_TRIGGER_OPERATOR:
            with self._deadline_ack_lock:
                if self._deadline_acked_at is None:
                    self._deadline_acked_at = termination_ack_now()
                return self._deadline_acked_at
        controller = self.termination_controller
        if controller is None:
            return None
        controller.acknowledge_if_requested()
        return controller.acked_at

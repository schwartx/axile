"""执行的外部绑定、审计序号和终止信号。

超时从连接完成后的 reset_for_execute 单调时刻起算。Rust 停止派发新意图，
既有 SDK 调用仍需回收回执。人工终止可指定撤挂单，硬超时保留恢复证据。
"""

from __future__ import annotations

import threading
from collections.abc import Callable, Mapping
from dataclasses import dataclass, field
from itertools import count
from typing import TYPE_CHECKING

from axile.domain.execution import (
    ExecutionEventStatus,
    ExecutionEventType,
    ExecutionReasonFamily,
    ExecutionTerminateMode,
)
from axile.executor.abstract_executor.support import _coerce_int
from axile.executor.account_control.models import (
    AccountControlCounterDeltaWrite,
    AccountControlEventWrite,
)
from axile.executor.algorithms.utils.clock import clock_monotonic,clock_now
from axile.executor.audit import ExecutionAuditSink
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
    from axile.executor.abstract_executor.base import AbstractExecutor, AuditContext
    from axile.executor.account_control.guard import AccountControlGuard
    from axile.executor.models.unified_order import TradeRecord, UnifiedOrder


@dataclass(slots=True)
class ExecutionRuntimeBindings:
    """创建或同步 execution runtime 时注入的外部绑定."""

    audit_context: dict[str, object] = field(default_factory=dict)
    audit_sink: ExecutionAuditSink | None = None
    progress_observer: Callable[[str], None] | None = None
    account_control_guard: AccountControlGuard | None = None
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

    def __init__(self, *, owner: AbstractExecutor, bindings: ExecutionRuntimeBindings) -> None:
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
        self.audit_context: AuditContext = dict(bindings.audit_context)
        self.audit_sequence = count(1)
        self._connection_failure: str | None = None
        self._wake = ExecutionSignal()
        self._deadline_acked_at: str | None = None
        self._deadline_ack_lock = threading.Lock()

    def sync_bindings(self, bindings: ExecutionRuntimeBindings | None = None) -> None:
        """将最新 bindings 同步到当前 runtime."""
        if bindings is not None:
            self.bindings = bindings
        self.audit_context = dict(self.bindings.audit_context)

    def reset_for_execute(self, *, execution_timeout: int) -> None:
        """
        在真正执行前重置本次运行时的易失状态，但保留既有审计序列.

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
        self.memory = {}
        with self._deadline_ack_lock:
            self._deadline_acked_at = None

    def elapsed_seconds(self) -> float:
        """返回当前 execution 已耗时秒数."""
        return clock_monotonic() - self._started

    @property
    def account_control_guard(self) -> AccountControlGuard | None:
        """当前 runtime 绑定的账户控制 guard."""
        return self.bindings.account_control_guard

    @property
    def termination_controller(self) -> ExecutionTerminationController | None:
        """当前 runtime 绑定的协作式终止控制器."""
        return self.bindings.termination_controller

    @property
    def audit_sink(self) -> ExecutionAuditSink | None:
        """当前 runtime 绑定的 execution 审计输出 sink."""
        return self.bindings.audit_sink

    def export_account_control_records(
        self,
    ) -> tuple[list[AccountControlCounterDeltaWrite], list[AccountControlEventWrite]]:
        """导出当前 runtime 累积的账户控制记录."""
        guard = self.account_control_guard
        if guard is None:
            return [], []
        return guard.flush_records()

    @property
    def deadline(self)->float|None:
        """从同一个单调时钟起点给引擎和外部调用划定截止时间。"""
        return self._started+self.execution_timeout if self.execution_timeout>0 else None

    def deadline_remaining_seconds(self) -> float | None:
        deadline=self.deadline
        return None if deadline is None else deadline-clock_monotonic()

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
        if self.owner.account_orders.interruption:
            return _ActiveTermination(
                TERMINATION_TRIGGER_EXTERNAL_ORDER,
                ExecutionTerminateMode.GRACEFUL.value,
                self.owner.account_orders.interruption,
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
        # 开工前的 cancel_all_orders 清理，或按审计里的订单号人工处理。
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

    def next_audit_seq(self) -> int:
        """获取本次 execution 内单调递增的审计序号."""
        return next(self.audit_sequence)

    def emit_audit_event(
        self,
        *,
        event_type: object,
        status: object,
        reason_family: object,
        reason_code: str,
        symbol: str | None = None,
        intent_id: str | None = None,
        order_id: str | None = None,
        client_order_id: str | None = None,
        ts_exchange: str | None = None,
        seq: int | None = None,
        details: dict[str, object] | None = None,
        audit_context: AuditContext | None = None,
    ) -> bool:
        """写入执行审计事件；未配置审计上下文时静默跳过."""
        context = audit_context or self.audit_context
        execution_id = context.get("execution_id")
        account_id = _coerce_int(context.get("account_id"))
        algorithm = context.get("algorithm")
        audit_sink = self.audit_sink
        if not execution_id or account_id is None or not algorithm or audit_sink is None:
            return False

        return audit_sink.append_event(
            execution_id=str(execution_id),
            account_id=int(account_id),
            channel=self.channel_type,
            algorithm=str(algorithm),
            event_type=event_type,
            status=status,
            reason_family=reason_family,
            reason_code=reason_code,
            symbol=symbol,
            intent_id=intent_id,
            order_id=order_id,
            client_order_id=client_order_id,
            ts_exchange=ts_exchange,
            seq=seq if seq is not None else self.next_audit_seq(),
            details=details or {},
        )

    def emit_audit_artifact(
        self,
        *,
        artifact_type: object,
        content: dict[str, object],
        audit_context: AuditContext | None = None,
    ) -> bool:
        """写入执行审计附件；未配置审计上下文时静默跳过."""
        context = audit_context or self.audit_context
        execution_id = context.get("execution_id")
        audit_sink = self.audit_sink
        if not execution_id or audit_sink is None:
            return False

        return audit_sink.append_artifact(
            execution_id=str(execution_id),
            artifact_type=artifact_type,
            content=content,
        )

    def handle_termination_checkpoint(self, symbol: str | None = None) -> None:
        """
        在 execution 检查点响应 terminate 请求或总超时.

        Parameters
        ----------
        symbol : str | None, optional
            当前检查点所属品种，用于审计事件标注。

        Raises
        ------
        ExecutionTerminated
            已收到人工 terminate 请求，或本次执行已超过总超时。

        Notes
        -----
        终止的判定与优先级全部收敛在 :meth:`_current_termination`；这里只负责
        「首次观测写一条 ACK 审计、然后抛出」。区分人工与超时一律读 ``trigger``。
        """
        active = self._current_termination()
        if active is None:
            return

        raise ExecutionTerminated(
            reason=active.reason,
            mode=active.mode,
            acked_at=self._acknowledge(active, symbol),
            trigger=active.trigger,
        )

    def _acknowledge(self, active: _ActiveTermination, symbol: str | None) -> str | None:
        """
        记录终止的首次 ACK，并在首次观测时写一条审计事件.

        Parameters
        ----------
        active : _ActiveTermination
            当前生效的终止。
        symbol : str | None
            当前检查点所属品种，用于审计事件标注。

        Returns
        -------
        str | None
            本次 execution 该终止来源的 ACK 时间；后续观测复用首次的取值。

        Notes
        -----
        两个来源的 ACK 闩形状相同、语义不同，故各自留一份：controller 那份在首次确认时
        还会回调服务端把状态推进到 ``TERMINATING``，总超时这份没有对应的对外副作用。

        去重是必需的：检查点在订单等待循环里每轮被调用多次，再乘以按品种并行的线程数，
        不去重会让一次超时喷出几十条同样的审计事件、且各线程各报一个时间。总超时这份
        用「``acked_at`` 是否已落地」本身充当幂等标记，而不是另立一个布尔位——后者可由
        前者推导，两份状态迟早会不同步。
        """
        if active.trigger != TERMINATION_TRIGGER_OPERATOR:
            with self._deadline_ack_lock:
                if self._deadline_acked_at is not None:
                    return self._deadline_acked_at
                acked_at = termination_ack_now()
                self._deadline_acked_at = acked_at

            self._emit_termination_acked_event(
                active,
                symbol=symbol,
                acked_at=acked_at,
                extra_details={
                    "elapsed_seconds": round(self.elapsed_seconds(), 3),
                    "execution_timeout": self.execution_timeout,
                },
            )
            return acked_at

        controller = self.termination_controller
        if controller is None:
            return None

        if controller.acknowledge_if_requested():
            self._emit_termination_acked_event(active, symbol=symbol, acked_at=controller.acked_at)
        return controller.acked_at

    def _emit_termination_acked_event(
        self,
        active: _ActiveTermination,
        *,
        symbol: str | None,
        acked_at: str | None,
        extra_details: dict[str, object] | None = None,
    ) -> None:
        """
        写入 terminate 确认审计事件.

        Notes
        -----
        人工终止与总超时**共用** ``execution_termination_acked`` 事件类型，区分放在
        ``details.termination.trigger``：前端按事件类型做穷举渲染，新增事件类型会掉进
        兜底分支显示英文原串。
        """
        termination_details: dict[str, object] = {
            "trigger": active.trigger,
            "mode": active.mode,
            "reason": active.reason,
            "symbol": symbol,
            "acked_at": acked_at,
        }
        if extra_details is not None:
            termination_details.update(extra_details)

        self.emit_audit_event(
            event_type=ExecutionEventType.EXECUTION_TERMINATION_ACKED,
            status=ExecutionEventStatus.WARNING,
            reason_family=ExecutionReasonFamily.SYSTEM,
            reason_code="COMMON.EXECUTION_TERMINATION_ACKED",
            symbol=symbol,
            details={"termination": termination_details},
        )

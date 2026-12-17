"""原生额度请求的 I/O、持久化收据和监控展示。"""

from __future__ import annotations

from collections.abc import Callable
from contextvars import ContextVar
from datetime import datetime
from threading import Event, RLock
from typing import Any
from uuid import uuid4
from weakref import finalize
from zoneinfo import ZoneInfo

from loguru import logger

from axile.common.trade_channel import TradeChannel
from axile.executor.account_control.context import control_command, controlled_source, quota_deadlines
from axile.executor.account_control.exceptions import AccountControlBlockedError
from axile.executor.account_control.models import (
    AccountControlContextKind,
    AccountControlCounterDeltaWrite,
    AccountControlEventWrite,
    AccountControlPolicy,
    AccountControlSource,
)
from axile.executor.account_control.records import ControlRecords, _business_metadata
from axile.executor.account_control.scope import account_control_scope
from axile.executor.algorithms.utils.clock import Clock, get_default_clock


def dispatch[R](
    owner: Any,
    operation: str,
    call: Callable[..., R],
    *,
    symbol: str | None = None,
    ticket: int | None = None,
    metadata: dict[str, object] | None = None,
    session: ControlIO | None = None,
) -> R:
    """交给账户账本调度；离线入口也复用宿主账本，不自行发放许可。"""
    getter = getattr(owner, "get_control_session", None)
    io = session if session is not None else getter() if getter else None
    if io is None:
        io = ControlIO.standalone(owner, None, get_default_clock())
    with account_control_scope(owner, io):
        return io.dispatch(operation, call, symbol=symbol, ticket=ticket, metadata=metadata)


class ControlIO(ControlRecords):
    """绑定一次执行或独立操作的审计来源，队列及用量属于账户账本。"""

    def __init__(
        self,
        *,
        account_id: int | None,
        execution_id: str | None,
        channel: TradeChannel,
        policy: AccountControlPolicy,
        baseline: dict[str, Any] | None = None,
        clock: Callable[[], datetime] | None = None,
        wait_clock: Clock | None = None,
        termination_checkpoint: Callable[[str | None], None] | None = None,
        context_kind: AccountControlContextKind = AccountControlContextKind.EXECUTION,
        source: AccountControlSource = AccountControlSource.ALGORITHM,
    ) -> None:
        self.instance_id = uuid4().hex
        self.monitor_incomplete = False
        self._monitor_seq = 0
        self.counter_mirror: Callable[[str, list[AccountControlCounterDeltaWrite]], None] | None = None
        self.monitor_outcome_sink: Callable[[AccountControlEventWrite], None] | None = None
        self.account_id = account_id
        self.execution_id = execution_id
        self.context_kind = context_kind
        self.source = source
        self.channel = channel
        self.policy = policy
        self._clock = clock
        self._wait_clock = get_default_clock() if wait_clock is None else wait_clock
        self._termination_checkpoint = termination_checkpoint
        self._state_lock = RLock()
        self.port = None

        self._active: ContextVar[tuple[int, ...]] = ContextVar("control_call", default=())
        self._metadata: dict[int, dict[str, object]] = {}
        self._baseline = baseline

    @classmethod
    def standalone(cls, owner, run, clock):
        """离线或独立执行没有持久化账户，仍使用原生队列和柜台冷却。"""
        return cls(
            account_id=None,
            execution_id=run,
            channel=owner.channel_type,
            policy=AccountControlPolicy(timezone="UTC"),
            wait_clock=clock,
            termination_checkpoint=owner.handle_termination_checkpoint,
        )

    def bind(self, port) -> None:
        """同一账户的人工、执行和目录查询入口绑定同一账本。"""
        with self._state_lock:
            if self.port is port:
                return
            if self.port is not None:
                raise RuntimeError("流控会话不能切换账本")
            port.ledger.open_control(
                self.instance_id,
                (str(self.account_id) if self.account_id is not None else None, str(self.channel)),
                self.source.value,
                self.policy,
                self._now_ms(),
                self._baseline,
            )
            finalize(self, port.ledger.close_control, self.instance_id)
            self.port = port
            del self._baseline

    def set_termination_checkpoint(self, callback: Callable[[str | None], None] | None) -> None:
        """
        绑定等待期间可调用的终止检查点.

        Parameters
        ----------
        callback : Callable[[str | None], None] | None
            额度等待前后调用的检查函数；参数为当前 symbol。
        """
        self._termination_checkpoint = callback

    def wake(self) -> None:
        """唤醒账本上所有等待者，重新检查终止状态。"""
        if self.port is not None:
            with self.port.control_lock:
                for event in self.port.control_signals.values():
                    event.set()

    def notify_external(self, ticket):
        """通知指定的外部请求重新检查队列。"""
        with self.port.control_lock:
            if (event := self.port.control_signals.get(ticket)) is not None:
                event.set()

    def _listen(self, ticket):
        event = Event()
        with self.port.control_lock:
            self.port.control_signals[ticket] = event
        return event

    def _unlisten(self, ticket, next_ticket):
        with self.port.control_lock:
            self.port.control_signals.pop(ticket, None)
        self._signal(next_ticket)

    def _signal(self, ticket):
        if ticket is None:
            return
        with self.port.control_lock:
            event = self.port.control_signals.get(ticket)
        if event is not None:
            event.set()
        elif self.port.on_change is not None:
            self.port.on_change()

    def _now_ms(self):
        if self._clock is None:
            return int(self._wait_clock.time() * 1000)
        current = self._clock()
        if current.tzinfo is None:
            current = current.replace(tzinfo=ZoneInfo(self.policy.timezone))
        return int(current.timestamp() * 1000)

    def dispatch[R](self, operation: str, call: Callable[..., R], *, symbol=None, metadata=None, ticket=None) -> R:
        """仅传递外部时钟、调用上下文和 SDK 回调，许可及结果由 Rust 管理。"""
        fields = _business_metadata(metadata)
        return self.port.ledger.dispatch(
            self,
            (ticket, operation, symbol, fields.get("order_id")),
            controlled_source(self, self.source).value,
            quota_deadlines.get(),
            control_command.get(),
            call,
            fields,
        )

    def _blocked(self, index, hit, metadata):
        if metadata:
            self._metadata[index] = metadata
        request, ms, *_ = self.port.ledger.control_event(self.instance_id, index)[0]
        operation, symbol = request[2:4]
        detail = self._detail(operation, symbol, ms, hit)
        return AccountControlBlockedError(
            detail.message(),
            details=detail,
            account_id=self.account_id,
            execution_id=self.execution_id,
            channel=self.channel,
            operation=operation,
            symbol=symbol,
        )

    def _started(self, index, mirror, metadata):
        if metadata:
            self._metadata[index] = metadata
        self._active.set((*self._active.get(), index))
        if mirror and self.counter_mirror is not None:
            self.counter_mirror(self.instance_id, self._build_counter_deltas(index))

    def discard(self, ticket):
        """释放未发送的引擎指令并唤醒后继。"""
        self._signal(self.port.ledger.discard_operation(ticket, self._now_ms()))

    def monitor_snapshot(self):
        """读取冻结的账本视图和最近审计记录。"""
        from copy import copy

        from axile.executor.account_control.monitor import render_control_snapshot

        with self._state_lock:
            self._monitor_seq += 1
            frozen = copy(self)
            frozen._view = None
            frozen._events = []
            if self.port is not None:
                frozen._view = self.port.ledger.control_view(self.instance_id, self._now_ms())
                frozen._events = [
                    self._event(i, row) for i, row in self.port.ledger.control_events(self.instance_id, 100)
                ]
        return render_control_snapshot(frozen)

    def active_attempt_indices(self):
        """返回用于关联渠道回报的当前调用栈。"""
        return self._active.get()

    def current_wait(self):
        """读取最近指令的等待时间和命中规则。"""
        indices = self._active.get()
        if not indices:
            return 0, ()
        row = self.port.ledger.control_event(self.instance_id, indices[-1])[0]
        return max(0, row[1] - row[0][4]), tuple(f"{h[1]}.{h[2][0]}" for _, h in row[2])

    def update_event_outcome(self, event_index, *, outcome, metadata=None):
        """按事件编号交付渠道异步回报。"""
        with self._state_lock:
            self.port.ledger.control_outcome(self.instance_id, event_index, outcome)
            if metadata:
                self._metadata.setdefault(event_index, {}).update(_business_metadata(metadata))
        self._finished(event_index)

    def _finished(self, event_index):
        self._active.set(tuple(i for i in self._active.get() if i != event_index))
        with self._state_lock:
            ledger = self.port.ledger
            if self.monitor_outcome_sink is None:
                return
            updated = self._event(event_index, ledger.control_event(self.instance_id, event_index))
        try:
            self.monitor_outcome_sink(updated)
        except Exception:
            logger.exception("流控结果监控回填失败")

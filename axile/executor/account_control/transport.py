"""原生额度请求的 I/O、持久化收据和监控展示。"""

from __future__ import annotations

from collections.abc import Callable, Mapping
from contextvars import ContextVar
from datetime import datetime
from threading import Event, RLock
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
from axile.executor.account_control.registry import ensure_default_account_control_registry_bootstrapped
from axile.executor.account_control.snapshot import AccountControlCounterSnapshot, AccountControlRecentAllowedSnapshot
from axile.executor.algorithms.utils.clock import Clock, get_default_clock


class AccountControlAttempt:
    """
    表示一次已经放行的账户控制尝试.

    Notes
    -----
    该对象用于在真实对外交互完成后回填最终 outcome 与附加元数据。
    """

    def __init__(self, guard: "ControlIO", event_index: int) -> None:
        self._guard = guard
        self._event_index = event_index

    def record_outcome(self, outcome: str, *, metadata: Mapping[str, object] | None = None) -> None:
        """
        在对外交互结果落定后更新事件事实.

        Parameters
        ----------
        outcome : str
            调用完成后的最终结果。
        metadata : Mapping[str, object] | None, optional
            需要合并回事件中的附加元数据。
        """
        self._guard.update_event_outcome(self._event_index, outcome=outcome, metadata=metadata)


class ControlIO(ControlRecords):
    """绑定一次执行或独立操作的审计来源，队列及用量属于账户账本。"""

    def __init__(
        self,
        *,
        account_id: int | None,
        execution_id: str | None,
        channel: TradeChannel,
        policy: AccountControlPolicy,
        baseline: AccountControlCounterSnapshot,
        baseline_date: str | None = None,
        recent_allowed_snapshot: AccountControlRecentAllowedSnapshot | None = None,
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
        self._baseline = baseline, recent_allowed_snapshot or AccountControlRecentAllowedSnapshot(), baseline_date

    @classmethod
    def standalone(cls, owner, run, clock):
        """离线或独立执行没有持久化账户，仍使用原生队列和柜台冷却。"""
        return cls(
            account_id=None,
            execution_id=run,
            channel=owner.channel_type,
            policy=AccountControlPolicy(timezone="UTC"),
            baseline=AccountControlCounterSnapshot(),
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
            baseline, snapshot, date = self._baseline
            date = date or self._current_context().window.control_date
            registry = ensure_default_account_control_registry_bootstrapped()
            port.ledger.open_control(
                self.instance_id,
                (str(self.account_id) if self.account_id is not None else None, str(self.channel)),
                self.source.value,
                self.policy,
                {key: list(operation.groups) for key, operation in registry.operations.items()},
                [
                    *(
                        ((date, None, kind.value, start, op), n)
                        for (kind, start, op), n in baseline.account_counts.items()
                    ),
                    *(
                        ((date, symbol, kind.value, start, op), n)
                        for (symbol, kind, start, op), n in baseline.symbol_counts.items()
                    ),
                ],
                [
                    *(((None, op), when) for (op,), when in snapshot.account_timestamps.items()),
                    *snapshot.symbol_timestamps.items(),
                ],
                self._now_ms(),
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
        if self.port is not None:
            with self.port.control_lock:
                for event in self.port.control_signals.values():
                    event.set()

    def notify_external(self, ticket):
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

    def request(self, operation, *, symbol=None, metadata=None, ticket=None):
        ledger = self.port.ledger
        source = controlled_source(self, self.source)
        index, blocked = ledger.authorize(
            self,
            self.instance_id,
            (ticket, operation, symbol, (metadata or {}).get("order_id")),
            source.value,
            quota_deadlines.get(),
            control_command.get(),
            self._termination_checkpoint,
        )
        if metadata:
            self._metadata[index] = _business_metadata(metadata)
        if blocked:
            receipt = ledger.control_event(self.instance_id, index)[0]
            detail = self._detail(operation, symbol, receipt[1], blocked)
            raise AccountControlBlockedError(
                detail.message(),
                details=detail,
                account_id=self.account_id,
                execution_id=self.execution_id,
                channel=self.channel,
                operation=operation,
                symbol=symbol,
            )
        self._active.set((*self._active.get(), index))
        attempt = AccountControlAttempt(self, index)
        if operation == "place_order" and self.counter_mirror is not None:
            try:
                self.counter_mirror(self.instance_id, self._build_counter_deltas(index))
            except BaseException:
                attempt.record_outcome("downstream_error")
                raise
        return attempt

    def send_check(self):
        index = self._active.get()[-1]
        return lambda: self.port.ledger.confirm_operation(
            self.instance_id, index, self._now_ms(), self._wait_clock.monotonic()
        )

    def discard(self, ticket):
        self._signal(self.port.ledger.discard_operation(ticket, self._now_ms()))

    def monitor_snapshot(self):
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
        return self._active.get()

    def current_wait(self):
        indices = self._active.get()
        if not indices:
            return 0, ()
        row = self.port.ledger.control_event(self.instance_id, indices[-1])[0]
        return max(0, row[1] - row[0][4]), tuple(f"{h[1]}.{h[2][0]}" for _, h in row[2])

    def update_event_outcome(self, event_index, *, outcome, metadata=None):
        self._active.set(tuple(i for i in self._active.get() if i != event_index))
        with self._state_lock:
            ledger = self.port.ledger
            ledger.control_outcome(self.instance_id, event_index, outcome)
            if metadata:
                self._metadata.setdefault(event_index, {}).update(_business_metadata(metadata))
            if self.monitor_outcome_sink is None:
                return
            updated = self._event(event_index, ledger.control_event(self.instance_id, event_index))
        try:
            self.monitor_outcome_sink(updated)
        except Exception:
            logger.exception("流控结果监控回填失败")

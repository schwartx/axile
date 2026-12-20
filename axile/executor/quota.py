"""渠道调用上下文与账户账本的等待信号。"""

from __future__ import annotations

from contextlib import contextmanager, nullcontext
from contextvars import ContextVar
from dataclasses import dataclass, field
from functools import partial
from threading import Event, Lock
from typing import Any
from uuid import uuid4
from weakref import finalize

from loguru import logger

from axile.executor.algorithms.utils.clock import get_default_clock

_scope: ContextVar[tuple | None] = ContextVar("quota_scope", default=None)
quota_deadlines: ContextVar[tuple[float, ...]] = ContextVar("quota_deadlines", default=())
control_command: ContextVar[object | None] = ContextVar("control_command", default=None)


class AccountControlBlockedError(RuntimeError):
    """本地额度规则或交易时段阻断。"""

    def __init__(
        self,
        message,
        *,
        account_id,
        execution_id,
        channel,
        operation,
        symbol=None,
        details=None,
        reason_code=None,
        execution_error=None,
    ):
        super().__init__(message)
        self.account_id = account_id
        self.execution_id = execution_id
        self.channel = channel
        self.operation = operation
        self.symbol = symbol
        self.details = details
        self.reason_code = reason_code
        self.execution_error = execution_error or message


def scoped_session(owner):
    """读取当前调用的局部额度会话。"""
    scope = _scope.get()
    return scope[1] if scope and scope[0] is owner else None


@contextmanager
def account_control_scope(owner, guard, *, source=None):
    """只切换当前调用的会话和来源，账本在会话创建时绑定。"""
    if guard.ledger is not owner.ledger:
        raise RuntimeError("流控会话不属于当前账户账本")
    if source is None and scoped_session(owner) is guard:
        yield
        return
    token = _scope.set((owner, guard, source or guard.operation_source))
    try:
        yield
    finally:
        _scope.reset(token)


@contextmanager
def quota_wait_budget(*deadlines):
    """为嵌套操作追加额度等待期限。"""
    token = quota_deadlines.set((*quota_deadlines.get(), *(t for t in deadlines if t is not None)))
    try:
        yield
    finally:
        quota_deadlines.reset(token)


def dispatch(owner, operation, call, *, symbol=None, ticket=None, metadata=None):
    """按当前账户操作的额度会话调度渠道调用。"""
    guard = get_control_session(owner)
    resident = getattr(owner, "risk", None)
    if guard is None and resident is not None:
        session = resident.background()
    else:
        if guard is None:
            from axile.executor.catalog_execution import checkpoint

            guard = Quota.standalone(owner.ledger, owner.channel_type, checkpoint=partial(checkpoint, owner))
        session = nullcontext(guard)
    with session as guard, account_control_scope(owner, guard):
        return guard.dispatch(operation, call, symbol=symbol, ticket=ticket, metadata=metadata)


@dataclass(eq=False, kw_only=True)
class Quota:
    """会话持有渠道回调，额度状态由账户账本独占。"""

    account_id: int | None
    execution_id: str | None
    channel: str
    policy: Any
    baseline: dict | None = None
    wait_clock: Any = field(default_factory=get_default_clock)
    termination_checkpoint: Any = None
    context_kind: str = "execution"
    source: str = "algorithm"
    instance_id: str = field(default_factory=lambda: uuid4().hex, init=False)
    started_at_ms: int | None = None
    monitor_incomplete: bool = False
    monitor_outcome_sink: Any = None
    counter_mirror: Any = None
    ledger: Any = field(default=None, init=False)
    _lock: Any = field(default_factory=Lock, init=False)
    _active: Any = field(default_factory=lambda: ContextVar("control_call", default=()), init=False)

    @classmethod
    def standalone(cls, ledger, channel, run=None, *, clock=None, checkpoint=None):
        """为不持久化的独立调用直接绑定账本。"""
        from axile.server._native import _core

        guard = cls(
            account_id=None,
            execution_id=run,
            channel=channel,
            policy=_core.AccountControlPolicy(timezone="UTC"),
            wait_clock=clock or get_default_clock(),
            termination_checkpoint=checkpoint,
        )
        guard.bind(ledger)
        return guard

    def bind(self, ledger):
        """将会话绑定至唯一的账户账本。"""
        with self._lock:
            if self.ledger is ledger:
                return
            if self.ledger is not None:
                raise RuntimeError("流控会话不能切换账本")
            identity = (str(self.account_id) if self.account_id is not None else None, self.channel)
            ledger.open_control(self.instance_id, identity, self.source, self.policy, self._now_ms(), self.baseline)
            finalize(self, ledger.close_control, self.instance_id)
            self.ledger = ledger
            self.baseline = None

    @property
    def operation_source(self) -> str:
        """人工撤单可借用交易额度，来源只在当前调用中生效。"""
        scope = _scope.get()
        return scope[2] if scope and scope[1] is self else self.source

    def _now_ms(self):
        return int(self.wait_clock.time() * 1000)

    def dispatch(self, operation, call, *, symbol=None, metadata=None, ticket=None):
        """向账本提交渠道操作及其调用上下文。"""
        fields = dict(metadata or {})
        if self.channel == "ctp" and (operation == "place_order" or operation.startswith("Req")):
            send = call

            def call(*args):
                from axile.executor.ctp.errors import CtpRequestError

                try:
                    return send(*args)
                except CtpRequestError as exc:
                    if exc.return_code == -3:
                        self.ledger.broker_limit("ctp_second", self._now_ms())
                    if exc.return_code is not None:
                        for index in self.active_attempt_indices():
                            self.update_event_outcome(
                                index, outcome="broker_sync_rejected", metadata={"return_code": exc.return_code}
                            )
                    raise

        return self.ledger.dispatch(
            self,
            (ticket, operation, symbol, fields.get("order_id")),
            self.operation_source,
            quota_deadlines.get(),
            control_command.get(),
            call,
            fields,
        )

    def _blocked(self, detail, message):
        return AccountControlBlockedError(
            message,
            details=detail,
            account_id=self.account_id,
            execution_id=self.execution_id,
            channel=self.channel,
            operation=detail["operation"],
            symbol=detail.get("symbol"),
        )

    def _started(self, index):
        self._active.set((*self._active.get(), index))

    def _finished(self, index):
        self._active.set(tuple(i for i in self._active.get() if i != index))

    def pin_attempts(self, indices, pinned: bool) -> None:
        """柜台请求仍可能收到回报时保留其额度记录。"""
        self.ledger.control_pin(self.instance_id, indices, pinned)

    def active_attempt_indices(self):
        """返回当前调用栈中用于关联柜台回报的操作序号。"""
        return self._active.get()

    def current_wait(self):
        """读取当前操作的等待时长和命中规则。"""
        indices = self._active.get()
        return self.ledger.control_wait(self.instance_id, indices[-1]) if indices else (0, ())

    def update_event_outcome(self, index, *, outcome, metadata=None):
        """将异步回报交给账本并通知监控端。"""
        event = self.ledger.control_update(self, index, outcome, metadata or {})
        if event and self.monitor_outcome_sink:
            try:
                self.monitor_outcome_sink(event)
            except Exception:
                logger.exception("流控结果监控回填失败")

    def monitor_snapshot(self, display=True):
        """读取账本生成的监控快照。"""
        return self.ledger.control_snapshot(self, display)

    def flush_records(self):
        """导出待持久化的计数增量和诊断记录。"""
        if self.ledger is None or self.account_id is None or self.execution_id is None:
            return [], []
        return self.ledger.control_records(self)

    def discard(self, ticket):
        """释放未发送的请求并唤醒后继请求。"""
        self._signal(self.ledger.discard_operation(ticket, self._now_ms()))

    def wake(self):
        """唤醒账户账本的所有等待者。"""
        if self.ledger is not None:
            with self.ledger.control_lock:
                for event in self.ledger.control_signals.values():
                    event.set()

    def _listen(self, ticket):
        event = getattr(self.wait_clock, "event", Event)()
        with self.ledger.control_lock:
            self.ledger.control_signals[ticket] = event
        return event

    def _unlisten(self, ticket, next_ticket):
        with self.ledger.control_lock:
            self.ledger.control_signals.pop(ticket, None)
        self._signal(next_ticket)

    def notify_external(self, ticket):
        """唤醒指定请求并返回是否存在等待者。"""
        with self.ledger.control_lock:
            event = self.ledger.control_signals.get(ticket)
        if event is not None:
            event.set()
        return event is not None

    def _signal(self, ticket):
        if ticket is not None and not self.notify_external(ticket) and self.ledger.on_change is not None:
            self.ledger.on_change(False)


def get_control_session(owner):
    """优先使用当前调用借用的额度，否则使用账户主会话。"""
    resident = getattr(owner, "risk", None)
    return scoped_session(owner) or (resident.primary if resident is not None else owner.primary_quota)

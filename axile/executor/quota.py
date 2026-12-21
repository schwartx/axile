"""账户请求调度与交易接口调用。"""

from __future__ import annotations

from collections.abc import Callable
from contextlib import contextmanager, nullcontext
from contextvars import ContextVar
from dataclasses import dataclass, field
from functools import partial
from threading import Event, Lock
from typing import Any, cast
from uuid import uuid4
from weakref import finalize

from axile.executor.algorithms.utils.clock import get_default_clock
from axile.server._native._trading import Order, Risk

_scope: ContextVar[tuple | None] = ContextVar("quota_scope", default=None)


class AccountControlBlockedError(RuntimeError):
    """本地额度规则或交易时段阻断。"""

    def __init__(
        self,
        message,
        *,
        account_id,
        execution_id,
        broker_type,
        operation,
        symbol=None,
        reason_code=None,
        execution_error=None,
    ):
        super().__init__(message)
        self.account_id = account_id
        self.execution_id = execution_id
        self.broker_type = broker_type
        self.operation = operation
        self.symbol = symbol
        self.reason_code = reason_code
        self.execution_error = execution_error or message


@contextmanager
def account_control_scope(guard, *, source=None, command=None):
    """来源只在当前调用生效，账户归属由绑定的原生风控确定。"""
    scope = _scope.get()
    if command is None and scope and scope[0] is guard:
        command = scope[2]
    token = _scope.set((guard, source or guard.operation_source, command))
    try:
        yield
    finally:
        _scope.reset(token)


def dispatch[T](owner, operation, call: Callable[..., T], *, symbol=None, ticket=None, metadata=None) -> T:
    """按当前账户操作的额度会话调度交易接口调用。"""
    guard = get_control_session(owner)
    resident = getattr(owner, "risk", None)
    if guard is None and resident is not None:
        session = resident.background(owner.config)
    else:
        if guard is None:
            guard = Quota.standalone(owner.broker_type)
        session = nullcontext(guard)
    with session as guard, account_control_scope(guard):
        return Quota.dispatch(guard, operation, call, symbol=symbol, ticket=ticket, metadata=metadata)


class AccountRisk(Risk):
    """同一账户的所有额度会话共享等待事件和执行唤醒回调。"""

    __slots__ = ("signals", "on_change")

    def __init__(self):
        self.signals = {}
        self.on_change = None

    def register_waiter(self, ticket):
        """为 Rust 调度的等待请求提供线程唤醒事件。"""
        event = self.signals[ticket] = Event()
        return event

    def wake(self):
        """唤醒账户内所有等待者。"""
        for event in tuple(self.signals.values()):
            event.set()

    def notify_external(self, ticket):
        """唤醒指定请求并返回是否存在等待者。"""
        event = self.signals.get(ticket)
        if event is not None:
            event.set()
        return event is not None

    def signal(self, ticket):
        """额度队首没有交易接口线程等待时，交给执行引擎推进。"""
        if ticket is not None and not self.notify_external(ticket) and self.on_change is not None:
            self.on_change()


@dataclass(eq=False, kw_only=True)
class Quota:
    """会话持有交易接口回调，额度状态由账户风控独占。"""

    account_id: int | None
    execution_id: str | None
    broker_type: str
    policy: Any
    wait_clock: Any = field(default_factory=get_default_clock)
    termination_checkpoint: Any = None
    context_kind: str = "execution"
    source: str = "algorithm"
    instance_id: str = field(default_factory=lambda: uuid4().hex, init=False)
    started_at_ms: int | None = None
    storage_path: str | None = None
    counter_mirror: Callable[[bytes], None] | None = None
    risk: Any = field(default=None, init=False)
    _lock: Any = field(default_factory=Lock, init=False)

    @classmethod
    def standalone(cls, broker_type, run=None, *, risk=None, clock=None):
        """为不持久化的独立调用直接绑定风控。"""
        from axile.server._native._core import AccountControlPolicy

        guard = cls(
            account_id=None,
            execution_id=run,
            broker_type=broker_type,
            policy=AccountControlPolicy(timezone="UTC"),
            wait_clock=clock or get_default_clock(),
        )
        guard.bind(risk)
        return guard

    def bind(self, risk=None, *, active=None):
        """将会话绑定至唯一的账户风控。"""
        with self._lock:
            if risk is None:
                risk = AccountRisk()
            if self.risk is risk:
                return
            if self.risk is not None:
                raise RuntimeError("流控会话不能切换风控")
            identity = (self.account_id, self.broker_type)
            self.started_at_ms = self._now_ms()
            risk.open_control(
                self.instance_id,
                identity,
                self.source,
                self.policy.flow_input(),
                self.started_at_ms,
                self.storage_path,
                active,
            )
            finalize(self, risk.close_control, self.instance_id)
            self.risk = risk

    @property
    def operation_source(self) -> str:
        """人工撤单可借用交易额度，来源只在当前调用中生效。"""
        scope = _scope.get()
        return scope[1] if scope and scope[0] is self else self.source

    def _now_ms(self):
        return int(self.wait_clock.time() * 1000)

    def dispatch[T](self, operation, call: Callable[..., T], *, symbol=None, metadata=None, ticket=None) -> T:
        """向风控提交交易接口操作及其调用上下文。"""
        fields = dict(metadata or {})

        index = Quota._authorize(self, operation, symbol, ticket, fields.pop("order_id", None))
        blocked = self.risk.control_fields(self, index, fields)
        if blocked is not None:
            raise AccountControlBlockedError(
                blocked,
                account_id=self.account_id,
                execution_id=self.execution_id,
                broker_type=self.broker_type,
                operation=operation,
                symbol=symbol,
            )

        # SDK 可能切换线程，发送许可必须绑定到原会话和本次请求。
        session = self.instance_id

        def confirm():
            self.risk.confirm(session, index, self._now_ms(), self.wait_clock.monotonic())

        try:
            if self.counter_mirror is not None:
                self.counter_mirror(self.risk.control_mirror(self, index))
            if operation in ("place_order", "cancel_order"):
                result = call(confirm)
                outcome = "submitted"
            else:
                result = call()
                fetched = operation in ("query_order", "query_trades", "query_account", "query_positions")
                outcome = "fetched" if fetched else "accepted"
            order = cast(Order, result).order_id if operation == "place_order" and result is not None else None
            self.risk.finish(session, index, outcome, order)
        except BaseException as exc:
            self.risk.finish(session, index, "downstream_error", limit=getattr(exc, "rate_limit_observation", None))
            raise
        return result

    def _authorize(self, operation, symbol, ticket, order):
        scope = _scope.get()
        active = scope[2] if scope and scope[0] is self else None
        validate = None
        if active is None:
            if ticket is not None:
                raise RuntimeError("缺少预留额度凭据")
        else:
            engine, command = active
            validate = partial(engine.authorize_request, command, self.instance_id, operation, symbol, ticket, order)
        return self.risk.wait_control(self, operation, symbol, order, validate)

    def monitor_snapshot(self, display=True, *, committed=None):
        """读取风控生成的监控快照。"""
        return self.risk.control_snapshot(self, self._now_ms(), display, committed)


def get_control_session(owner):
    """优先使用当前调用借用的额度，否则使用账户主会话。"""
    resident = getattr(owner, "risk", None)
    scope = _scope.get()
    if resident is None:
        return owner.primary_quota
    if scope and scope[0].risk is resident.native:
        return scope[0]
    return resident.primary

"""账户请求调度与渠道调用。"""

from __future__ import annotations

from contextlib import contextmanager, nullcontext
from contextvars import ContextVar
from dataclasses import dataclass, field
from functools import partial
from threading import Event, Lock
from typing import Any
from uuid import uuid4
from weakref import finalize

from axile.executor.algorithms.utils.clock import get_default_clock
from axile.server._native import _trading

_scope: ContextVar[tuple | None] = ContextVar("quota_scope", default=None)
quota_deadlines: ContextVar[tuple[float, ...]] = ContextVar("quota_deadlines", default=())
command_budget: ContextVar[object | None] = ContextVar("command_budget", default=None)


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


@contextmanager
def account_control_scope(guard, *, source=None):
    """来源只在当前调用生效，账户归属由绑定的原生风控确定。"""
    token = _scope.set((guard, source or guard.operation_source))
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
        session = resident.background(owner.config)
    else:
        if guard is None:
            from axile.executor.catalog_execution import checkpoint

            guard = Quota.standalone(owner.channel_type, checkpoint=partial(checkpoint, owner.broker, None))
        session = nullcontext(guard)
    with session as guard, account_control_scope(guard):
        return guard.dispatch(operation, call, symbol=symbol, ticket=ticket, metadata=metadata)


class AccountRisk(_trading.Risk):
    """同一账户的所有额度会话共享等待事件和执行唤醒回调。"""

    __slots__ = ("signals", "on_change")

    def __init__(self):
        self.signals = {}
        self.on_change = None

    def wake(self):
        """唤醒账户内所有等待者。"""
        for event in tuple(self.signals.values()):
            event.set()


@dataclass(eq=False, kw_only=True)
class Quota:
    """会话持有渠道回调，额度状态由账户风控独占。"""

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
    counter_mirror: Any = None
    risk: Any = field(default=None, init=False)
    _lock: Any = field(default_factory=Lock, init=False)

    @classmethod
    def standalone(cls, channel, run=None, *, risk=None, clock=None, checkpoint=None):
        """为不持久化的独立调用直接绑定风控。"""
        from axile.server._native import _core

        guard = cls(
            account_id=None,
            execution_id=run,
            channel=channel,
            policy=_core.AccountControlPolicy(timezone="UTC"),
            wait_clock=clock or get_default_clock(),
            termination_checkpoint=checkpoint,
        )
        guard.bind(risk)
        return guard

    def bind(self, risk=None):
        """将会话绑定至唯一的账户风控。"""
        with self._lock:
            if risk is None:
                risk = AccountRisk()
            if self.risk is risk:
                return
            if self.risk is not None:
                raise RuntimeError("流控会话不能切换风控")
            identity = (str(self.account_id) if self.account_id is not None else None, self.channel)
            risk.open_control(
                self.instance_id, identity, self.source, self.policy.flow_input(), self._now_ms(), self.baseline
            )
            finalize(self, risk.close_control, self.instance_id)
            self.risk = risk
            self.baseline = None

    @property
    def operation_source(self) -> str:
        """人工撤单可借用交易额度，来源只在当前调用中生效。"""
        scope = _scope.get()
        return scope[1] if scope and scope[0] is self else self.source

    def _now_ms(self):
        return int(self.wait_clock.time() * 1000)

    def dispatch(self, operation, call, *, symbol=None, metadata=None, ticket=None):
        """向风控提交渠道操作及其调用上下文。"""
        fields = dict(metadata or {})
        if self.channel == "ctp" and (operation == "place_order" or operation.startswith("Req")):
            from axile.executor.ctp import control_request

            operation = control_request(operation, fields)

        index = self._authorize(operation, symbol, ticket, fields.get("order_id"))
        blocked = self.risk.control_fields(self, index, fields)
        if blocked is not None:
            raise self._blocked(*blocked)

        # SDK 可能切换线程，发送许可必须绑定到原会话和本次请求。
        session = self.instance_id

        def confirm():
            self.risk.confirm(session, index, self._now_ms(), self.wait_clock.monotonic())

        try:
            if self.counter_mirror is not None:
                self.counter_mirror(session, *self.risk.control_mirror(self, index))
            if operation in ("place_order", "cancel_order"):
                result = call(confirm)
                outcome = "submitted"
            else:
                result = call()
                fetched = operation in ("query_order", "query_trades") or (
                    operation in ("query_account", "query_positions") and "request_name" not in fields
                )
                outcome = "fetched" if fetched else "accepted"
            order = result.order_id if operation == "place_order" and result is not None else None
            self.risk.finish(session, index, outcome, order)
        except BaseException as exc:
            self.risk.finish(session, index, "downstream_error", limit=getattr(exc, "rate_limit_observation", None))
            raise
        return result

    def _authorize(self, operation, symbol, ticket, order):
        budget = command_budget.get()
        deadlines = quota_deadlines.get()
        session = self.instance_id
        source = self.operation_source
        checkpoint = self.termination_checkpoint
        if budget is None:
            if ticket is not None:
                raise RuntimeError("缺少预留额度凭据")
            deadline, cleanup, reserved = min(deadlines, default=None), False, None
        else:
            validate = partial(budget, session, operation, symbol, deadlines, ticket, order)
            deadline, cleanup, reserved = validate()

        clock = self.wait_clock
        ms = self._now_ms()
        key = self.risk.enqueue(session, reserved, operation, symbol, ms, deadline)
        event = None
        try:
            while True:
                if event is not None:
                    event.clear()
                if checkpoint is not None and not cleanup:
                    checkpoint(symbol)
                ms = self._now_ms()
                now = clock.monotonic()
                if reserved is not None:
                    validate()
                index, delay, next_ticket = self.risk.poll(session, key, source, order, ms, now)
                if index is not None:
                    return index
                if event is None:
                    # 先注册再重查，避免漏掉注册期间的额度释放或中断。
                    event = self._listen(key[1])
                    continue
                self._signal(next_ticket)
                if delay is None:
                    event.wait()
                elif not clock.event_wait(event, delay) and clock.monotonic() <= now and self._now_ms() <= ms:
                    raise TimeoutError("流控等待已达到时钟边界")
        finally:
            next_ticket = self.risk.release(key, ms)
            if event is not None:
                self.risk.signals.pop(key[1], None)
            self._signal(next_ticket)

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

    def monitor_snapshot(self, display=True):
        """读取风控生成的监控快照。"""
        frame = self.risk.control_snapshot(self, self._now_ms(), display)
        if display:
            frame["actual_policy"] = self.policy.model_dump()
        return frame

    def flush_records(self):
        """导出待持久化的计数增量和诊断记录。"""
        if self.risk is None or self.account_id is None or self.execution_id is None:
            return [], []
        return self.risk.control_records(self)

    def wake(self):
        """唤醒账户风控的所有等待者。"""
        if self.risk is not None:
            self.risk.wake()

    def _listen(self, ticket):
        event = getattr(self.wait_clock, "event", Event)()
        self.risk.signals[ticket] = event
        return event

    def notify_external(self, ticket):
        """唤醒指定请求并返回是否存在等待者。"""
        event = self.risk.signals.get(ticket)
        if event is not None:
            event.set()
        return event is not None

    def _signal(self, ticket):
        if ticket is not None and not self.notify_external(ticket) and self.risk.on_change is not None:
            self.risk.on_change()


def get_control_session(owner):
    """优先使用当前调用借用的额度，否则使用账户主会话。"""
    resident = getattr(owner, "risk", None)
    scope = _scope.get()
    if resident is None:
        return owner.primary_quota
    if scope and scope[0].risk is resident.native:
        return scope[0]
    return resident.primary

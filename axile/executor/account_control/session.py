"""原生额度请求的 I/O、持久化收据和监控展示。"""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from datetime import datetime, timedelta
from threading import Event, RLock
from contextvars import ContextVar
from typing import Callable
from uuid import uuid4
from zoneinfo import ZoneInfo

from loguru import logger

from axile.common.serialization import copy_data, to_payload
from axile.common.trade_channel import TradeChannel
from axile.executor.account_control.context import controlled_source, quota_wait_remaining
from axile.executor.account_control.diagnostics import AccountControlHit
from axile.executor.account_control.exceptions import AccountControlBlockedError
from axile.executor.account_control.models import (
    AccountControlBucketType,
    AccountControlContextKind,
    AccountControlCounterDeltaWrite,
    AccountControlDecision,
    AccountControlEventWrite,
    AccountControlOperationPolicy,
    AccountControlPolicy,
    AccountControlScopePolicy,
    AccountControlScopeType,
    AccountControlSource,
)
from axile.executor.account_control.registry import ensure_default_account_control_registry_bootstrapped
from axile.executor.account_control.snapshot import (
    AccountControlCounterSnapshot,
    AccountControlRecentAllowedSnapshot,
)
from axile.executor.account_control.warnings import AccountControlQuotaWarning
from axile.executor.algorithms.utils.clock import Clock, clock_now, get_default_clock
from axile.executor.termination_cleanup import cleanup_guard_allowed
from axile.server._native import _simulation

type AccountCounterKey = tuple[str, AccountControlBucketType, str, str]


def _normalize_metadata(metadata: Mapping[str, object] | None) -> dict[str, object]:
    if metadata is None:
        return {}
    return {str(key): value for key, value in metadata.items()}


def _business_metadata(metadata: Mapping[str, object] | None) -> dict[str, object]:
    """过滤调用方输入，确保风控保留字段只能由评估器写入。"""
    return {
        key: value
        for key, value in _normalize_metadata(metadata).items()
        if key not in {"account_control_hit", "account_control_wait_hits", "quota_warning"}
    }


def _merge_metadata(
    base: Mapping[str, object] | None,
    overlay: Mapping[str, object] | None,
) -> dict[str, object]:
    return {
        **_normalize_metadata(base),
        **_normalize_metadata(overlay),
    }


@dataclass(frozen=True)
class AccountControlWindow:
    """
    表示当前时刻对应的控制时间窗口.

    Attributes
    ----------
    control_date : str
        当前控制日期。
    day_bucket_start : str
        日级时间桶起始时间。
    minute_bucket_start : str
        分钟级时间桶起始时间。
    """

    control_date: str
    day_bucket_start: str
    minute_bucket_start: str


@dataclass(frozen=True)
class AccountControlEvaluationContext:
    """
    表示一次额度评估使用的时间上下文.

    Attributes
    ----------
    local_now : datetime
        当前策略时区下的本地时间。
    occurred_at_ms : int
        当前评估对应的毫秒时间戳。
    window : AccountControlWindow
        当前时间所属的控制窗口。
    """

    local_now: datetime
    occurred_at_ms: int
    window: AccountControlWindow


def resolve_control_window(
    timezone_name: str,
    *,
    now: datetime | None = None,
) -> AccountControlWindow:
    """
    按策略时区解析当前的日级与分钟级时间桶.

    Parameters
    ----------
    timezone_name : str
        需要使用的 IANA 时区名称。
    now : datetime | None, optional
        指定的当前时间；为空时使用系统当前时间。

    Returns
    -------
    AccountControlWindow
        当前时间对应的控制窗口。
    """
    tz = ZoneInfo(timezone_name)
    current = clock_now(tz=tz) if now is None else now
    local_now = current.replace(tzinfo=tz) if current.tzinfo is None else current.astimezone(tz)
    day_start = local_now.replace(hour=0, minute=0, second=0, microsecond=0, tzinfo=None)
    minute_start = local_now.replace(second=0, microsecond=0, tzinfo=None)
    return AccountControlWindow(
        control_date=local_now.date().isoformat(),
        day_bucket_start=day_start.isoformat(),
        minute_bucket_start=minute_start.isoformat(),
    )


class AccountControlAttempt:
    """
    表示一次已经放行的账户控制尝试.

    Notes
    -----
    该对象用于在真实对外交互完成后回填最终 outcome 与附加元数据。
    """

    def __init__(self, guard: "ControlSession | None", event_index: int | None) -> None:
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
        if self._guard is None or self._event_index is None:
            return
        self._guard.update_event_outcome(self._event_index, outcome=outcome, metadata=metadata)


def _rules(scope: AccountControlScopePolicy) -> list:
    return [
        None if rule is None else (rule.limit, rule.on_trigger.value == "block")
        for rule in (scope.per_day, scope.per_minute, scope.min_interval_ms)
    ]


class ControlSession:
    """绑定一次执行或独立操作的审计来源，队列及用量属于账户账本。"""

    def __init__(
        self,
        *,
        account_id: int | None,
        execution_id: str | None,
        channel: TradeChannel,
        policy: AccountControlPolicy | None,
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
        # 日期明确的历史缺口不会在跨日后永久阻断新单。
        self.incomplete_control_dates: frozenset[str] = frozenset()
        self.counter_integrity_unavailable = False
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
        self._port = None
        self._usage = None
        self._event_seq = 0
        self._active: ContextVar[tuple[int, ...]] = ContextVar("control_call", default=())
        self._events: list[AccountControlEventWrite] = []
        self._quota_warnings: dict[str, AccountControlQuotaWarning] = {}
        self._registry = ensure_default_account_control_registry_bootstrapped()
        self._baseline = baseline, recent_allowed_snapshot or AccountControlRecentAllowedSnapshot(), baseline_date
        if self._enabled():
            assert policy is not None
            ops = {}
            for name in set(self._registry.operations) | set(policy.operations):
                op = policy.operation(name) or AccountControlOperationPolicy()
                ops[name] = (
                    op.priority,
                    _rules(op.account),
                    None if op.symbol is None else _rules(op.symbol),
                    op.daily_warning_percent,
                    list(self._get_operation_group_keys(name)),
                )
            groups = {k: (_rules(v), self._get_group_operation_keys(k)) for k, v in policy.groups.items()}
            self._usage = _simulation.ControlUsage(policy.timezone, ops, groups)

    def bind(self, port) -> None:
        """同一账户的人工、执行和目录查询入口绑定同一账本。"""
        with self._state_lock:
            if self._port is port:
                return
            if self._port is not None:
                raise RuntimeError("流控会话不能切换账本")
            if not self._enabled():
                self._port = port
                return
            baseline, snapshot, date = self._baseline
            date = date or self._current_context().window.control_date
            port.ledger.load_control(
                (str(self.account_id), str(self.channel)),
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
            )
            self._port = port
            del self._baseline

    @property
    def port(self):
        with self._state_lock:
            if self._port is None:
                from axile.executor.account_orders import LedgerAdapter

                self.bind(LedgerAdapter())
            return self._port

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
        if self._port is not None:
            with self._port.control_lock:
                for event in self._port.control_signals.values():
                    event.set()

    def _notify(self, ticket: int | None) -> None:
        if ticket is None:
            return
        port = self.port
        if (event := port.control_signals.get(ticket)) is not None:
            event.set()
        elif port.on_change is not None:
            port.on_change()

    def _now_ms(self) -> int:
        if self._clock is None:
            return int(self._wait_clock.time() * 1000)
        return self._current_context().occurred_at_ms

    def _context_at(self, ms: int) -> AccountControlEvaluationContext:
        assert self.policy is not None
        local_now = datetime.fromtimestamp(ms / 1000, ZoneInfo(self.policy.timezone))
        return AccountControlEvaluationContext(
            local_now, ms, resolve_control_window(self.policy.timezone, now=local_now)
        )

    def native_context(self, wall: int):
        if self._usage is None:
            return None
        return self._usage, wall, controlled_source(self, self.source).value

    def deliver(self, ticket, blocked) -> None:
        if ticket is not None:
            with self.port.control_lock:
                self._notify(ticket)
        for order_id, receipt in blocked:
            self._record(receipt, {"order_id": order_id} if order_id else None)

    def _checkpoint(self, operation, symbol):
        if not cleanup_guard_allowed(self, operation, symbol) and self._termination_checkpoint is not None:
            self._termination_checkpoint(symbol)

    def request(self, operation, *, symbol=None, metadata=None, ticket=None) -> AccountControlAttempt:
        if self._usage is None:
            return AccountControlAttempt(None, None)
        if ticket is not None:
            receipt = self.port.ledger.consume_operation(ticket, operation, symbol, (metadata or {}).get("order_id"))
        else:
            receipt = self._external(operation, symbol)
        attempt = self._record(receipt, metadata)
        if attempt is None:
            detail = self._detail(operation, symbol, receipt[1], receipt[3])
            raise AccountControlBlockedError(
                detail.message(),
                details=detail,
                account_id=self.account_id,
                execution_id=self.execution_id,
                channel=self.channel,
                operation=operation,
                symbol=symbol,
            )
        return attempt

    def _external(self, operation, symbol):
        """独立 SDK 请求只等待原生队列指定的事件或期限。"""
        self._checkpoint(operation, symbol)
        port = self.port
        event = Event()
        budget = quota_wait_remaining.get()
        source = controlled_source(self, self.source).value
        with port.control_lock:
            key = port.ledger.request_operation(self._usage, operation, symbol, self._now_ms())
            port.control_signals[key[1]] = event
        try:
            while True:
                self._checkpoint(operation, symbol)
                with port.control_lock:
                    event.clear()
                    now = self._now_ms()
                    receipt, delay = port.ledger.resume_operation(
                        self._usage, key, now, source, None if budget is None else budget()
                    )
                    if receipt is not None:
                        return receipt
                    self._notify(port.ledger.next_operation(now))
                if delay is None:
                    event.wait()
                else:
                    self._wait_clock.event_wait(event, delay)
        finally:
            with port.control_lock:
                del port.control_signals[key[1]]
                self._notify(port.ledger.release_operation(key, self._now_ms()))

    def _detail(self, operation, symbol, ms, hit):
        scope, key, (rule, limit, current, blocked, delay) = hit
        return self._build_hit(
            rule_kind=rule,
            scope_key=key,
            symbol=symbol if scope == "symbol" else None,
            is_group=scope == "group",
            operation=operation,
            current=current,
            limit=limit,
            action="block" if blocked else "wait",
            context=self._context_at(ms),
            message_symbol=symbol,
            wait_ms=delay,
        )

    def _record(self, receipt, metadata) -> AccountControlAttempt | None:
        (_, priority, operation, symbol, entered), ms, waits, blocked, warning = receipt
        context = self._context_at(ms)
        fields = _business_metadata(metadata)
        groups = self._get_operation_group_keys(operation)
        labels = tuple(f"{hit[1]}.{hit[2][0]}" for _, hit in waits)
        if waits or groups or priority != 100 or ms > entered:
            fields.update(waited_ms=max(0, ms - entered), priority=priority, groups=list(groups), rules=list(labels))
        if waits:
            fields["account_control_wait_hits"] = [
                self._detail(operation, symbol, at, hit).to_metadata() for at, hit in waits
            ]
        if blocked:
            fields["account_control_hit"] = self._detail(operation, symbol, ms, blocked).to_metadata()
        with self._state_lock:
            if warning:
                fields = self._warning(operation, context, fields, warning)
            index = self._append_operation_event(
                operation=operation,
                symbol=symbol,
                metadata=fields,
                control_date=context.window.control_date,
                decision=AccountControlDecision.BLOCKED if blocked else AccountControlDecision.ALLOWED,
                counted=not blocked,
                outcome="policy_blocked" if blocked else "pending",
                occurred_at_ms=ms,
            )
        if blocked:
            return None
        self._active.set((*self._active.get(), index))
        attempt = AccountControlAttempt(self, index)
        if operation == "place_order" and self.counter_mirror is not None:
            try:
                self.counter_mirror(self.instance_id, self._build_counter_deltas(operation))
            except BaseException:
                attempt.record_outcome("downstream_error")
                raise
        return attempt

    def discard(self, ticket: int) -> None:
        if self._usage is not None and (unused := self.port.ledger.discard_operation(ticket)) is not None:
            order_id, receipt = unused
            attempt = self._record(receipt, {"order_id": order_id} if order_id else None)
            if attempt is not None:
                attempt.record_outcome("downstream_error")

    def monitor_snapshot(self) -> dict[str, object]:
        from copy import copy
        from axile.executor.account_control.monitor import render_control_snapshot

        with self._state_lock:
            self._monitor_seq += 1
            frozen = copy(self)
            frozen._events = list(self._events[-100:])
            frozen._quota_warnings = dict(self._quota_warnings)
            # 监控可能先于 Worker 绑定到达，不能让只读采样占用本轮账户。
            frozen._view = frozen.port.ledger.control_view() if self._enabled() else None
        return render_control_snapshot(frozen)

    def current_wait(self) -> tuple[int, tuple[str, ...]]:
        """仅在渠道同步拒绝时读取正在调用的审计收据。"""
        active = self._active.get()
        if not active:
            return 0, ()
        fields = self._events[active[-1]].metadata or {}
        return int(fields.get("waited_ms", 0)), tuple(fields.get("rules", ()))

    def update_event_outcome(
        self,
        event_index: int,
        *,
        outcome: str,
        metadata: Mapping[str, object] | None = None,
    ) -> None:
        """
        更新某次已记录事件的最终结果.

        Parameters
        ----------
        event_index : int
            需要更新的事件索引。
        outcome : str
            事件最终结果。
        metadata : Mapping[str, object] | None, optional
            需要合并到原事件中的附加元数据。
        """
        self._active.set(tuple(i for i in self._active.get() if i != event_index))
        with self._state_lock:
            event = self._events[event_index]
            # 同步返回可能晚于异步拒绝，不能把已知拒绝覆盖成“已提交”。
            if event.outcome in {"broker_rejected", "broker_sync_rejected"}:
                outcome = event.outcome
            updated = copy_data(
                event,
                update={"outcome": outcome, "metadata": _merge_metadata(event.metadata, _business_metadata(metadata))},
            )
            self._events[event_index] = updated
        if self.monitor_outcome_sink is not None:
            try:
                self.monitor_outcome_sink(updated)
            except Exception:
                logger.exception("流控结果监控回填失败")

    def active_attempt_indices(self) -> tuple[int, ...]:
        """取得当前线程受控调用身份，供渠道在真实发送前关联回调。"""
        return self._active.get()

    def flush_records(self) -> tuple[list[AccountControlCounterDeltaWrite], list[AccountControlEventWrite]]:
        """
        导出当前 execution 产生的计数增量与事件事实.

        Returns
        -------
        tuple[list[AccountControlCounterDeltaWrite], list[AccountControlEventWrite]]
            待刷盘的计数器增量列表与事件列表。
        """
        if not self._enabled():
            return [], []
        assert self.account_id is not None
        assert self.execution_id is not None

        with self._state_lock:
            counter_deltas = self._build_counter_deltas()
            return counter_deltas, list(self._events)

    def _enabled(self) -> bool:
        return self.account_id is not None and self.execution_id is not None and self.policy is not None

    def _current_context(self) -> AccountControlEvaluationContext:
        assert self.policy is not None
        tz = ZoneInfo(self.policy.timezone)
        if self._clock is None:
            localized = datetime.fromtimestamp(self._wait_clock.time(), tz)
        else:
            current = self._clock()
            localized = current.replace(tzinfo=tz) if current.tzinfo is None else current.astimezone(tz)
        return AccountControlEvaluationContext(
            local_now=localized,
            occurred_at_ms=int(localized.timestamp() * 1000),
            window=resolve_control_window(self.policy.timezone, now=localized),
        )

    def _next_event_seq(self) -> int:
        self._event_seq += 1
        return self._event_seq

    def _build_event_uid(
        self,
        seq: int,
        operation: str,
        symbol: str | None,
        decision: AccountControlDecision,
    ) -> str:
        return f"{self.execution_id}:{self.instance_id}:{seq}:{operation}:{symbol or '-'}:{decision.value}"

    def _warning(self, operation, context, metadata, values):
        used, limit, percent, threshold = values
        key = f"{context.window.control_date}:{operation}"
        assert self.account_id is not None and self.execution_id is not None
        warning = AccountControlQuotaWarning(
            account_id=self.account_id,
            execution_id=self.execution_id,
            operation="place_order" if operation == "place_order" else "cancel_order",
            control_date=context.window.control_date,
            timezone=self.policy.timezone,
            occurred_at_ms=context.occurred_at_ms,
            used=used,
            limit=rule.limit,
            warning_percent=percent,
            threshold_count=threshold,
            remaining=max(0, rule.limit - used),
        )
        self._quota_warnings[key] = warning
        return _merge_metadata(metadata, {"quota_warning": to_payload(warning, mode="json")})

    def _append_operation_event(
        self,
        *,
        operation: str,
        symbol: str | None,
        metadata: Mapping[str, object] | None,
        control_date: str,
        decision: AccountControlDecision,
        counted: bool,
        outcome: str,
        occurred_at_ms: int,
    ) -> int:
        assert self.account_id is not None
        assert self.execution_id is not None
        seq = self._next_event_seq()
        self._events.append(
            AccountControlEventWrite(
                account_id=self.account_id,
                control_date=control_date,
                execution_id=self.execution_id,
                seq=seq,
                context_kind=self.context_kind,
                source=controlled_source(self, self.source),
                channel=self.channel,
                operation=operation,
                symbol=symbol,
                metadata=_normalize_metadata(metadata),
                decision=decision,
                counted=counted,
                outcome=outcome,
                event_uid=self._build_event_uid(seq, operation, symbol, decision),
                occurred_at_ms=occurred_at_ms,
            )
        )
        return len(self._events) - 1

    def _build_counter_deltas(self, only: str | None = None) -> list[AccountControlCounterDeltaWrite]:
        return [
            self._counter_delta(
                (date, AccountControlBucketType(kind), start, op), AccountControlSource(source), count, symbol
            )
            for ((date, symbol, kind, start, op), source), count in self._usage.rows()
            if only is None or op == only
        ]

    def _counter_delta(
        self, key: AccountCounterKey, source: AccountControlSource, count: int, symbol: str | None = None
    ) -> AccountControlCounterDeltaWrite:
        assert self.account_id is not None
        assert self.execution_id is not None
        control_date, bucket_type, bucket_start, operation = key
        scope = AccountControlScopeType.ACCOUNT if symbol is None else AccountControlScopeType.SYMBOL
        return AccountControlCounterDeltaWrite(
            account_id=self.account_id,
            execution_id=self.execution_id,
            context_kind=self.context_kind,
            source=source,
            control_date=control_date,
            bucket_type=bucket_type,
            bucket_start=bucket_start,
            scope_type=scope,
            symbol=symbol,
            operation=operation,
            delta_count=count,
            delta_uid=(
                f"{self.execution_id}:{self.instance_id}:{control_date}:{bucket_type.value}:{bucket_start}:"
                f"{scope.value}:{symbol if symbol is not None else '-'}:{operation}:{source.value}"
            ),
        )

    def _build_hit(
        self,
        *,
        rule_kind: str,
        scope_key: str,
        symbol: str | None,
        is_group: bool,
        operation: str,
        current: int,
        limit: int,
        action: str,
        context: AccountControlEvaluationContext,
        message_symbol: str | None,
        wait_ms: int,
    ) -> AccountControlHit:
        """从同一轮评估生成不可变快照。"""
        assert self.policy is not None
        interval = rule_kind in {"min_interval_ms", "broker"}
        window_start = None
        window_end = None
        if not interval:
            start = context.local_now.replace(second=0, microsecond=0)
            if rule_kind == "per_day":
                start = start.replace(hour=0, minute=0)
            end = start + (timedelta(days=1) if rule_kind == "per_day" else timedelta(minutes=1))
            window_start, window_end = start.isoformat(), end.isoformat()
        return AccountControlHit(
            rule_kind=rule_kind,
            scope_type="group" if is_group else ("symbol" if symbol is not None else "account"),
            scope_key=scope_key,
            scope_symbol=symbol,
            operation=operation,
            current_value=current,
            limit=limit,
            unit="milliseconds" if interval else "count",
            action=action,
            evaluated_at=context.local_now.isoformat(),
            account_id=self.account_id,
            symbol=message_symbol,
            control_date=None if interval else context.window.control_date,
            timezone=self.policy.timezone,
            window_start=window_start,
            window_end=window_end,
            retry_after_ms=None if limit == 0 else wait_ms,
        )

    def _get_count(
        self,
        *,
        control_date: str,
        bucket_type: AccountControlBucketType,
        bucket_start: str,
        scope_key: str,
        symbol: str | None,
        is_group: bool,
    ) -> int:
        ops = self._get_group_operation_keys(scope_key) if is_group else [scope_key]
        return self._view.count(ops, symbol, control_date, bucket_type.value, bucket_start)

    def _get_last_allowed_at_ms(
        self,
        *,
        scope_key: str,
        symbol: str | None,
        is_group: bool,
    ) -> int | None:
        ops = self._get_group_operation_keys(scope_key) if is_group else [scope_key]
        return self._view.last(ops, symbol)

    def _get_group_operation_keys(self, group_key: str) -> list[str]:
        operation_keys = {
            operation_key
            for operation_key, operation in self._registry.operations.items()
            if group_key in operation.groups
        }
        if self.policy is not None:
            operation_keys.update(self.policy.operations_in(group_key))
        return sorted(operation_keys)

    def _get_operation_group_keys(self, operation: str) -> tuple[str, ...]:
        registered_operation = self._registry.get_operation(operation)
        group_keys = set() if registered_operation is None else set(registered_operation.groups)
        if self.policy is not None:
            group_keys.update(self.policy.groups_for(operation))
        return tuple(sorted(group_keys))

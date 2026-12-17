"""流控审计与监控的只读投影。"""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from datetime import datetime, timedelta
from zoneinfo import ZoneInfo

from axile.common.serialization import to_payload
from axile.executor.account_control.diagnostics import AccountControlHit
from axile.executor.account_control.models import (
    AccountControlBucketType,
    AccountControlCounterDeltaWrite,
    AccountControlDecision,
    AccountControlEventWrite,
    AccountControlScopeType,
    AccountControlSource,
)
from axile.executor.account_control.warnings import AccountControlQuotaWarning
from axile.executor.algorithms.utils.clock import clock_now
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
    return AccountControlWindow(
        *_simulation.AccountLedger.control_window(timezone_name, int(local_now.timestamp() * 1000))
    )


class ControlRecords:
    """将账本的只读审计行转为存储和监控所需的 DTO。"""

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
        assert self.account_id is not None and self.execution_id is not None
        warning = AccountControlQuotaWarning(
            account_id=self.account_id,
            execution_id=self.execution_id,
            operation="place_order" if operation == "place_order" else "cancel_order",
            control_date=context.window.control_date,
            timezone=self.policy.timezone,
            occurred_at_ms=context.occurred_at_ms,
            used=used,
            limit=limit,
            warning_percent=percent,
            threshold_count=threshold,
            remaining=max(0, limit - used),
        )
        return {**metadata, "quota_warning": to_payload(warning, mode="json")}

    def _event(self, index, row) -> AccountControlEventWrite:
        receipt, source, outcome, order_id = row
        metadata = self._metadata.get(index, {})
        if order_id:
            metadata = {**metadata, "order_id": order_id}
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

        if warning:
            fields = self._warning(operation, context, fields, warning)
        decision = AccountControlDecision.BLOCKED if blocked else AccountControlDecision.ALLOWED
        return AccountControlEventWrite(
            account_id=self.account_id,
            control_date=context.window.control_date,
            execution_id=self.execution_id,
            seq=index + 1,
            context_kind=self.context_kind,
            source=AccountControlSource(source),
            channel=self.channel,
            operation=operation,
            symbol=symbol,
            metadata=fields,
            decision=decision,
            counted=not blocked,
            outcome=outcome,
            event_uid=self._build_event_uid(index + 1, operation, symbol, decision),
            occurred_at_ms=ms,
        )

    def _context_at(self, ms: int) -> AccountControlEvaluationContext:
        local_now = datetime.fromtimestamp(ms / 1000, ZoneInfo(self.policy.timezone))
        return AccountControlEvaluationContext(
            local_now, ms, resolve_control_window(self.policy.timezone, now=local_now)
        )

    def _current_context(self):
        return self._context_at(self._now_ms())

    def _build_counter_deltas(self, index=None):
        return [
            self._counter_delta(
                (date, AccountControlBucketType(kind), start, op), AccountControlSource(source), count, symbol
            )
            for ((date, symbol, kind, start, op), source), count in self.port.ledger.control_deltas(
                self.instance_id, index
            )
        ]

    def flush_records(self):
        if self.account_id is None or self.execution_id is None or self.port is None:
            return [], []
        with self._state_lock:
            return self._build_counter_deltas(), [
                self._event(i, row) for i, row in self.port.ledger.control_events(self.instance_id)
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

    def _get_group_operation_keys(self, key):
        return self.port.ledger.control_members(self.instance_id, key)

    def _get_operation_group_keys(self, key):
        return self.port.ledger.control_groups(self.instance_id, key)

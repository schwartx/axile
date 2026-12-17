"""执行记录数据库模型."""

from dataclasses import dataclass, field
from typing import Annotated, Any, Optional

from msgspec import Meta

from axile.domain.execution import (
    ExecutionTerminateMode,
)
from axile.server.db.models.base import (
    new_execution_id,
)


@dataclass(kw_only=True)
class ExecuteRecordBase:
    """持久化执行记录的共用字段."""

    execution_id: Annotated[Optional[str], Meta(description="执行链路唯一标识")] = field(
        default_factory=new_execution_id
    )
    is_success: int
    input_id: str | None = field(default=None)
    result_input_id: str | None = field(default=None)
    status: str | None = field(default=None)
    task_status: str | None = field(default=None)
    error: str | None = field(default=None)
    outcome: str | None = field(default=None)
    outcome_reason: str | None = field(default=None)
    reason_code: str | None = field(default=None)
    msg: str | None = field(default=None)
    execution_kind: str | None = field(default=None)
    channel_type: str | None = field(default=None)
    execution_time: float | None = field(default=None)
    success: bool | None = field(default=None)
    facts_complete: bool = field(default=False, metadata={"exclude": True})
    display_status: str | None = field(default=None)
    display_error: str | None = field(default=None)
    display_outcome: str | None = field(default=None)
    display_outcome_reason: str | None = field(default=None)
    termination_reason: str | None = field(default=None)
    termination_mode: str | None = field(default=None)
    termination_trigger: str | None = field(default=None)
    termination_requested_at: str | None = field(default=None)
    termination_acked_at: str | None = field(default=None)
    termination_finished_at: str | None = field(default=None)
    termination_cancel_attempted: bool | None = field(default=None)
    termination_forced: bool | None = field(default=None)
    termination_cancel_unconfirmed: bool | None = field(default=None)
    result_input_kind: str = field(default="absent", metadata={"exclude": True})
    result_input_value: Any = field(default=None, metadata={"exclude": True})
    audit_evidence: dict[str, Any] = field(default_factory=dict, metadata={"exclude": True})
    termination_evidence: dict[str, Any] = field(default_factory=dict, metadata={"exclude": True})
    termination_kind: str = field(default="absent", metadata={"exclude": True})
    termination_cancel_ids_kind: str = field(default="absent", metadata={"exclude": True})
    symbol: str | None = field(default=None, metadata={"exclude": True})
    technical_detail: str | None = field(default=None, metadata={"exclude": True})
    termination_cancel_count: int | None = field(default=None, metadata={"exclude": True})


@dataclass(kw_only=True)
class ExecutionTerminateRequest:
    """请求终止后台执行任务时的入参."""

    reason: Optional[str] = None
    mode: ExecutionTerminateMode = field(default=ExecutionTerminateMode.GRACEFUL)

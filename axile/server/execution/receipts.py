"""执行受理凭据只供查询、审计和中断收尾，不含可重放的交易请求。"""

from __future__ import annotations

from dataclasses import dataclass

from axile.common.serialization import from_payload
from axile.domain.execution import ExecutionKind, ExecutionTaskStatus, ExecutionTerminateMode
from axile.server.execution.live import live_hub
from axile.server.native_store import native_operation


@dataclass(frozen=True)
class Receipt:
    """账户已受理的执行身份与时间证据."""

    execution_id: str
    account_id: int
    kind: ExecutionKind
    trigger_source: str
    status: ExecutionTaskStatus
    cancel_requested_at: str | None
    cancel_reason: str | None
    terminate_mode: ExecutionTerminateMode | None


async def receipt(execution_id: str, account_id: int | None = None) -> Receipt | None:
    """按受理身份查询，合并请求返回原执行身份。"""
    row = await native_operation("execution_receipt", {"execution_id": execution_id, "account_id": account_id})
    return from_payload(Receipt, row)


async def open_receipts(account_id: int | None = None) -> list[Receipt]:
    """取得未收尾的受理证据。"""
    rows = await native_operation("execution_receipts", {"account_id": account_id})
    return [from_payload(Receipt, row) for row in rows]


async def active_slots(account_id: int) -> tuple[Receipt | None, Receipt | None]:
    """将受理和开跑时间投影到 API 的运行、等待位置。"""
    running = queued = None
    for row in await open_receipts(account_id):
        if row.status == ExecutionTaskStatus.QUEUED:
            queued = row
        else:
            running = row
    return running, queued


async def get_execution_status(execution_id: str):
    """从同一持久化快照读取受理凭据或已提交结果。"""
    return await native_operation("execution_read", {"op": "status", "execution_id": execution_id})


async def busy(account_id: int) -> bool:
    """包含准备中与终止中的执行。"""
    return bool(await open_receipts(account_id))


async def sync_account_live(account_id: int):
    """只将持久化槽位投影到现有 SSE，进度由账户提供。"""
    running, queued = await active_slots(account_id)
    current = running or queued
    if current is None:
        live_hub.clear_live_account(account_id)
        return
    pending = queued if running else None
    live_hub.publish_slots(
        account_id=account_id,
        execution_id=current.execution_id,
        kind=current.kind.value,
        status=current.status.value.lower(),
        phase=None if running else "queued",
        pending_execution_id=pending.execution_id if pending else None,
        pending_kind=pending.kind.value if pending else None,
    )

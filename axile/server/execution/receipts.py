"""执行受理凭据只供查询、审计和中断收尾，不含可重放的交易请求。"""

from __future__ import annotations

from dataclasses import dataclass

from axile.common.serialization import from_payload
from axile.domain.execution import ExecutionKind, ExecutionTaskStatus, ExecutionTerminateMode
from axile.server.connection_runtime import accounts
from axile.server.execution.live import publish_execution
from axile.server.native_store import native_operation


@dataclass(frozen=True)
class Receipt:
    """账户已受理的执行身份与时间证据."""

    execution_id: str
    account_id: int
    kind: ExecutionKind
    trigger_source: str
    status: ExecutionTaskStatus
    started_at: str | None
    cancel_requested_at: str | None
    cancel_reason: str | None
    terminate_mode: ExecutionTerminateMode | None


async def receipt(execution_id: str, account_id: int | None = None) -> Receipt | None:
    """按执行标识或原始请求标识查询受理凭据。"""
    row = await native_operation("execution_receipt", {"execution_id": execution_id, "account_id": account_id})
    return from_payload(Receipt, row)


async def open_receipts(account_id: int | None = None) -> list[Receipt]:
    """取得未收尾的受理证据。"""
    rows = await native_operation("execution_receipts", {"account_id": account_id})
    return [from_payload(Receipt, row) for row in rows]


async def get_execution_status(execution_id: str):
    """从同一持久化快照读取受理凭据或已提交结果。"""
    return await native_operation("execution_read", {"op": "status", "execution_id": execution_id})


async def busy(account_id: int) -> bool:
    """包含准备中与终止中的执行。"""
    return bool(await open_receipts(account_id))


async def sync_account_live(account_id: int):
    """串行读取受理凭据，避免旧查询覆盖后续取消。"""
    latest = accounts.get(account_id)
    if latest is None:
        return
    async with latest.slot_lock:
        rows = await open_receipts(account_id)
        if latest is accounts.get(account_id):
            publish_execution(latest, rows[0] if rows else None)

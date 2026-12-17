"""主进程将调仓、清仓直接交给账户，不重放结果不明的命令。"""

from dataclasses import dataclass
from typing import Literal

import grpc
from loguru import logger

from axile.channels.rebalance_signal import SIGNAL_CHANNEL
from axile.domain.execution import ExecutionKind
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.state import encode
from axile.server.account_runtime.supervisor import get_supervisor
from axile.server.account_runtime.views import get_views
from axile.server.db.models import new_execution_id, now_str
from axile.server.execution.receipts import receipt, sync_account_live
from axile.server.repositories import get_account_snapshot


class AccountExecutionAlreadyRunningError(RuntimeError):
    """清仓与当前账户任务冲突。"""


@dataclass(frozen=True)
class SubmitResult:
    """账户的受理结果。"""

    outcome: Literal["created", "coalesced", "skipped_busy"]
    execution_id: str | None
    account_id: int


async def submit(
    account_id: int,
    kind: ExecutionKind,
    trigger_source: str,
    *,
    payload: dict[str, object] | None = None,
    supplement_step_id: str | None = None,
    on_conflict: Literal["raise", "skip"] = "raise",
) -> SubmitResult:
    """按账户提交；RPC 返回仅表示受理。"""
    from axile.server.execution.supplements import SupplementNotRunnable, account_lock

    async with account_lock(account_id):
        account = await get_account_snapshot(account_id)
        if account is None or account.trade_channel == SIGNAL_CHANNEL:
            raise ValueError("账户不存在或不支持交易执行")
        handle = await get_supervisor().get(account_id)
        get_views().configure(handle, account.is_started, now_str())
        key = new_execution_id()
        if kind == ExecutionKind.CLEAR_POSITIONS:
            call = handle.stub.ClearPositions(
                pb.ClearPositionsRequest(execution_id=key, algorithm_json=encode(payload) if payload else b""),
                timeout=15,
            )
        else:
            data = payload or {}
            call = handle.stub.Execute(
                pb.ExecuteRequest(
                    execution_id=key,
                    trigger_source=trigger_source,
                    supplement_step_id=supplement_step_id,
                    session_json=encode(data["gm_session"]) if data.get("gm_session") else b"",
                ),
                timeout=15,
            )
        try:
            accepted = await call
        except grpc.aio.AioRpcError as error:
            known = await receipt(key, account_id)
            if not known or known.account_id != account_id:
                logger.error("执行受理未确认，禁止自动重发 account_id={} execution_id={}", account_id, key)
                raise RuntimeError(f"执行受理未确认，请核对执行 {key}，请勿重复提交") from error
            accepted = pb.ExecutionAccepted(
                execution_id=known.execution_id,
                outcome=pb.ExecutionAccepted.CREATED if key == known.execution_id else pb.ExecutionAccepted.COALESCED,
            )
        if accepted.outcome == pb.ExecutionAccepted.BUSY:
            if on_conflict == "skip":
                return SubmitResult("skipped_busy", None, account_id)
            raise AccountExecutionAlreadyRunningError(f"账户 {account_id} 已有交易任务在执行中")
        if accepted.outcome == pb.ExecutionAccepted.EXPIRED:
            raise SupplementNotRunnable("补发需求已取消或过期")
    try:
        await sync_account_live(account_id)
    except Exception:
        logger.exception("受理后更新执行投影失败 account_id={}", account_id)
    return SubmitResult(
        "coalesced" if accepted.outcome == pb.ExecutionAccepted.COALESCED else "created",
        accepted.execution_id,
        account_id,
    )

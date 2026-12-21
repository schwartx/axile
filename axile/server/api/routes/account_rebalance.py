"""账户调仓预览与目标刷新。"""

from __future__ import annotations

from typing import Any

from fastapi import APIRouter, HTTPException

from axile.server.account_runtime.supervisor import get_supervisor, session
from axile.server.account_runtime.transport import AccountRPCError, rpc
from axile.server.api.routes.account_support import (
    _get_account_or_404,
    ensure_account_current,
)
from axile.server.api.routes.portfolio import refresh_target_snapshot
from axile.server.portfolio_runner import PORTFOLIO_RPC_TIMEOUT

router = APIRouter()


@router.post("/{account_id}/rebalance_preview", response_model=None)
async def preview_rebalance(account_id: int) -> dict[str, Any]:
    """按当前绑定实时试算，不替换目标快照或历史持仓对照。"""
    account = await _get_account_or_404(account_id)
    ensure_account_current(account)
    try:
        result = await rpc(get_supervisor().portfolio(session(account), PORTFOLIO_RPC_TIMEOUT, preview=True))
    except (AccountRPCError, ConnectionError, TimeoutError) as exc:
        raise HTTPException(409, detail=str(exc)) from exc
    if result["validation_error"] is not None:
        raise HTTPException(422, detail=result["validation_error"]["message"])
    return {"rows": result["rows"], "error": result["error"]}


@router.post("/{account_id}/target_snapshot/refresh", response_model=None)
async def refresh_account_target_snapshot(account_id: int) -> dict[str, Any]:
    """按用户请求使用真实账户上下文重新计算并保存目标权重."""
    return await refresh_target_snapshot(account_id, by_account=True)

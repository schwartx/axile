"""账户历史资产快照."""

from __future__ import annotations

from fastapi import APIRouter, HTTPException, Query, Response
from starlette.concurrency import run_in_threadpool

from axile.server._native import _core
from axile.server.core.db import analysis_store

router = APIRouter()


@router.get("/{account_id}/asset_snapshots", response_model=None)
async def list_account_asset_snapshots(
    account_id: int,
    skip: int = Query(default=0, ge=0, le=2**63 - 1),
    limit: int = Query(default=100, ge=1, le=500),
) -> Response:
    """从一个原生读事务直接返回资产快照页。"""
    try:
        content = await run_in_threadpool(_core.asset_snapshots, analysis_store(), account_id, skip, limit)
        return Response(content=content, media_type="application/json")
    except _core.NativeError as error:
        if error.args[0] == "ACCOUNT_NOT_FOUND":
            raise HTTPException(404, detail="账户不存在") from error
        raise HTTPException(503, detail={"code": error.args[0], "message": error.args[1]}) from error

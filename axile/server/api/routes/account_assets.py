"""账户历史资产快照."""

from __future__ import annotations

from fastapi import APIRouter, Query, Response

from axile.server._native import _core
from axile.server.api.inputs import PageLimit
from axile.server.api.responses import analysis_json

router = APIRouter()


@router.get("/{account_id}/asset_snapshots", response_model=None)
async def list_account_asset_snapshots(
    account_id: int,
    skip: int = Query(default=0, ge=0, le=2**63 - 1),
    limit: PageLimit = 100,
) -> Response:
    """从一个原生读事务直接返回资产快照页。"""
    return await analysis_json(_core.asset_snapshots, account_id, skip, limit)

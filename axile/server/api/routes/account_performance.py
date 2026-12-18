"""账户回测设置；分析查询由 account_analysis 提供。"""

from typing import Annotated

from fastapi import APIRouter, Depends, Response

from axile.common.serialization import to_payload
from axile.server._native import _core
from axile.server.api.inputs import json_body
from axile.server.api.responses import account_error
from axile.server.db.models.base import now_str
from axile.server.db.models.performance import PerformanceSettings
from axile.server.native_store import native_operation

router = APIRouter()


@router.patch("/performance-settings/{account_id}", response_model=None)
async def save_performance_settings(
    account_id: int, settings: Annotated[PerformanceSettings, Depends(json_body(PerformanceSettings))]
):
    """原子更新设置，由事实版本失效触发重算。"""
    try:
        result = await native_operation(
            "account_update_backtest",
            {"account_id": account_id, "patch": to_payload(settings, mode="json"), "now": now_str()},
        )
        return Response(result, media_type="application/json")
    except _core.NativeError as error:
        raise account_error(error) from error

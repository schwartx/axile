"""CTP 报撤监测阈值更新。"""

from typing import Annotated

from fastapi import APIRouter, Depends, HTTPException

from axile.server._native import _core
from axile.server.api.inputs import json_body
from axile.server.api.routes.account_support import _get_account_snapshot_or_404
from axile.server.submission_monitor import (
    SubmissionMonitorUpdate,
    save_submission_monitor,
)

router = APIRouter()


@router.put("/{account_id}/orders/monitor", response_model=None)
async def update_submission_monitor(
    account_id: int, payload: Annotated[SubmissionMonitorUpdate, Depends(json_body(SubmissionMonitorUpdate))]
) -> dict:
    """立即保存并重评估监测阈值，不改变风控额度或触发交易。"""
    account = await _get_account_snapshot_or_404(account_id)
    if str(account.trade_channel) != "ctp":
        raise HTTPException(422, detail="当前仅支持 CTP 原生报撤监测")
    policy = _core.resolve_control_policy(account.account_control_preset, account.account_control_override)
    return await save_submission_monitor(account_id, payload, policy.timezone)

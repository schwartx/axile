"""CTP 报撤监测和历史提交记录。"""

from datetime import date, datetime
from typing import Annotated
from zoneinfo import ZoneInfo

from fastapi import APIRouter, Depends, HTTPException, Query, Response
from starlette.concurrency import run_in_threadpool

from axile.executor.algorithms.utils.clock import clock_now_ms
from axile.server._native import _core
from axile.server.api.inputs import json_body
from axile.server.api.routes.account_support import (
    _get_account_or_404,
    _get_account_snapshot_or_404,
)
from axile.server.core.db import analysis_store
from axile.server.order_submissions import submission_window
from axile.server.submission_monitor import (
    SubmissionMonitorUpdate,
    save_submission_monitor,
)

router = APIRouter()


@router.get("/{account_id}/orders/monitor", response_model=None)
async def submission_monitor(account_id: int) -> Response:
    """读取今日原生报撤监测；不发送任何柜台请求。"""
    account = await _get_account_or_404(account_id)
    if str(account.trade_channel) != "ctp":
        raise HTTPException(422, detail="当前仅支持 CTP 原生报撤监测")
    policy = _core.resolve_control_policy(account.account_control_preset, account.account_control_override)
    now = clock_now_ms()
    day = datetime.fromtimestamp(now / 1000, ZoneInfo(policy.timezone)).date().isoformat()
    start, end = submission_window(day, policy.timezone)
    content = await run_in_threadpool(
        _core.submission_monitor_json, analysis_store(), account_id, day, policy.timezone, start, end, now
    )
    return Response(content=content, media_type="application/json")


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


@router.get("/{account_id}/orders/submissions", response_model=None)
async def order_submissions(
    account_id: int,
    control_date: date,
    limit: int = Query(100, ge=1, le=500),
) -> Response:
    """读取已接入 CTP 入口的原生调用事实，不访问柜台、不以额度用量补算。"""
    account = await _get_account_or_404(account_id)
    if str(account.trade_channel) != "ctp":
        raise HTTPException(422, detail="当前仅支持已接入的 CTP 原生报单流水")
    policy = _core.resolve_control_policy(account.account_control_preset, account.account_control_override)
    day = control_date.isoformat()
    start, end = submission_window(day, policy.timezone)
    content = await run_in_threadpool(
        _core.order_submissions, analysis_store(), account_id, day, policy.timezone, start, end, limit
    )
    return Response(content=content, media_type="application/json")

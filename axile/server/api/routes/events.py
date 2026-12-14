"""管理 UI 的应用级业务实时订阅入口。"""

import json
from collections.abc import AsyncGenerator
from contextlib import aclosing
from typing import Annotated

from fastapi import APIRouter, HTTPException, Query, Request
from fastapi.responses import StreamingResponse

from axile.server.account_control.ipc import equity_samples
from axile.server.event_stream import stream_response

router = APIRouter(prefix="/events", tags=["events"])


@router.get("/stream", response_model=None)
async def events_stream(request: Request) -> StreamingResponse:
    """合并执行态与账户流控，各域分别发送全量、增量和错误。"""
    return stream_response(request)


@router.get("/browser-notifications", response_model=None)
async def browser_notifications(
    order: Annotated[list[int], Query()] = [],
    trade: Annotated[list[int], Query()] = [],
    execution: Annotated[list[int], Query()] = [],
) -> StreamingResponse:
    """订阅本浏览器所选账户的新委托、成交及执行结果。"""
    from axile.server.browser_feed import feed

    accounts = {k: set(v) for k, v in (("order", order), ("trade", trade), ("execution", execution)) if v}
    if not accounts or any(i <= 0 for ids in accounts.values() for i in ids):
        raise HTTPException(422, "请选择有效账户和通知类型")
    return StreamingResponse(
        feed.stream(accounts),
        media_type="text/event-stream",
        headers={"Cache-Control": "no-cache", "X-Accel-Buffering": "no"},
    )


@router.get("/equity-estimates", response_model=None)
async def estimated_equity(account_id: Annotated[list[int], Query()]) -> StreamingResponse:
    """按需推送已连接账户的内存估值，不建立交易连接或保存资产快照。"""
    ids = set(account_id)
    if not ids or min(ids) <= 0:
        raise HTTPException(422, "请选择有效账户")

    async def frames() -> AsyncGenerator[str, None]:
        async with aclosing(equity_samples(ids)) as samples:
            async for sample in samples:
                yield f"data: {json.dumps(sample, allow_nan=False)}\n\n"

    return StreamingResponse(
        frames(), media_type="text/event-stream", headers={"Cache-Control": "no-cache", "X-Accel-Buffering": "no"}
    )

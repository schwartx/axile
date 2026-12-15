"""管理 UI 的应用级业务实时订阅入口。"""

from typing import Annotated

from fastapi import APIRouter, HTTPException, Query, Request
from fastapi.responses import StreamingResponse
from pydantic import PositiveInt

from axile.server.event_stream import Topic, resubscribe, stream_response, subscribe_equity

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


@router.put("/stream/{stream_id}/equity", status_code=204)
async def select_equity(stream_id: str, version: PositiveInt, account_ids: set[PositiveInt]) -> None:
    """仅更新当前业务流的估值订阅。"""
    subscribe_equity(stream_id, version, account_ids)


@router.post("/stream/{stream_id}/resubscribe/{topic}", status_code=204)
async def resubscribe_topic(stream_id: str, topic: Topic) -> None:
    """重新获取指定域的完整快照，保持其他订阅连续。"""
    if not resubscribe(stream_id, topic):
        raise HTTPException(503, "事件流已关闭或队列已满")

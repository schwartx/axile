"""执行状态、详情、决策轨迹、事件与附件查询。"""

from __future__ import annotations

from typing import Any

from fastapi import APIRouter, HTTPException, Response

from axile.server.api.deps import HistoryPaginationDep
from axile.server.execution.receipts import get_execution_status
from axile.server.execution_trace import query as query_trace
from axile.server.native_store import native_operation

router = APIRouter()


@router.get("/executions/{execution_id}", response_model=None)
async def execution_status(execution_id: str) -> dict[str, Any]:
    """查询指定执行标识对应的任务状态."""
    payload = await get_execution_status(execution_id)
    if payload is None:
        raise HTTPException(404, detail="执行不存在")
    # 未落执行记录的受理凭据没有结果字段。
    return {
        "outcome": None,
        "outcome_reason": None,
        "outcome_symbols": [],
        **payload,
        "progress": None,
    }


@router.get("/executions/{execution_id}/detail", response_model=None)
async def execution_detail(execution_id: str, account_id: int) -> dict[str, object] | None:
    """按账户归属读取冻结事实，并临时计算执行详情。"""
    record = await native_operation(
        "execution_read", {"op": "detail", "execution_id": execution_id, "account_id": account_id}
    )
    if record is None:
        return None
    return record["view"]


@router.get("/executions/{execution_id}/trace", response_model=None)
def execution_trace(
    execution_id: str, pagination: HistoryPaginationDep, symbol: str | None = None, order_id: str | None = None
) -> dict[str, object]:
    """按执行、品种、订单读取决策语义及原始路径。"""
    return query_trace(execution_id, symbol=symbol, order_id=order_id, skip=pagination.skip, limit=pagination.limit)


@router.get("/executions/{execution_id}/events", response_model=None)
async def execution_events(
    execution_id: str,
    pagination: HistoryPaginationDep,
) -> Response:
    """查询指定执行标识对应的事件流."""
    content = await native_operation(
        "list_execution_events_json", {"execution_id": execution_id, "skip": pagination.skip, "limit": pagination.limit}
    )
    return Response(content=content, media_type="application/json")


@router.get("/executions/{execution_id}/artifacts", response_model=None)
async def execution_artifacts(
    execution_id: str,
    pagination: HistoryPaginationDep,
) -> Response:
    """查询指定执行标识对应的执行附件."""
    content = await native_operation(
        "list_execution_artifacts_json",
        {"execution_id": execution_id, "skip": pagination.skip, "limit": pagination.limit},
    )
    return Response(content=content, media_type="application/json")

"""账户活动、执行状态、详情、决策轨迹、事件与附件查询。"""

from __future__ import annotations

from typing import Annotated, Any

from fastapi import APIRouter, HTTPException, Query, Response
from starlette.concurrency import run_in_threadpool

from axile.server._native import _core
from axile.server.api.deps import HistoryPaginationDep
from axile.server.core.db import analysis_store
from axile.server.execution.receipts import get_execution_status
from axile.server.execution_trace import query as query_trace
from axile.server.native_store import native_operation

router = APIRouter()


@router.get("/{account_id}/activity/symbols", response_model=None)
async def account_activity_symbols(
    account_id: int,
    since: str,
    until: str,
    symbol: Annotated[str | None, Query()] = None,
) -> Response:
    """从原生读快照返回品种汇总及所选品种成交。"""
    try:
        content = await run_in_threadpool(
            _core.activity_symbols, analysis_store(), account_id, since, until, symbol or None
        )
        return Response(content=content, media_type="application/json")
    except _core.NativeError as error:
        if error.args[0] == "ACCOUNT_NOT_FOUND":
            raise HTTPException(404, detail="账户不存在") from error
        raise HTTPException(503, detail={"code": error.args[0], "message": error.args[1]}) from error


@router.get("/{account_id}/activity", response_model=None)
async def account_activity(
    account_id: int,
    skip: int = Query(0, ge=0, le=2**63 - 1),
    limit: int = Query(100, ge=1, le=500),
    since: Annotated[str | None, Query()] = None,
    until: Annotated[str | None, Query()] = None,
) -> Response:
    """从同一原生读快照返回执行与休市混排页。"""
    try:
        content = await run_in_threadpool(_core.journal, analysis_store(), account_id, skip, limit, since, until)
        return Response(content=content, media_type="application/json")
    except _core.NativeError as error:
        if error.args[0] == "ACCOUNT_NOT_FOUND":
            raise HTTPException(404, detail="账户不存在") from error
        raise HTTPException(503, detail={"code": error.args[0], "message": error.args[1]}) from error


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


@router.get("/execute_records/{account_id}", response_model=None)
async def list_execute_records(
    account_id: int,
    pagination: HistoryPaginationDep,
    execution_id: str | None = None,
    record_id: int | None = None,
) -> Response:
    """直接返回原生执行摘要页，不读取完整执行证据。"""
    try:
        content = await run_in_threadpool(
            _core.execution_records,
            analysis_store(),
            account_id,
            pagination.skip,
            pagination.limit,
            execution_id,
            record_id,
        )
        return Response(content=content, media_type="application/json")
    except _core.NativeError as error:
        if error.args[0] == "ACCOUNT_NOT_FOUND":
            raise HTTPException(404, detail="账户不存在") from error
        raise HTTPException(503, detail={"code": error.args[0], "message": error.args[1]}) from error


@router.get("/execute_records/{account_id}/{record_id}", response_model=None)
async def execute_record_detail(account_id: int, record_id: int) -> Response:
    """从同一原生读快照返回账户内执行的完整业务证据。"""
    try:
        content = await run_in_threadpool(_core.execution_record_detail, analysis_store(), account_id, record_id)
        return Response(content=content, media_type="application/json")
    except _core.NativeError as error:
        if error.args[0] == "ACCOUNT_NOT_FOUND":
            raise HTTPException(404, detail="账户不存在") from error
        if error.args[0] == "RECORD_NOT_FOUND":
            raise HTTPException(404, detail="执行记录不存在") from error
        raise HTTPException(503, detail={"code": error.args[0], "message": error.args[1]}) from error

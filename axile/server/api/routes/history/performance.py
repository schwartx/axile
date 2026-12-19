"""绩效图表、成本与执行归因查询。"""

from typing import Annotated

from fastapi import APIRouter, Depends, Path

from axile.common.serialization import to_payload
from axile.server.api.inputs import query_params
from axile.server.api.routes.account_analysis import AccountId, AnalysisQuery, DetailQuery, InputsQuery, _query
from axile.server.performance_details import CostQuery

router = APIRouter()


@router.get("/analysis/{account_id}/status", response_model=None)
async def get_status(account_id: AccountId):
    """只读取源版本、计算版本与任务状态。"""
    return await _query(account_id, "status")


@router.get("/analysis/{account_id}", response_model=None)
async def get_chart(account_id: AccountId, query: Annotated[AnalysisQuery, Depends(query_params(AnalysisQuery))]):
    """返回日级成果及按需读取的展示数据。"""
    return await _query(account_id, "chart", **to_payload(query, exclude_none=True))


@router.get("/analysis/{account_id}/costs", response_model=None)
async def get_costs(account_id: AccountId, query: Annotated[CostQuery, Depends(query_params(CostQuery))]):
    """按请求范围从规范事实计算成本和明细，不写派生副本。"""
    return await _query(account_id, "costs", **to_payload(query, exclude_none=True))


@router.get("/analysis/{account_id}/inputs", response_model=None)
async def get_inputs(account_id: AccountId, query: Annotated[InputsQuery, Depends(query_params(InputsQuery))]):
    """读取冻结事实供浏览器试算，不写入绩效或执行记录。"""
    return await _query(account_id, "inputs", **to_payload(query, exclude_none=True))


@router.get("/analysis/{account_id}/execution/{record_id}", response_model=None)
async def get_detail(
    account_id: AccountId,
    record_id: Annotated[int, Path(gt=0, le=2**63 - 1)],
    query: Annotated[DetailQuery, Depends(query_params(DetailQuery))],
):
    """选中执行后读取其事实和成本明细。"""
    return await _query(account_id, "detail", record_id=record_id, **to_payload(query, exclude_none=True))

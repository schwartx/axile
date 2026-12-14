"""后端增量分析；按事实修订号读取，不提供旧快照接口。"""

from dataclasses import dataclass, field
from typing import Annotated, Literal

from fastapi import APIRouter, Depends, HTTPException, Path
from msgspec import Meta

from axile.common.serialization import to_payload
from axile.server._native import _core
from axile.server.account_orders import query_repair_trades
from axile.server.api.inputs import json_body, query_params
from axile.server.api.routes.account_support import _get_account_snapshot_or_404
from axile.server.core.db import database_path
from axile.server.db.models.performance import RangeKey
from axile.server.native_store import native_operation
from axile.server.performance_analysis import enqueue
from axile.server.performance_details import CostQuery, CostSelection

router = APIRouter()
AccountId = Annotated[int, Path(gt=0, le=2**63 - 1)]


@dataclass(kw_only=True)
class AnalysisQuery:
    """请求必须绑定已观察到的事实修订号。"""

    version: Annotated[str, Meta(pattern="^[0-9]{1,19}$")]
    range: RangeKey = "all"

    __forbid_unknown__ = True


@dataclass(kw_only=True)
class DetailQuery(AnalysisQuery):
    """单次执行的有界明细读取。"""

    limit: Annotated[int, Meta(ge=1, le=500)] = field(default=200)
    offset: Annotated[int, Meta(ge=0, le=2**63 - 1)] = field(default=0)


@dataclass(kw_only=True)
class InputsQuery(AnalysisQuery, CostSelection):
    """成本输入只读取选区；费率试算保留完整窗口。"""

    cursor: Annotated[str, Meta(max_length=1024)] | None = field(default=None)
    kind: Literal["costs", "fees"] = "costs"

    def fee_window(self):
        """费率重放不能使用局部事实。"""
        if self.kind == "fees" and any(value is not None for value in (self.day, self.start, self.end, self.record_id)):
            raise ValueError("fee inputs require the complete window")
        return self

    def validate(self) -> None:
        """在输入入口检查本对象的业务约束。"""
        super().validate()
        self.fee_window()


async def _query(account_id: int, command: str, **query):
    try:
        return await native_operation(
            "analysis_save_quotes" if command == "save_quotes" else "analysis_query",
            {"account_id": account_id, "command": command, **query},
        )
    except _core.NativeError as error:
        code, message = error.args[:2]
        status = {
            "ACCOUNT_NOT_FOUND": 404,
            "EXECUTION_NOT_FOUND": 404,
            "ANALYSIS_VERSION_CHANGED": 409,
            "ANALYSIS_PENDING": 409,
            "INVALID_REQUEST": 422,
            "ANALYSIS_INPUT_LIMIT": 413,
        }.get(code, 503)
        raise HTTPException(status, detail={"code": code, "message": message}) from error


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


@router.post("/analysis/{account_id}/refresh", status_code=202, response_model=None)
async def refresh(account_id: AccountId):
    """请求重放，不影响交易执行。"""
    await _query(account_id, "status")
    await enqueue(database_path(), account_id, force=True)
    return {"status": "pending", "account_id": account_id}


@router.get("/analysis/{account_id}/repairs", response_model=None)
async def get_repairs(account_id: AccountId, query: Annotated[AnalysisQuery, Depends(query_params(AnalysisQuery))]):
    """按需读取可修正的历史行情、账户资产和手续费。"""
    return await _query(account_id, "repairs", **to_payload(query))


# 每个账户只保留最近一次查询，客户端只提交成交键，不能指定成交价或数量。
_previews: dict[int, tuple[str, dict[str, dict]]] = {}


@router.post("/analysis/{account_id}/trade-candidates", response_model=None)
async def trade_candidates(account_id: AccountId, body: Annotated[AnalysisQuery, Depends(json_body(AnalysisQuery))]):
    """核对本交易日尚未计入绩效的柜台成交。"""
    account = await _get_account_snapshot_or_404(account_id)
    if str(account.trade_channel) != "ctp":
        raise HTTPException(422, detail="仅 CTP 支持查询柜台成交")
    try:
        trades = await query_repair_trades(account)
    except (RuntimeError, TimeoutError, ConnectionError) as exc:
        raise HTTPException(502, detail="柜台成交查询失败，请检查账户连接及合约资料") from exc
    result = await _query(account_id, "trade_candidates", trades=trades, **to_payload(body))
    _previews[account_id] = body.version, {t["key"]: t for t in result["trades"]}
    return result


@dataclass(kw_only=True)
class ManualQuote:
    """一个观察时点的合约行情。"""

    time: str
    symbol: str
    price: Annotated[float, Meta(gt=0)] | None

    __forbid_unknown__ = True


@dataclass(kw_only=True)
class ManualAsset:
    """仅用于历史绩效，传入空值可撤销修正。"""

    time: str
    total_asset: float | None

    __forbid_unknown__ = True


@dataclass(kw_only=True)
class ManualFee:
    """一次执行中同一组成交的手续费合计。"""

    record_id: int
    fee_key: str
    amount: float | None

    __forbid_unknown__ = True


@dataclass(kw_only=True)
class ManualQuotes(AnalysisQuery):
    """绑定绩效版本的历史修正。"""

    quotes: list[ManualQuote] = field(default_factory=list)
    assets: list[ManualAsset] = field(default_factory=list)
    fees: list[ManualFee] = field(default_factory=list)
    trades: list[str] = field(default_factory=list)
    remove_trades: list[str] = field(default_factory=list)


@router.post("/analysis/{account_id}/quotes", status_code=202, response_model=None)
async def save_quotes(account_id: AccountId, body: Annotated[ManualQuotes, Depends(json_body(ManualQuotes))]):
    """保存或撤销历史修正，并在同一事务中请求重算。"""
    data = to_payload(body)
    if body.trades:
        version, preview = _previews.get(account_id, ("", {}))
        if version != body.version or not set(body.trades) <= preview.keys():
            raise HTTPException(409, detail="成交预览已变化，请重新查询柜台成交")
        data["trades"] = [preview[key] for key in body.trades]
    return await _query(account_id, "save_quotes", **data)

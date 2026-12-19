"""后端增量分析；按事实修订号读取，不提供旧快照接口。"""

from dataclasses import dataclass, field
from datetime import date, timedelta
from typing import Annotated, Literal, cast
from uuid import uuid4
from zoneinfo import ZoneInfo

from fastapi import APIRouter, Depends, HTTPException, Path, Response
from msgspec import Meta

from axile.channels import get_channel
from axile.channels.rebalance_signal import SIGNAL_CHANNEL
from axile.common.serialization import to_payload
from axile.executor.algorithms.utils.clock import clock_now
from axile.server._native import _core
from axile.server.account_orders import query_repair_trades
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.history_repair import AnalysisQuery, Corrections, ManualQuotes
from axile.server.account_runtime.supervisor import get_supervisor
from axile.server.account_runtime.transport import encode, rpc
from axile.server.api.inputs import json_body, query_params
from axile.server.api.routes.account_ctp_tools import local_statement_days, query_settlement_statement
from axile.server.api.routes.account_support import _get_account_snapshot_or_404
from axile.server.connection_state import connection_config_key
from axile.server.core.db import database_path
from axile.server.db.models.performance import RangeKey
from axile.server.income_statements import SHANGHAI, income_operation, preview_income
from axile.server.native_store import native_operation
from axile.server.performance_analysis import enqueue
from axile.server.performance_details import CostQuery, CostSelection
from axile.server.trading_calendar import CalendarDecisionStatus, evaluate_channel_calendar_day

router = APIRouter()
AccountId = Annotated[int, Path(gt=0, le=2**63 - 1)]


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
            "analysis_query",
            {"account_id": account_id, "command": command, **query},
        )
    except _core.NativeError as error:
        raise _analysis_error(error) from error


def _analysis_error(error):
    code, message = error.args[:2]
    status = {
        "ACCOUNT_NOT_FOUND": 404,
        "EXECUTION_NOT_FOUND": 404,
        "ANALYSIS_VERSION_CHANGED": 409,
        "ACCOUNT_CONFLICT": 409,
        "ACCOUNT_BUSY": 409,
        "ANALYSIS_PENDING": 409,
        "INVALID_REQUEST": 422,
        "ANALYSIS_INPUT_LIMIT": 413,
    }.get(code, 503)
    return HTTPException(status, detail={"code": code, "message": message})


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


def _settlement_days(start: date) -> list[str]:
    # 停止执行后仍可能有柜台成交，不能用最后一次执行截断结算单。
    today = clock_now(tz=ZoneInfo("Asia/Shanghai")).date()
    days = (today - timedelta(days=i) for i in range((today - start).days + 1))
    return [
        day.isoformat()
        for day in days
        if evaluate_channel_calendar_day("ctp", day).status == CalendarDecisionStatus.AVAILABLE_OPEN
    ]


@dataclass(kw_only=True)
class RepairQuery(AnalysisQuery):
    """默认完整读取，流水入口可延后加载历史明细。"""

    view: Literal["all", "initial", "rows"] = "all"


@router.get("/analysis/{account_id}/repairs", response_model=None)
async def get_repairs(account_id: AccountId, query: Annotated[RepairQuery, Depends(query_params(RepairQuery))]):
    """按需读取修复范围和历史明细。只读取明细时保留当前预览及勾选。"""
    window = dict(version=query.version, range=query.range)
    if query.view == "rows":
        details = await _query(account_id, "repairs", **window)
        return {"rows": details["rows"]}
    account = await _get_account_snapshot_or_404(account_id)
    try:
        plugin = get_channel(account.trade_channel)
    except KeyError:
        plugin = None
    income = plugin is not None and plugin.income_history_start is not None
    if query.view == "initial" and income:
        result: dict = {"rows": [], "trades": None, "deferred": True}
    else:
        result = await _query(account_id, "repairs", **window)
        result.pop("channel")
    start = result.pop("settlement_start", None)
    result["settlement_days"] = []
    if not plugin or (result["trades"] is None and not income):
        return result
    config_key = connection_config_key(account.trade_channel, account.account_config)
    currency = None
    if plugin.income_history_start:
        result["income_statement"] = True
        scope = await income_operation(account_id, config_key, "scope", **window)
        if not scope:
            return result
        now = clock_now(tz=SHANGHAI)
        first = max(date.fromisoformat(scope["first"]), plugin.income_history_start(now))
        last = min(date.fromisoformat(scope["last"]), now.date() - timedelta(days=1))
        remote = {(last - timedelta(days=i)).isoformat() for i in range((last - first).days + 1)}
        local = [row["day"] for row in scope["days"] if row["day"] <= last.isoformat()]
        result["local_days"] = local
        result["settlement_days"] = sorted(remote.union(local), reverse=True)
        result["remote_start"] = first.isoformat()
        currency = plugin.descriptor.currency
    else:
        result["settlement_days"] = _settlement_days(date.fromisoformat(start))
        result["local_days"], _ = await local_statement_days(account)
    preview = _SettlementPreview(query.version, query.range, set(result["settlement_days"]), config_key, currency)
    _statements[account_id] = preview
    # 新窗口使上次勾选失效，只读查询不拉起账户进程。
    await _stage(account, reset=True, preview_id=preview.id, **window, config_key=config_key, items=[])
    result["preview_id"] = preview.id
    return result


@dataclass
class _SettlementPreview:
    version: str
    range: RangeKey
    days: set[str]
    config_key: str
    income_currency: str | None
    id: str = field(default_factory=lambda: uuid4().hex)


_statements: dict[int, _SettlementPreview] = {}
_local: dict[int, Corrections] = {}


async def _stage(account, **data):
    if account.archived_at or account.trade_channel == SIGNAL_CHANNEL:
        _local.setdefault(account.id, Corrections()).stage(data)
        return
    if data.pop("reset", False):
        process = get_supervisor().current(account.id)
        if not process:
            return
    else:
        process = await get_supervisor().get(account.id)
    await rpc(process.stub.StageCorrections, pb.HistoryRequest(data_json=encode(data)))


def _preview(account_id: int, query: AnalysisQuery, preview_id: str) -> _SettlementPreview:
    preview = _statements.get(account_id)
    if not preview or (preview.id, preview.version, preview.range) != (preview_id, query.version, query.range):
        raise HTTPException(409, detail="结算单预览已变化，请重新打开修复弹窗")
    return preview


@dataclass(kw_only=True)
class StatementQuery(AnalysisQuery):
    """单个交易日的只读预览。"""

    day: str
    preview_id: str
    refresh: bool = False
    automatic: bool = False


@router.post("/analysis/{account_id}/settlement-preview", response_model=None)
async def settlement_preview(
    account_id: AccountId, response: Response, body: Annotated[StatementQuery, Depends(json_body(StatementQuery))]
):
    """从归档或柜台逐日读取，只有确认采用后才修改绩效。"""
    preview = _preview(account_id, body, body.preview_id)
    if body.day not in preview.days:
        raise HTTPException(422, detail="交易日不在当前绩效范围")
    if preview.income_currency:
        account = await _get_account_snapshot_or_404(account_id)
        if connection_config_key(account.trade_channel, account.account_config) != preview.config_key:
            raise HTTPException(409, detail="账户配置已变化，请重新核对")
        data = await preview_income(
            account,
            preview.config_key,
            preview.income_currency,
            day=body.day,
            version=body.version,
            range_key=body.range,
            refresh=body.refresh,
            automatic=body.automatic,
        )
        entries = data.pop("items")
        selected = []
        for item in entries:
            item["id"] = uuid4().hex
            if body.automatic and (item["entry_type"] == "flow" or item.get("undo")):
                continue
            if item["selectable"] or item.get("undo"):
                selected.append(item)
        _preview(account_id, body, body.preview_id)
        await _stage(account, **to_payload(body), config_key=preview.config_key, items=selected)
        return {**data, "items": [], "income": entries}
    result = await query_settlement_statement(account_id, response, date.fromisoformat(body.day))
    docs = cast(list[dict], result["documents"])
    if not docs:
        return {"found": False, "items": [], "conflicts": 0}
    if len(docs) != 1 or docs[0]["trading_day"] != body.day.replace("-", ""):
        raise HTTPException(422, detail="无法确定当日结算单")
    if "downloaded_at_us" not in docs[0]:
        raise HTTPException(422, detail="仅支持已归档的人民币结算单")
    data = await _query(
        account_id,
        "settlement_preview",
        downloaded_at_us=docs[0]["downloaded_at_us"],
        version=body.version,
        range=body.range,
        day=body.day,
        currency=docs[0]["currency"],
        content=docs[0]["content"],
    )
    for item in data["items"]:
        item["id"] = uuid4().hex
    account = await _get_account_snapshot_or_404(account_id)
    _preview(account_id, body, body.preview_id)
    await _stage(account, **to_payload(body), config_key=preview.config_key, items=data["items"])
    return {"found": True, **data}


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
    await _stage(account, version=body.version, trades=result["trades"])
    return result


@router.post("/analysis/{account_id}/quotes", status_code=202, response_model=None)
async def save_quotes(account_id: AccountId, body: Annotated[ManualQuotes, Depends(json_body(ManualQuotes))]):
    """无交易进程的归档与信号账户保留手动修正。"""
    account = await _get_account_snapshot_or_404(account_id)
    if not account.archived_at and account.trade_channel != SIGNAL_CHANNEL:
        raise HTTPException(409, detail="请通过账户进程保存历史修正")
    try:
        return await _local.get(account_id, Corrections()).apply(account_id, body)
    except _core.NativeError as error:
        raise _analysis_error(error) from error

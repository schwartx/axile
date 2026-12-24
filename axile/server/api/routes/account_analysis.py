"""后端增量分析；按事实修订号读取，不提供旧快照接口。"""

from dataclasses import dataclass, field
from datetime import date, timedelta
from typing import Annotated, Literal, cast
from uuid import UUID, uuid4
from zoneinfo import ZoneInfo

from fastapi import APIRouter, Depends, HTTPException, Path, Request, Response
from msgspec import Meta

from axile.channels import get_channel
from axile.common.serialization import to_payload
from axile.executor.algorithms.utils.clock import clock_now, clock_now_iso
from axile.server._native import _core
from axile.server.account_orders import query_repair_trades
from axile.server.api.inputs import json_body, query_params
from axile.server.api.routes.account_ctp_tools import local_statement_days, query_settlement_statement
from axile.server.api.routes.account_support import _get_account_snapshot_or_404, ensure_account_current
from axile.server.connection_state import connection_config_key
from axile.server.core.db import database_path
from axile.server.db.models.performance import FeeRate, RangeKey
from axile.server.history_repair import HistoryProgress, fetch_quotes, fetch_trades
from axile.server.income_statements import SHANGHAI, income_operation, preview_income
from axile.server.native_store import native_operation
from axile.server.performance_analysis import enqueue
from axile.server.performance_details import CostQuery, CostSelection
from axile.server.trading_calendar import CalendarDecisionStatus, evaluate_channel_calendar_day

router = APIRouter()
AccountId = Annotated[int, Path(gt=0, le=2**63 - 1)]


@dataclass(kw_only=True)
class AnalysisQuery:
    """请求必须绑定已观察到的事实修订号。"""

    version: Annotated[str, Meta(pattern="^[0-9]{1,19}$")]
    range: RangeKey = "all"

    __forbid_unknown__ = True


@dataclass(kw_only=True)
class ChartQuery(AnalysisQuery):
    """首屏只取已发布的曲线，明细按同一版本另读。"""

    curve_only: bool = False
    compact: bool = False


@dataclass(kw_only=True)
class FeePreviewQuery(AnalysisQuery):
    """临时费率只对这次只读回放生效。"""

    fee_rate: FeeRate
    symbol: Annotated[str, Meta(min_length=1, max_length=256)] | None = None
    target: bool = False


@dataclass(kw_only=True)
class DetailQuery(AnalysisQuery):
    """单次执行的有界明细读取。"""

    limit: Annotated[int, Meta(ge=1, le=500)] = field(default=200)
    offset: Annotated[int, Meta(ge=0, le=2**63 - 1)] = field(default=0)


@dataclass(kw_only=True)
class InputsQuery(AnalysisQuery, CostSelection):
    """成本输入只读取选区；旧版费率输入读取全部历史。"""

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
        payload = {"account_id": account_id, "command": command, **query}
        if command == "chart":
            # Avoid materializing the entire chart again as Python objects.
            return Response(
                content=await native_operation("analysis_query_json", payload), media_type="application/json"
            )
        return await native_operation("analysis_save_quotes" if command == "save_quotes" else "analysis_query", payload)
    except _core.NativeError as error:
        code, message = error.args[:2]
        status = {
            "ACCOUNT_NOT_FOUND": 404,
            "EXECUTION_NOT_FOUND": 404,
            "ANALYSIS_VERSION_CHANGED": 409,
            "ACCOUNT_CONFLICT": 409,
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
async def get_chart(account_id: AccountId, query: Annotated[ChartQuery, Depends(query_params(ChartQuery))]):
    """返回日级成果及按需读取的展示数据。"""
    return await _query(account_id, "chart", **to_payload(query, exclude_none=True))


@router.get("/analysis/{account_id}/fee-preview", response_model=None)
async def preview_fees(
    account_id: AccountId, query: Annotated[FeePreviewQuery, Depends(query_params(FeePreviewQuery))]
):
    """按临时费率回放全部历史，仅返回所选区间，不写入正式账本。"""
    return await _query(account_id, "fee_preview", **to_payload(query, exclude_none=True))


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
async def refresh(request: Request, account_id: AccountId, rebuild: bool = False):
    """默认追赶最新进度，显式重建才丢弃增量起点。"""
    await _query(account_id, "status")
    await enqueue(database_path(), account_id, force=rebuild)
    manager = getattr(request.app.state, "analysis_manager", None)
    if manager is not None:
        manager.wake.set()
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
        result = {"rows": [], "trades": None, "deferred": True}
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
    result["preview_id"] = preview.id
    return result


@dataclass(kw_only=True)
class HistoryRepair(AnalysisQuery):
    """自动修复仅允许选择范围，价格、数量和成交号来自服务端。"""

    kind: Literal["quotes", "trades"]
    record_ids: list[int] | None = None
    symbol: str | None = None


_repairs: dict[tuple[int, UUID], HistoryProgress] = {}


@router.get("/analysis/{account_id}/repair-history/{progress_id}", response_model=None)
async def repair_progress(account_id: AccountId, progress_id: UUID) -> HistoryProgress | None:
    """只在原请求执行期间提供当前批次进度。"""
    return _repairs.get((account_id, progress_id))


@router.post("/analysis/{account_id}/repair-history", response_model=None)
async def repair_history(
    account_id: AccountId,
    body: Annotated[HistoryRepair, Depends(json_body(HistoryRepair))],
    progress_id: UUID | None = None,
):
    """只填缺口，在同一个版本上提交，交由后台一次重算。"""
    progress = HistoryProgress()
    if progress_id is None:
        return await _repair_history(account_id, body, progress)
    key = (account_id, progress_id)
    if key in _repairs:
        raise HTTPException(409, detail="修复正在进行")
    _repairs[key] = progress
    try:
        return await _repair_history(account_id, body, progress)
    finally:
        del _repairs[key]


async def _repair_history(account_id: int, body: HistoryRepair, progress: HistoryProgress):
    account = await _get_account_snapshot_or_404(account_id)
    ensure_account_current(account)
    config_key = connection_config_key(account.trade_channel, account.account_config)
    window = dict(version=body.version, range=body.range)
    quotes = body.kind == "quotes"
    gaps = await _query(account_id, "quote_gaps" if quotes else "order_gaps", **window)
    ids = set(body.record_ids) if body.record_ids is not None else None
    scoped = [
        row
        for row in gaps
        if (ids is None or row["record_id"] in ids) and (not body.symbol or row["symbol"] == body.symbol)
    ]
    fetch = fetch_quotes if quotes else fetch_trades
    rows = await fetch(account, scoped, progress)
    if rows:
        await _query(account_id, "save_quotes", **window, config_key=config_key, automatic=True, **{body.kind: rows})
    covered = len(rows) if quotes else len({(row["symbol"], row["order_sys_id"]) for row in rows})
    return {"applied": len(rows), "remaining": len(scoped) - covered}


@dataclass
class _SettlementPreview:
    version: str
    range: RangeKey
    days: set[str]
    config_key: str
    income_currency: str | None
    id: str = field(default_factory=lambda: uuid4().hex)
    items: dict[str, dict] = field(default_factory=dict)


_statements: dict[int, _SettlementPreview] = {}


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
        for item in entries:
            item["id"] = uuid4().hex
            if body.automatic and (item["entry_type"] == "flow" or item.get("undo")):
                continue
            if item["selectable"] or item.get("undo"):
                preview.items[item["id"]] = item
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
        preview.items[item["id"]] = item
    return {"found": True, **data}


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
    preview_id: str = ""
    settlements: list[str] = field(default_factory=list)


@router.post("/analysis/{account_id}/quotes", status_code=202, response_model=None)
async def save_quotes(account_id: AccountId, body: Annotated[ManualQuotes, Depends(json_body(ManualQuotes))]):
    """保存或撤销历史修正，并在同一事务中请求重算。"""
    data = to_payload(body)
    if body.trades:
        version, preview = _previews.get(account_id, ("", {}))
        if version != body.version or not set(body.trades) <= preview.keys():
            raise HTTPException(409, detail="成交预览已变化，请重新查询柜台成交")
        data["trades"] = [preview[key] for key in body.trades]
    if body.settlements:
        statement = _preview(account_id, body, body.preview_id)
        if not set(body.settlements) <= statement.items.keys():
            raise HTTPException(409, detail="结算单预览已失效")
        items = [statement.items[key] for key in body.settlements]
        keys = {item["key"] for item in items}
        if len(keys) != len(items) or keys.intersection(body.trades + body.remove_trades):
            raise HTTPException(422, detail="同一成交不能重复修复或同时撤销")
        data["settlements"] = items
        data["config_key"] = statement.config_key
        data["now"] = clock_now_iso()
    return await _query(account_id, "save_quotes", **data)

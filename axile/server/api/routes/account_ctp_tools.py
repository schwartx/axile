"""CTP 账户柜台查询与本地结算单管理。"""

import asyncio
import json
from dataclasses import dataclass
from datetime import date, timedelta
from typing import Annotated
from zoneinfo import ZoneInfo

from fastapi import APIRouter, Depends, HTTPException, Query, Response

from axile.common.serialization import to_payload
from axile.executor.algorithms.utils.clock import clock_now
from axile.server._native import _core
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import existing
from axile.server.account_runtime.transport import AccountRPCError, rpc
from axile.server.api.inputs import json_body
from axile.server.api.routes.account_support import _get_account_snapshot_or_404, ensure_account_current
from axile.server.ctp_statements import statement_operation
from axile.server.db.models.account import AccountContext
from axile.server.error_details import exception_details
from axile.server.execution.resident_connection import AccountConnectionUnavailable
from axile.server.execution.runtime_locks import clear_account_asset_refresh, try_register_account_asset_refresh
from axile.server.trading_calendar import CalendarDecisionStatus, evaluate_channel_calendar_day

router = APIRouter()
FuturesSymbol = Annotated[str, Query(max_length=32, pattern=r"^[A-Za-z]+[0-9]{3,4}$")]


@router.get("/{account_id}/margin-rates", response_model=None)
async def query_margin_rates(account_id: int, symbol: FuturesSymbol, response: Response) -> dict[str, object]:
    """查询单个期货合约的投机保证金参数。"""
    return await _query_ctp_account(
        await _ctp_account(account_id, "保证金率"),
        response,
        lambda stub: rpc(stub.GetMarginRates, pb.Symbol(symbol=symbol)),
        "保证金率",
    )


@router.get("/{account_id}/commission-rates", response_model=None)
async def query_commission_rates(account_id: int, symbol: FuturesSymbol, response: Response) -> dict[str, object]:
    """查询单个期货合约的开仓、平仓及平今费率。"""
    return await _query_ctp_account(
        await _ctp_account(account_id, "手续费率"),
        response,
        lambda stub: rpc(stub.GetCommissionRates, pb.Symbol(symbol=symbol)),
        "手续费率",
    )


@router.get("/ctp/previous-trading-day", response_model=None)
async def previous_trading_day(before: date) -> date | None:
    """返回指定日期之前最近的 CTP 交易日，日历不可用时留空。"""
    while before > date.min:
        before -= timedelta(days=1)
        status = evaluate_channel_calendar_day("ctp", before).status
        if status == CalendarDecisionStatus.AVAILABLE_OPEN:
            return before
        if status != CalendarDecisionStatus.AVAILABLE_CLOSED:
            break
    return None


async def _ctp_account(account_id: int, label: str) -> AccountContext:
    account = await _get_account_snapshot_or_404(account_id)
    ensure_account_current(account)
    if str(account.trade_channel) != "ctp":
        raise HTTPException(422, detail=f"{label}查询仅支持 CTP 账户")
    return account


async def _archive(account: AccountContext, op: str, **fields) -> dict:
    try:
        return await statement_operation(account, op, **fields)
    except _core.NativeError as error:
        code, message = error.args[:2]
        raise HTTPException({"INVALID_REQUEST": 422, "ACCOUNT_CONFLICT": 409}.get(code, 503), detail=message) from error


async def local_statement_days(account: AccountContext) -> tuple[list[str], set[str]]:
    """未配置柜台身份时仍允许使用其他历史修复功能。"""
    if not account.account_config.get("broker_id") or not account.account_config.get("investor_id"):
        return [], set()
    result = await _archive(account, "days")
    local = [date.fromisoformat(day).isoformat() for day in result["days"]]
    return local, {date.fromisoformat(day).isoformat() for day in result["empty"]}


@router.get("/{account_id}/settlement-days", response_model=None)
async def settlement_days(account_id: int, response: Response, start: date | None = None, end: date | None = None):
    """只读本地日期索引，按交易日历列出区间内还需下载的日期。"""
    response.headers["Cache-Control"] = "no-store"
    account = await _ctp_account(account_id, "结算单")
    local, empty = await local_statement_days(account)
    missing = []
    if start and end:
        if not 0 <= (end - start).days <= 3660:
            raise HTTPException(422, detail="请选择不超过十年的有效日期区间")
        saved = set(local) | empty
        for offset in range((end - start).days + 1):
            day = end - timedelta(days=offset)
            if day.isoformat() in saved:
                continue
            status = evaluate_channel_calendar_day("ctp", day).status
            if status == CalendarDecisionStatus.UNAVAILABLE:
                raise HTTPException(422, detail=f"{day} 缺少交易日历，请缩小日期范围")
            if status == CalendarDecisionStatus.AVAILABLE_OPEN:
                missing.append(day.isoformat())
    return {"local": local, "missing": missing}


@router.delete("/{account_id}/settlement-statement", response_model=None)
async def remove_statement(account_id: int, trading_day: date, downloaded_at_us: int):
    """仅清除本地原文，不撤销已计入的流水或绩效修正。"""
    return await _archive(
        await _ctp_account(account_id, "结算单"),
        "remove",
        day=trading_day.strftime("%Y%m%d"),
        downloaded_at_us=downloaded_at_us,
    )


@router.get("/{account_id}/settlement-flow", response_model=None)
async def statement_flow(account_id: int, trading_day: date, response: Response):
    """核对已下载结算单与当日流水。"""
    response.headers["Cache-Control"] = "no-store"
    return await _archive(await _ctp_account(account_id, "结算单"), "review", day=trading_day.strftime("%Y%m%d"))


@dataclass(kw_only=True)
class StatementSelection:
    """只接收日期和原件版本，金额由服务端重新读取。"""

    day: str
    downloaded_at_us: int
    __forbid_unknown__ = True


@dataclass(kw_only=True)
class StatementSelectionBatch:
    """本次确认采用的日期。"""

    items: list[StatementSelection]
    __forbid_unknown__ = True


@router.post("/{account_id}/settlement-flow", response_model=None)
async def apply_statement_flows(
    account_id: int, body: Annotated[StatementSelectionBatch, Depends(json_body(StatementSelectionBatch))]
):
    """确认选择后写入净出入金并请求重算。"""
    return await _archive(await _ctp_account(account_id, "结算单"), "apply", **to_payload(body))


@router.get("/{account_id}/settlement-statement", response_model=None)
async def query_settlement_statement(
    account_id: int, response: Response, trading_day: date | None = None, refresh: bool = False
) -> dict[str, object]:
    """读取指定交易日或最近一次柜台结算单。"""
    day = trading_day.isoformat().replace("-", "") if trading_day is not None else ""
    account = await _ctp_account(account_id, "结算单")
    response.headers["Cache-Control"] = "no-store"
    if day and not refresh:
        cached = await _archive(account, "read", day=day)
        if cached["documents"]:
            return cached
    status = None
    if trading_day and trading_day < clock_now(tz=ZoneInfo("Asia/Shanghai")).date():
        status = evaluate_channel_calendar_day("ctp", trading_day).status
        if status == CalendarDecisionStatus.AVAILABLE_CLOSED and not refresh:
            return {"documents": []}
    result = await _query_ctp_account(
        account, response, lambda stub: rpc(stub.GetSettlementInfo, pb.StatementDate(day=day)), "结算单"
    )
    if status == CalendarDecisionStatus.AVAILABLE_OPEN and not result["documents"]:
        await _archive(account, "empty", day=day)
    return result


async def _query_ctp_account(account: AccountContext, response: Response, query, label: str) -> dict[str, object]:
    account_id = account.id
    assert account_id is not None
    if not await try_register_account_asset_refresh(account_id):
        raise HTTPException(409, detail="账户正在执行或查询，请稍后重试")

    async def read():
        result = await query(existing(account).stub)
        return json.loads(result.statement_json if isinstance(result, pb.Settlement) else result.rates_json)

    task = asyncio.create_task(read())

    def release(done: asyncio.Task[dict[str, object]]) -> None:
        clear_account_asset_refresh(account_id)
        if not done.cancelled():
            done.exception()

    task.add_done_callback(release)
    response.headers["Cache-Control"] = "no-store"
    try:
        return await asyncio.shield(task)
    except _core.NativeError as exc:
        raise HTTPException(409 if exc.args[0] == "ACCOUNT_CONFLICT" else 503, detail=exc.args[1]) from exc
    except AccountConnectionUnavailable as exc:
        headers = {"Retry-After": str(exc.retry_after)} if exc.retry_after else None
        raise HTTPException(503, detail=exc.execution_error, headers=headers) from exc
    except TimeoutError as exc:
        raise HTTPException(504, detail=f"{label}查询超时，请稍后重试") from exc
    except AccountRPCError as exc:
        raise HTTPException(502, detail=exception_details(exc, f"{label}查询失败")) from exc

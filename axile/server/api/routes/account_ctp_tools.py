"""CTP 账户柜台查询与本地结算单管理。"""

import asyncio
import json
from dataclasses import dataclass
from datetime import date
from typing import Annotated
from zoneinfo import ZoneInfo

from fastapi import APIRouter, Depends, HTTPException, Response

from axile.common.serialization import to_payload
from axile.executor.algorithms.utils.clock import clock_now
from axile.server._native import _core
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import existing
from axile.server.account_runtime.transport import AccountRPCError, rpc
from axile.server.api.inputs import json_body
from axile.server.api.routes.account_support import _get_account_snapshot_or_404, ensure_account_current
from axile.server.connection_state import AccountConnectionUnavailable
from axile.server.ctp_statements import statement_operation
from axile.server.db.models.account import AccountContext
from axile.server.error_details import exception_details
from axile.server.execution.runtime_locks import clear_account_asset_refresh, try_register_account_asset_refresh
from axile.server.trading_calendar import CalendarDecisionStatus, evaluate_channel_calendar_day

router = APIRouter()


async def _ctp_account(account_id: int) -> AccountContext:
    account = await _get_account_snapshot_or_404(account_id)
    ensure_account_current(account)
    if str(account.trade_channel) != "ctp":
        raise HTTPException(422, detail="结算单查询仅支持 CTP 账户")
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


@router.delete("/{account_id}/settlement-statement", response_model=None)
async def remove_statement(account_id: int, trading_day: date, downloaded_at_us: int):
    """仅清除本地原文，不撤销已计入的流水或绩效修正。"""
    return await _archive(
        await _ctp_account(account_id),
        "remove",
        day=trading_day.strftime("%Y%m%d"),
        downloaded_at_us=downloaded_at_us,
    )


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
    return await _archive(await _ctp_account(account_id), "apply", **to_payload(body))


@router.get("/{account_id}/settlement-statement", response_model=None)
async def query_settlement_statement(
    account_id: int, response: Response, trading_day: date | None = None, refresh: bool = False
) -> dict[str, object]:
    """读取指定交易日或最近一次柜台结算单。"""
    day = trading_day.isoformat().replace("-", "") if trading_day is not None else ""
    account = await _ctp_account(account_id)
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
    result = await _fetch_statement(account, day)
    if status == CalendarDecisionStatus.AVAILABLE_OPEN and not result["documents"]:
        await _archive(account, "empty", day=day)
    return result


async def _fetch_statement(account: AccountContext, day: str) -> dict[str, object]:
    account_id = account.id
    assert account_id is not None
    if not await try_register_account_asset_refresh(account_id):
        raise HTTPException(409, detail="账户正在执行或查询，请稍后重试")

    async def read():
        result = await rpc(existing(account).stub.GetSettlementInfo, pb.StatementDate(day=day))
        return json.loads(result.statement_json)

    task = asyncio.create_task(read())

    def release(done: asyncio.Task[dict[str, object]]) -> None:
        clear_account_asset_refresh(account_id)
        if not done.cancelled():
            done.exception()

    task.add_done_callback(release)
    try:
        return await asyncio.shield(task)
    except _core.NativeError as exc:
        raise HTTPException(409 if exc.args[0] == "ACCOUNT_CONFLICT" else 503, detail=exc.args[1]) from exc
    except AccountConnectionUnavailable as exc:
        headers = {"Retry-After": str(exc.retry_after)} if exc.retry_after else None
        raise HTTPException(503, detail=exc.execution_error, headers=headers) from exc
    except TimeoutError as exc:
        raise HTTPException(504, detail="结算单查询超时，请稍后重试") from exc
    except AccountRPCError as exc:
        raise HTTPException(502, detail=exception_details(exc, "结算单查询失败")) from exc

"""交易日历与本地结算单索引及流水查询。"""

from datetime import date, timedelta

from fastapi import APIRouter, HTTPException, Response

from axile.server.api.routes.account_ctp_tools import _archive, _ctp_account, local_statement_days
from axile.server.trading_calendar import CalendarDecisionStatus, evaluate_channel_calendar_day

router = APIRouter()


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


@router.get("/{account_id}/settlement-days", response_model=None)
async def settlement_days(account_id: int, response: Response, start: date | None = None, end: date | None = None):
    """只读本地日期索引，按交易日历列出区间内还需下载的日期。"""
    response.headers["Cache-Control"] = "no-store"
    account = await _ctp_account(account_id)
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


@router.get("/{account_id}/settlement-flow", response_model=None)
async def statement_flow(account_id: int, trading_day: date, response: Response):
    """核对已下载结算单与当日流水。"""
    response.headers["Cache-Control"] = "no-store"
    return await _archive(await _ctp_account(account_id), "review", day=trading_day.strftime("%Y%m%d"))

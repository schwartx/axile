"""调仓信号配置与记录。"""

from datetime import timedelta
from typing import Annotated, Any, Literal

from fastapi import APIRouter, HTTPException, Query

from axile.channels.rebalance_signal import (
    SIGNAL_CHANNEL,
    SignalAccountConfig,
)
from axile.common.default_account_notification import signal_order_amount
from axile.common.serialization import parse_input, to_payload
from axile.executor.algorithms.utils.clock import clock_now
from axile.server.api.routes.account_support import _get_account_or_404
from axile.server.native_store import native_operation

router = APIRouter()


@router.get("/{account_id}/signal-config", response_model=None)
async def signal_config(account_id: int) -> dict[str, Any]:
    """读取调仓信号编辑页需要的函数和手动快照配置。"""
    account = await _get_account_or_404(account_id)
    if account.trade_channel != SIGNAL_CHANNEL:
        raise HTTPException(404, detail="该账户不是调仓信号账户")
    config = parse_input(SignalAccountConfig, account.account_config)
    return {"account_config": to_payload(config, mode="json", exclude={"channel_type"})}


@router.get("/{account_id}/signal/records", response_model=None)
async def list_signal_records(
    account_id: int,
    limit: Annotated[int, Query(ge=1, le=100)] = 30,
    before: Annotated[int | None, Query(ge=1, le=2**63 - 1)] = None,
    days: Annotated[int | None, Query(ge=1, le=365)] = None,
    status: Literal["SUCCEEDED", "FAILED"] | None = None,
    symbol: Annotated[str | None, Query(max_length=80)] = None,
    trigger_source: Literal["manual", "scheduler"] | None = None,
    include_daily_pnl: bool = True,
) -> dict[str, Any]:
    """分页读取账户已保存的调仓信号。"""
    account = await _get_account_or_404(account_id)
    if account.trade_channel != SIGNAL_CHANNEL:
        raise HTTPException(404, detail="该账户不是调仓信号账户")
    since = (clock_now() - timedelta(days=days)).isoformat() if days is not None else None
    page = await native_operation(
        "signal_records",
        {
            "account_id": account_id,
            "limit": limit,
            "before": before,
            "since": since,
            "status": status,
            "symbol": (symbol or "").strip() or None,
            "trigger_source": trigger_source,
            "include_daily_pnl": include_daily_pnl,
        },
    )
    for record in page["items"]:
        adjustment = record["adjustment"] or {}
        if adjustment.get("kind") != "order" or adjustment.get("status") != "compared":
            continue
        prices = record["settlement_prices"] or {}
        record["order_amounts"] = {
            symbol: float(signal_order_amount(change["delta"], prices[symbol]))
            for symbol, change in adjustment["changes"].items()
            if change["delta"] and symbol in prices
        }
    return page

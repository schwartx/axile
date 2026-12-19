"""账户列表、概览、详情与运行状态。"""

from __future__ import annotations

from datetime import datetime, time, timedelta
from typing import Any, cast

from fastapi import APIRouter, Response

from axile.channels import get_channel
from axile.channels.gm_sessions import GMSessionSettings
from axile.channels.rebalance_signal import SIGNAL_CHANNEL
from axile.channels.rebalance_signal import schedule_channel as market_channel
from axile.common.market_calendar import CalendarDecisionStatus, evaluate_channel_calendar_moment, schedule_windows
from axile.common.serialization import from_payload
from axile.common.trade_channel import TradeChannel
from axile.executor.algorithms.utils.clock import clock_now
from axile.server.api.routes.account_support import _account_operation, _account_read_request
from axile.server.connection_runtime import public_session_views
from axile.server.cron import SCHEDULER_TIMEZONE, combine_cron_triggers, effective_triggers
from axile.server.db.models import Account
from axile.server.execution import receipts
from axile.server.integrity import plan_executable_target
from axile.server.performance import close_before, local_time
from axile.server.target_sizing import canonical_target_symbols

router = APIRouter()


def _trigger(account):
    if (
        not account.is_started
        or account.archived_at
        or not account.portfolio_id
    ):
        return None
    triggers = effective_triggers(
        account.cron_expr, market_channel(account), GMSessionSettings.from_channel_options(account.channel_options)
    )
    return combine_cron_triggers(triggers) if triggers else None


def _next_run_times(trigger, current, *, limit: int = 3) -> list[str]:
    result: list[str] = []
    while current is not None and len(result) < limit:
        encoded = current.isoformat()
        if not result or result[-1] != encoded:
            result.append(encoded)
        current = trigger.get_next_fire_time(current, current)
    return result


def _next_execution_times(
    trigger, current, channel: TradeChannel | str, *, gm_sessions: GMSessionSettings | None = None, limit: int = 3
) -> list[str]:
    """按轻量交易日历过滤未来真正会执行的触发时间。"""
    if current is None:
        return []

    result: list[str] = []
    first_day = current.astimezone(SCHEDULER_TIMEZONE).date()
    last_day = first_day + timedelta(days=400)
    while current is not None and len(result) < limit:
        local_time = current.astimezone(SCHEDULER_TIMEZONE)
        calendar_day = local_time.date()
        if calendar_day > last_day:
            break
        decision = evaluate_channel_calendar_moment(channel, local_time, windows=schedule_windows(channel, gm_sessions))
        if decision.status not in {CalendarDecisionStatus.AVAILABLE_CLOSED, CalendarDecisionStatus.UNAVAILABLE}:
            result.append(current.isoformat())
            current = trigger.get_next_fire_time(current, current)
            continue
        if decision.reason_code == "CALENDAR.SESSION_CLOSED":
            current = trigger.get_next_fire_time(current, current)
            continue
        next_day = datetime.combine(calendar_day + timedelta(days=1), time.min, tzinfo=SCHEDULER_TIMEZONE)
        current = trigger.get_next_fire_time(current, next_day)
    return result


@router.get("/", response_model=None)
async def list_accounts(archived: bool = False, include_archived: bool = False) -> Response:
    """默认获取当前账户，可筛选已归档账户或读取全部。"""
    return Response(
        content=await _account_operation(
            "account_list_json", {**_account_read_request(), "archived": archived, "include_archived": include_archived}
        ),
        media_type="application/json",
    )


def _safe_total_asset(assets: dict[str, Any]) -> float:
    """读取持仓计算需要的实时总权益。"""
    try:
        return float(assets.get("total_asset") or 0.0)
    except (TypeError, ValueError):
        return 0.0


@router.get("/dashboard", response_model=None)
async def account_dashboard(archived: bool = False, include_archived: bool = False) -> dict[str, Any]:
    """
    仪表盘聚合: 一次性返回每个账户的舰队卡所需数据.

    Returns
    -------
    dict[str, Any]
        每个账户一项的聚合列表。

    Notes
    -----
    当前金额、持仓与偏离来自有效资产观测；日收益与曲线来自已发布历史绩效。
    ``previous_close`` 保留原始前收。 ``live_daily_pnl`` 提供观测日扣除净入金后的盈亏和加权本金，
    两者之比为 ``live_daily_return``。
    执行记录、资产、目标与绩效均批量读取，避免逐账户查询。
    """
    running_by_account = {row.account_id: row for row in await receipts.open_receipts()}
    context = await _account_operation(
        "account_dashboard_context",
        {"live_sessions": public_session_views(), "archived": archived, "include_archived": include_archived},
        canonical_target_symbols,
    )
    inputs = context["inputs"]
    items: list[dict[str, Any]] = []
    for account in context["accounts"]:
        account_id = cast("int", account["id"])
        persisted = inputs[str(account_id)]
        latest_snapshot = persisted["observation"]
        latest = persisted["latest"]
        assets = latest_snapshot["assets"] if latest_snapshot is not None else {}
        raw_positions = assets.get("positions")
        positions: list[Any] = raw_positions if isinstance(raw_positions, list) else []
        holdings_count = len(positions) if isinstance(raw_positions, list) else None
        valuation_complete = isinstance(raw_positions, list) and all(
            isinstance(pos, dict) and isinstance(pos.get("market_value"), (int, float)) for pos in positions
        )
        position_weights = (
            sorted((abs(float(pos["market_value"])) for pos in positions), reverse=True)[:12]
            if valuation_complete
            else []
        )
        plugin = get_channel(str(account["trade_channel"]))
        currency = plugin.descriptor.currency
        is_signal = account["trade_channel"] == SIGNAL_CHANNEL
        if is_signal:
            currency = assets.get("currency") or (account["account_config"].get("manual_assets") or {}).get(
                "currency", ""
            )
            if not assets.get("positions_known"):
                holdings_count = None

        trigger = _trigger(from_payload(Account, account))
        next_run = trigger.get_next_fire_time(None, clock_now(tz=SCHEDULER_TIMEZONE)) if trigger else None

        current = running_by_account.get(account_id)
        running_execution_id = current.execution_id if current else None
        running_kind = current.kind.value if current else None
        running_status = current.status.value.lower() if current else None

        last_output_status = None if latest is None else latest["display_status"]
        performance = persisted["performance"]
        previous_close = (
            close_before(performance["points"], local_time(latest_snapshot["created_at"]).date().isoformat())
            if latest_snapshot is not None
            else None
        )
        target = persisted["target"]
        target_mode = target["target_mode"]
        total_asset = _safe_total_asset(assets)
        off_symbol_count = None
        if (
            latest_snapshot is not None
            and isinstance(raw_positions, list)
            and (holdings_count is not None if is_signal else valuation_complete or target_mode == "quantity")
            and target["quantities"] is not None
        ):
            off_symbol_count = plan_executable_target(
                positions,
                target["weights"],
                target["quantities"],
                total_asset,
                target_mode=target_mode,
                canonicalize_symbol=plugin.canonicalize_symbol,
                closed_symbols=target.get("portfolio_closed_symbols", ()),
            ).off_symbol_count

        signal_reconciliation_pending = None
        if is_signal and off_symbol_count is None:
            signal_reconciliation_pending = (
                "target" if holdings_count is not None and target["quantities"] is None else "positions"
            )

        items.append(
            {
                "account_id": account_id,
                "archived_at": account.get("archived_at"),
                "connection": account["connection"],
                "name": account["name"],
                "remark": account["remark"],
                "market": account["market"],
                "trade_channel": account["trade_channel"],
                "long_leverage": account["long_leverage"],
                "short_leverage": account["short_leverage"],
                "is_started": account["is_started"],
                "portfolio_id": persisted["portfolio_id"],
                "is_scheduled": trigger is not None,
                "next_run_time": next_run.isoformat() if next_run is not None else None,
                "total_asset": total_asset,
                "available_cash": assets.get("available_cash"),
                "currency": str(currency),
                "holdings_count": holdings_count,
                "positions": (
                    [
                        {
                            field: pos[field]
                            for field in ("symbol", "direction", "volume", "market_value")
                            if field in pos
                        }
                        for pos in positions
                        if isinstance(pos, dict)
                    ]
                    if holdings_count is not None
                    else None
                ),
                "position_weights": position_weights,
                "performance": performance,
                "asset_observed_at": latest_snapshot["created_at"] if latest_snapshot is not None else None,
                "previous_close": previous_close,
                "live_daily_return": persisted.get("live_daily_return"),
                "live_daily_pnl": persisted.get("live_daily_pnl"),
                "signal_daily_pnl": persisted.get("signal_daily_pnl"),
                "last_is_success": latest["is_success"] if latest is not None else None,
                "last_exec_at": latest["created_at"] if latest is not None else None,
                "last_output_status": last_output_status,
                "off_symbol_count": off_symbol_count,
                "signal_reconciliation_pending": signal_reconciliation_pending,
                "running_execution_id": running_execution_id,
                "running_kind": running_kind,
                "running_phase": None,
                "running_status": running_status,
            }
        )

    return {"data": items}


@router.get(
    "/{account_id}",
    response_model=None,
)
async def account_info(account_id: int) -> Response:
    """获取账户详情."""
    return Response(
        content=await _account_operation("account_info_json", _account_read_request() | {"account_id": account_id}),
        media_type="application/json",
    )


@router.get(
    "/{account_id}/next_run_time",
    response_model=None,
)
async def account_next_run_time(
    account_id: int,
) -> dict[str, Any]:
    """
    获取账户未来三次调度执行时间.

    Parameters
    ----------
    account_id : int
        账户 ID。

    Returns
    -------
    dict[str, Any]
        账户的调度状态与未来触发时间。

    Raises
    ------
    HTTPException
        账户不存在时抛出 404。

    """
    context = await _account_operation("account_next_run_context", {"account_id": account_id})
    account = from_payload(Account, context["account"])
    trigger = _trigger(account)
    first = trigger.get_next_fire_time(None, clock_now(tz=SCHEDULER_TIMEZONE)) if trigger else None
    next_run_times = _next_run_times(trigger, first)
    schedule_channel = market_channel(account)
    next_execution_times = (
        _next_execution_times(
            trigger,
            first,
            schedule_channel,
            gm_sessions=GMSessionSettings.from_channel_options(account.channel_options),
        )
        if trigger is not None
        else []
    )
    if account.supplement and trigger is not None:
        from axile.server.api.routes.history.schedule import SchedulePreviewRequest, schedule_preview

        preview = await schedule_preview(
            SchedulePreviewRequest(
                trade_channel=cast("TradeChannel", schedule_channel),
                cron_expr=account.cron_expr,
                supplement=account.supplement,
                channel_options=account.channel_options,
                limit=30,
            )
        )
        now = clock_now(tz=SCHEDULER_TIMEZONE)
        times = {
            item["scheduled_at"]
            for item in preview["items"]
            if item["action"] == "execute" and (item["base_scheduled_at"] is None or item["base_scheduled_at"] >= now)
        }
        times.update(
            datetime.fromisoformat(scheduled_at)
            for scheduled_at in context["pending_scheduled_at"]
            if datetime.fromisoformat(scheduled_at) > now
        )
        next_execution_times = [value.isoformat() for value in sorted(times)[:3]]
    return {
        "account_id": account_id,
        "is_scheduled": trigger is not None,
        "next_run_time": next_run_times[0] if next_run_times else None,
        "next_run_times": next_run_times,
        "next_execution_times": next_execution_times,
    }


@router.get("/{account_id}/runtime-sync", response_model=None)
async def account_runtime_sync_status(account_id: int) -> Response:
    """查询账户运行态对齐的失败原因与重试计数。"""
    return Response(
        content=await _account_operation("account_runtime_sync_json", {"account_id": account_id}),
        media_type="application/json",
    )

"""账户路由共享的验证、账户读取与调度辅助函数."""

from __future__ import annotations

from typing import Any, cast

from fastapi import HTTPException, status

from axile.channels.gm_sessions import GMSessionSettings
from axile.channels.rebalance_signal import SIGNAL_CHANNEL, signal_market_descriptor
from axile.server.api.deps import SchedDep
from axile.server.cron import (
    combine_cron_triggers,
    cron_triggers_equivalent,
    effective_triggers,
    is_blank_cron_expr,
)
from axile.server.db.models import Account
from axile.server.db.models.account import AccountContext
from axile.server.execution.scheduler import create_job, delete_job
from axile.server.repositories import get_account, get_account_snapshot


async def _get_account_or_404(account_id: int) -> Account:
    """读取账户，不存在时抛出 404."""
    account = await get_account(account_id)
    if account is None:
        raise HTTPException(status_code=status.HTTP_404_NOT_FOUND, detail="账户不存在")
    return account


async def _get_account_snapshot_or_404(account_id: int) -> AccountContext:
    """直接读取独立执行快照，不存在时保持账户 404。"""
    account = await get_account_snapshot(account_id)
    if account is None:
        raise HTTPException(status_code=status.HTTP_404_NOT_FOUND, detail="账户不存在")
    return account


def signal_currency(assets: dict[str, Any], config: dict[str, Any]) -> str:
    """信号账户优先展示快照币种，缺失时回退到手动资产。"""
    return assets.get("currency") or (config.get("manual_assets") or {}).get("currency", "")


def ensure_trading_account(account: AccountContext) -> None:
    """在产生交易副作用前拒绝调仓信号账户。"""
    if account.trade_channel == SIGNAL_CHANNEL:
        raise HTTPException(409, detail="调仓信号账户只计算目标持仓")


def ensure_account_current(account: AccountContext) -> None:
    """拒绝对归档账户发起新的运行操作，历史读取仍可使用原查询。"""
    if account.archived_at is not None:
        raise HTTPException(status_code=409, detail="账户已归档，请先恢复")


def _apply_account_job(sched: SchedDep, account: AccountContext, latest_portfolio_id: int | None) -> None:
    """使用已提交的账户及绑定快照对齐 scheduler，不访问数据库。"""
    account_id = cast("int", account.id)
    # 关「自动调仓」→ 空 cron：合法，表示仅手动；与 is_started / 组合绑定一并决定是否建 job。
    should_have_job = bool(
        account.archived_at is None
        and account.is_started
        and latest_portfolio_id is not None
        and not is_blank_cron_expr(account.cron_expr)
    )
    existing_job = sched.get_job(str(account_id))  # type: ignore[no-untyped-call]

    if not should_have_job:
        if existing_job is not None:
            delete_job(sched, account_id)
        return

    sessions = GMSessionSettings.from_channel_options(account.channel_options)
    channel = account.trade_channel
    if sessions is not None and channel == SIGNAL_CHANNEL:
        channel = signal_market_descriptor(account.market).channel
    triggers = effective_triggers(account.cron_expr, channel, sessions)
    desired_trigger = combine_cron_triggers(triggers)
    # CompactOrTrigger.__str__ 只有条数，不能当排程指纹。
    from axile.server.execution.scheduler import _scheduled_signal

    if (
        existing_job is not None
        and cron_triggers_equivalent(existing_job.trigger, desired_trigger)
        and (getattr(existing_job, "func", None) == _scheduled_signal)
        == bool(getattr(account, "supplement", None) or account.trade_channel in {"gm", SIGNAL_CHANNEL})
    ):
        return

    if existing_job is not None:
        delete_job(sched, account_id)
    create_job(sched, account, triggers)

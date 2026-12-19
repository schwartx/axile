"""账户路由共享的验证、账户读取与调度辅助函数."""

from __future__ import annotations

from hashlib import sha256
from typing import Any, cast

from fastapi import HTTPException, status

from axile.channels import list_channels
from axile.channels.gm_sessions import GMSessionSettings
from axile.channels.rebalance_signal import SIGNAL_CHANNEL, signal_market_descriptor
from axile.common.default_account_notification import DEFAULT_ACCOUNT_NOTIFICATION_CODE
from axile.server._native import _core
from axile.server.api.deps import SchedDep
from axile.server.connection_runtime import public_session_views
from axile.server.cron import (
    combine_cron_triggers,
    cron_triggers_equivalent,
    effective_triggers,
    is_blank_cron_expr,
)
from axile.server.db.models import Account
from axile.server.db.models.account import AccountContext
from axile.server.execution.scheduler import create_job, delete_job
from axile.server.native_store import native_operation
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


def _account_read_request() -> dict[str, object]:
    """只传入渠道白名单与进程会话快照，账户查询直接返回最终 JSON。"""
    return {
        "channel_fields": {
            plugin.descriptor.channel: [field.name for field in plugin.descriptor.account_form.fields]
            for plugin in list_channels()
        },
        "default_notification_hash": sha256(DEFAULT_ACCOUNT_NOTIFICATION_CODE.strip().encode()).hexdigest(),
        "live_sessions": public_session_views(),
    }


async def _account_operation(name: str, request: dict[str, object], *native_args: Any) -> Any:
    """执行完整原生账户操作，并保持路由的错误状态。"""
    try:
        return await native_operation(name, request, *native_args)
    except _core.NativeError as exc:
        code, message = exc.args[:2]
        status_code = {
            "ACCOUNT_NOT_FOUND": 404,
            "PORTFOLIO_NOT_FOUND": 404,
            "ACCOUNT_CONFLICT": 409,
            "ACCOUNT_SYNC_PENDING": 202,
            "ACCOUNT_INPUT": 422,
        }.get(code, 500)
        raise HTTPException(status_code, detail=getattr(exc, "details", str(message))) from exc

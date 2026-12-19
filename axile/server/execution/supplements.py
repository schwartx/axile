"""补发的日历判断、调度与提交后副作用；持久化由原生业务事务完成。"""

import hashlib
import json
from datetime import datetime
from typing import Any

from axile.channels.gm_sessions import GMSessionSettings
from axile.channels.rebalance_signal import schedule_channel as market_channel
from axile.channels.schedule_clock import SCHEDULER_TIMEZONE
from axile.common.market_calendar import evaluate_channel_calendar_moment, schedule_windows
from axile.common.serialization import to_payload
from axile.executor.algorithms.utils.clock import clock_now
from axile.server.db.models import AccountSnapshot
from axile.server.db.models.base import new_execution_id
from axile.server.native_store import native_operation


def fingerprint(account: AccountSnapshot) -> str:
    """仅调度身份、渠道和绑定参与组去重。"""
    assert account.supplement is not None
    value = [account.cron_expr, to_payload(account.supplement), str(account.trade_channel), account.portfolio_id]
    value.append(account.channel_options)
    return hashlib.sha256(json.dumps(value, sort_keys=True).encode()).hexdigest()


def calendar_context(account: AccountSnapshot | None, gm_sessions: GMSessionSettings | None = None) -> dict[str, Any]:
    """在事务外读取日历；原生准入仍重验当前账户配置。"""
    now = clock_now(tz=SCHEDULER_TIMEZONE)
    channel = market_channel(account) if account else None
    statuses = (
        {}
        if account is None or channel is None
        else {
            account.trade_channel: str(
                evaluate_channel_calendar_moment(channel, now, windows=schedule_windows(channel, gm_sessions)).status
            )
        }
    )
    return {"now": now.isoformat(), "calendar_status_by_channel": statuses}


async def create_group(account: AccountSnapshot, base: datetime, next_base: datetime | None):
    """保存最早补发时刻，原生事务重验配置并按主调仓点去重。"""
    from axile.server.supplement_plan import plan_steps

    account_id = account.id
    assert account.supplement is not None
    sessions = GMSessionSettings.from_channel_options(account.channel_options)
    planned, expires = plan_steps(market_channel(account), account.supplement, base, next_base, sessions)
    group = {
        "id": new_execution_id(),
        "account_id": account_id,
        "fingerprint": fingerprint(account),
        "base_scheduled_at": base.isoformat(),
        "expires_at": expires.isoformat(),
        "configured_count": account.supplement.count,
        "effective_count": len(planned) - 1,
    }
    steps = [
        {"id": new_execution_id(), "group_id": group["id"], "index": index, "scheduled_at": when.isoformat()}
        for index, when in enumerate(planned)
    ]
    return await native_operation("supplement_create_group", {"account_id": account_id, "group": group, "steps": steps})


async def cancel_groups(account_id: int, reason: str, *, pending_step: str | None = None) -> bool:
    """人工终止覆盖账户全部补发组，调度中断由写事务复核触发步骤。"""
    changed = await native_operation(
        "supplement_cancel_groups",
        {
            "account_id": account_id,
            "reason": reason,
            "pending_step": pending_step,
            "now": clock_now(tz=SCHEDULER_TIMEZONE).isoformat(),
        },
    )
    await _after_cancel(account_id)
    return changed


async def _after_cancel(account_id: int) -> None:
    """持久化提交成功后才允许消费通知与更新执行投影。"""
    from axile.server.execution.notification_outbox import wake_notifications

    wake_notifications(account_id)


async def pending_group(account_id: int):
    """进程恢复或执行结束后，从已提交步骤获取最新的实际补发时间。"""
    result = await native_operation(
        "supplement_recover", {"account_id": account_id, "now": clock_now(tz=SCHEDULER_TIMEZONE).isoformat()}
    )
    for item in reversed(result):
        if item["steps"]:
            return item
    return None

"""补发的日历判断、调度与提交后副作用；持久化由原生业务事务完成。"""

import asyncio
import hashlib
import json
from datetime import datetime
from typing import Any

from axile.channels.gm_sessions import GMSessionSettings
from axile.channels.rebalance_signal import SIGNAL_CHANNEL, signal_market_descriptor
from axile.channels.schedule_clock import SCHEDULER_TIMEZONE
from axile.common.serialization import to_payload
from axile.executor.algorithms.utils.clock import clock_now
from axile.server.db.models import AccountSnapshot
from axile.server.db.models.base import new_execution_id
from axile.server.native_store import native_operation
from axile.server.repositories import get_account_snapshot
from axile.server.trading_calendar import CalendarDecisionStatus, evaluate_channel_calendar_moment, schedule_windows

_locks: dict[int, asyncio.Lock] = {}


def account_lock(account_id: int) -> asyncio.Lock:
    """串行化账户控制面；数据库唯一键负责最终去重。"""
    return _locks.setdefault(account_id, asyncio.Lock())


def fingerprint(account: AccountSnapshot) -> str:
    """仅调度身份、渠道和绑定参与组去重。"""
    assert account.supplement is not None
    value = [account.cron_expr, to_payload(account.supplement), str(account.trade_channel), account.portfolio_id]
    value.append(account.channel_options)
    return hashlib.sha256(json.dumps(value, sort_keys=True).encode()).hexdigest()


def calendar_context(channel: str | None, gm_sessions: GMSessionSettings | None = None) -> dict[str, Any]:
    """在事务外读取日历；原生准入仍重验当前账户配置。"""
    now = clock_now(tz=SCHEDULER_TIMEZONE)
    statuses = (
        {}
        if channel is None
        else {
            channel: str(
                evaluate_channel_calendar_moment(channel, now, windows=schedule_windows(channel, gm_sessions)).status
            )
        }
    )
    return {"now": now.isoformat(), "calendar_status_by_channel": statuses}


async def create_group(account_id: int, base: datetime) -> None:
    """规划在事务外完成，原生保存时重验配置并去重。"""
    from axile.server.cron import combine_cron_triggers, effective_triggers, is_blank_cron_expr
    from axile.server.supplement_plan import plan_supplements

    async with account_lock(account_id):
        account = await get_account_snapshot(account_id)
        if account is None or not account.is_started or not account.supplement or not account.portfolio_id:
            return
        if is_blank_cron_expr(account.cron_expr):
            return
        channel = (
            signal_market_descriptor(account.market).channel
            if account.trade_channel == SIGNAL_CHANNEL
            else account.trade_channel
        )
        sessions = GMSessionSettings.from_channel_options(account.channel_options)
        trigger = combine_cron_triggers(effective_triggers(account.cron_expr, channel, sessions))
        if trigger.get_next_fire_time(None, base) != base:
            return
        planned, expires = plan_supplements(channel, account.cron_expr, account.supplement, base, sessions)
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
        created = await native_operation(
            "supplement_create_group", {"account_id": account_id, "group": group, "steps": steps}
        )
        if created is None:
            return
        group, steps = created["group"], created["steps"]

    schedule_expiration(group)
    for step in steps[1:]:
        schedule_step(step)
    await fire_step(steps[0]["id"])


def schedule_expiration(group: dict[str, Any]) -> None:
    """到期检查遗漏唤醒；已开跑执行继续按原有语义收尾。"""
    from axile.server.core.scheduler import scheduler

    scheduler.add_job(
        expire_group,
        trigger="date",
        run_date=datetime.fromisoformat(group["expires_at"]),
        args=[group["id"]],
        id=f"supplement-expiry:{group['id']}",
        replace_existing=True,
        misfire_grace_time=None,
    )


async def expire_group(group_id: str) -> None:
    """仍有未执行步骤时结束旧组，提交后才处理内存及通知。"""
    result = await native_operation("supplement_expire_group", {"group_id": group_id, "now": clock_now().isoformat()})
    if result is not None:
        await _after_cancel(result["account_id"])


def schedule_step(step: dict[str, Any]) -> None:
    """调度器只保存唤醒信号，持久化步骤才是执行依据。"""
    from axile.server.core.scheduler import scheduler

    scheduler.add_job(
        fire_step,
        trigger="date",
        run_date=datetime.fromisoformat(step["scheduled_at"]),
        args=[step["id"]],
        id=f"supplement:{step['id']}",
        replace_existing=True,
        misfire_grace_time=1,
    )


async def fire_step(step_id: str) -> None:
    """日历在事务外判断，关联执行时原子校验步骤仍然有效。"""
    from axile.server.account_runtime import account_pb2 as pb
    from axile.server.account_runtime.supervisor import get_supervisor
    from axile.server.account_runtime.transport import confirm_execution

    snapshot = await native_operation(
        "supplement_step", {"step_id": step_id, "now": clock_now(tz=SCHEDULER_TIMEZONE).isoformat()}
    )
    if snapshot is None:
        return
    account_id = snapshot["account_id"]
    sessions = GMSessionSettings.from_channel_options(snapshot["channel_options"])
    channel = snapshot["channel"]
    calendar_channel = signal_market_descriptor(snapshot["market"]).channel if channel == SIGNAL_CHANNEL else channel
    context = calendar_context(calendar_channel, sessions)
    status = context["calendar_status_by_channel"].get(calendar_channel)
    if status in {CalendarDecisionStatus.AVAILABLE_CLOSED, CalendarDecisionStatus.UNAVAILABLE}:
        await _interrupt_step(account_id, step_id)
        return
    if channel == SIGNAL_CHANNEL:
        context["calendar_status_by_channel"] = {channel: status}
        await fire_signal_step(step_id, account_id, snapshot["scheduled_at"], context)
        return

    request = pb.ExecuteRequest(execution_id=new_execution_id(), trigger_source="scheduler", supplement_step_id=step_id)
    async with account_lock(account_id):
        handle = await get_supervisor().get(account_id, for_execution=True)
        result = await confirm_execution(account_id, request.execution_id, handle.stub.Execute(request, timeout=15))
    if result.outcome in (pb.ExecutionAccepted.BUSY, pb.ExecutionAccepted.EXPIRED):
        await _interrupt_step(account_id, step_id)


async def fire_signal_step(step_id: str, account_id: int, scheduled_at: str, context: dict[str, Any]) -> None:
    """认领补发后重新计算信号；失败或取消时释放已认领步骤。"""
    from axile.server.signal_service import run_scheduled_signal

    if not await native_operation("supplement_signal_step", {"step_id": step_id, **context}):
        return
    published = False
    try:
        published = await run_scheduled_signal(
            account_id, datetime.fromisoformat(scheduled_at), supplement_step_id=step_id
        )
    finally:
        if not published and await native_operation(
            "supplement_signal_step", {"step_id": step_id, "cancel": True, "now": clock_now().isoformat()}
        ):
            await _after_cancel(account_id)


async def _interrupt_step(account_id: int, step_id: str) -> None:
    """只中断尚未被其他唤醒认领的步骤所在组。"""
    async with account_lock(account_id):
        await cancel_groups_locked(account_id, "schedule_interrupted", pending_step=step_id)


async def cancel_groups_locked(account_id: int, reason: str, *, pending_step: str | None = None) -> bool:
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
    from axile.server.execution.receipts import sync_account_live

    await sync_account_live(account_id)
    wake_notifications(account_id)


async def recover_supplements() -> None:
    """原子跳过错过的步骤，提交后只恢复未来唤醒。"""
    result = await native_operation("supplement_recover", {"now": clock_now(tz=SCHEDULER_TIMEZONE).isoformat()})
    for item in result["groups"]:
        schedule_expiration(item["group"])
        for step in item["steps"]:
            schedule_step(step)
    for account_id in result["account_ids"]:
        await _after_cancel(account_id)

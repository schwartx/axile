"""国内常驻账户通道的启动与交易日前准备."""

from __future__ import annotations

import asyncio
from typing import Literal

from loguru import logger
from sqlmodel import col, select

from axile.channels.schedule_clock import CN_FUTURES_DAY_PREPARE, CN_FUTURES_NIGHT_PREPARE, parse_hhmm
from axile.common.trade_channel import TradeChannel
from axile.server.core.db import SessionLocal
from axile.server.core.scheduler import Scheduler
from axile.server.db.models import Account
from axile.server.db.models.account import AccountContext
from axile.server.db.models.account_settings import AccountSettings
from axile.server.execution.worker_backend.manager import get_worker_backend_manager

CHINA_NIGHT_PREPARE_JOB_ID = "china-night-session-prepare"
CHINA_DAY_PREPARE_JOB_ID = "china-day-session-prepare"
_MAX_PREPARE_CONCURRENCY = 4


async def _started_china_channel_accounts() -> list[Account]:
    """返回已启用的 CTP 与天勤常驻账户."""
    async with SessionLocal() as session:
        statement = select(Account).where(
            Account.settings.has(AccountSettings.schedule["is_started"].as_boolean().is_(True)),
            col(Account.trade_channel).in_([TradeChannel.CTP, TradeChannel.TQ]),
        )
        return list((await session.execute(statement)).scalars().all())


async def _prepare_accounts(
    accounts: list[Account],
    mode: Literal["startup", "day", "night"],
) -> None:
    """并发准备账户；天勤在日夜盘窗口先强制重建 worker."""
    # 上层对齐依赖本模块的渠道操作；延迟导入仅用于定时编排入口。
    from axile.server.core.scheduler import scheduler
    from axile.server.execution.account_runtime_sync import reconcile_scheduled_account

    semaphore = asyncio.Semaphore(_MAX_PREPARE_CONCURRENCY)

    async def prepare(account: AccountContext) -> None:
        async with semaphore:
            try:
                if account.id is None:
                    return
                sync = await reconcile_scheduled_account(account.id, scheduler, mode)
                if sync is not None and sync.status == "synchronized":
                    logger.info("通道准备完成 account_id={} mode={}", account.id, mode)
            except Exception:  # noqa: BLE001 - 单账户失败不得阻断其他账户
                logger.exception("通道准备失败 account_id={} mode={}", account.id, mode)

    await asyncio.gather(*(prepare(account) for account in accounts))


async def prepare_china_channel_accounts(
    mode: Literal["startup", "day", "night"],
) -> None:
    """准备全部已启用的国内常驻执行渠道."""
    from axile.server.execution.catalog_preheat import arm_catalog_preheat

    arm_catalog_preheat()
    await _prepare_accounts(await _started_china_channel_accounts(), mode)


async def reconcile_china_channel_account(
    account: AccountContext, *, reset: bool | Literal["when_idle"] = False, last_execution: str = ""
) -> bool:
    """对齐 CTP 或天勤账户的常驻 worker；盘前因忙跳过时返回 False。"""
    if account.id is None:
        return True
    manager = get_worker_backend_manager()
    manager.configure_catalog_account(account, last_execution=last_execution)
    if reset == "when_idle":
        if not await manager.drop_idle_account(account.id):
            return False
    elif reset:
        await manager.drop_account(account.id)
    if account.trade_channel in {TradeChannel.CTP, TradeChannel.TQ} and account.is_started:
        await manager.prepare_account(account)
    return True


async def drop_account_worker(account_id: int) -> None:
    """关闭账户可能持有的常驻 Worker。"""
    await get_worker_backend_manager().drop_account(account_id)


def register_china_channel_jobs(scheduler: Scheduler) -> None:
    """注册国内常驻渠道的夜盘前与日盘前准备任务."""
    common = {
        "trigger": "cron",
        "replace_existing": True,
        "max_instances": 1,
        "coalesce": True,
        "misfire_grace_time": 1800,
    }
    night_prepare = parse_hhmm(CN_FUTURES_NIGHT_PREPARE)
    day_prepare = parse_hhmm(CN_FUTURES_DAY_PREPARE)
    _ = scheduler.add_job(
        prepare_china_channel_accounts,
        hour=night_prepare.hour,
        minute=night_prepare.minute,
        id=CHINA_NIGHT_PREPARE_JOB_ID,
        args=["night"],
        **common,
    )
    _ = scheduler.add_job(
        prepare_china_channel_accounts,
        hour=day_prepare.hour,
        minute=day_prepare.minute,
        id=CHINA_DAY_PREPARE_JOB_ID,
        args=["day"],
        **common,
    )


__all__ = [
    "drop_account_worker",
    "prepare_china_channel_accounts",
    "reconcile_china_channel_account",
    "register_china_channel_jobs",
]

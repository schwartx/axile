"""独立宿主的配置对齐、交易日准备和调度恢复。"""

from __future__ import annotations

import asyncio
import json

import grpc
from loguru import logger

from axile.channels.rebalance_signal import SIGNAL_CHANNEL
from axile.channels.schedule_clock import CN_FUTURES_DAY_PREPARE, CN_FUTURES_NIGHT_PREPARE
from axile.server.account_runtime import account_pb2 as pb
from axile.server.connection_state import recover_connection_sessions
from axile.server.core.scheduler import scheduler
from axile.server.execution import account_runtime_sync, notification_outbox
from axile.server.execution.runtime_locks import account_runtime_lock
from axile.server.native_store import native_operation
from axile.server.quota_stream import recover_sessions
from axile.server.settlement_fees import reconcile_fees


async def _prepare(host, target, mode):
    account = target.account
    key = account.id
    if account.archived_at or account.trade_channel == SIGNAL_CHANNEL:
        await host.supervisor.stop(key)
        return "synchronized", None
    if target.reset_worker or mode:
        try:
            await host.supervisor.stop(key)
        except grpc.aio.AioRpcError as exc:
            if exc.code() == grpc.StatusCode.ABORTED:
                return "pending", "账户正在执行，待空闲后重新对齐"
            raise
    if not account.is_started and key not in host.supervisor.processes:
        return "synchronized", None
    handle = await host.supervisor.get(key)
    host.views.configure(handle, account.is_started, target.last_execution)
    await handle.stub.ConfigureReplay(pb.Empty(), timeout=5)
    if not account.is_started or (await handle.stub.Identify(pb.Empty(), timeout=3)).manually_disconnected:
        return "synchronized", None
    try:
        await handle.stub.Connect(pb.ConnectRequest())
    except grpc.aio.AioRpcError as exc:
        if dict(exc.trailing_metadata() or ()).get("axile-reason") == "CTP_NOT_INITIALIZED":
            return "pending", exc.details()
        raise
    if mode and account.trade_channel == "ctp":
        try:
            statement = await handle.stub.GetSettlementInfo(pb.StatementDate(), timeout=30)
            result = json.loads(statement.statement_json)
            if result["documents"]:
                await reconcile_fees(account, result, "")
        except Exception:
            logger.exception("盘前结算单核对失败 account_id={}", key)
    return "synchronized", None


async def reconcile(host, account_id, mode=None):
    """复用配置版本 CAS、账户互斥及 Cron 规则。"""
    from functools import partial

    async with account_runtime_lock(account_id):
        try:
            return await account_runtime_sync._reconcile_locked(
                account_id, scheduler, mode, prepare=partial(_prepare, host)
            )
        except account_runtime_sync._ScheduledAccountSkipped:
            return None


async def _scan(host, mode=None):
    host.preheat()
    ids = await native_operation("runtime_sync_scan", {"started_china_only": bool(mode)})
    limit = asyncio.Semaphore(4)

    async def apply(key):
        async with limit:
            try:
                await reconcile(host, key, mode)
            except Exception:
                logger.exception("账户启动对齐失败 account_id={}", key)

    await asyncio.gather(*(apply(key) for key in ids))


async def start(host):
    """独占数据库的独立服务启动时恢复历史、通知、补发计划及账户排程。"""
    await recover_connection_sessions()
    await recover_sessions()
    notification_outbox.recovering = True
    try:
        await host.recover()
        await _scan(host)
    finally:
        notification_outbox.recovering = False
    await notification_outbox.recover_notifications()
    for mode, moment in (("day", CN_FUTURES_DAY_PREPARE), ("night", CN_FUTURES_NIGHT_PREPARE)):
        scheduler.add_job(
            _scan,
            "cron",
            args=[host, mode],
            hour=moment.hour,
            minute=moment.minute,
            id=f"china-{mode}-session-prepare",
            replace_existing=True,
            misfire_grace_time=1800,
        )
    scheduler.start()

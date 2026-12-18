"""每账户共享一条 Watch，客户端只读进程句柄上的最新状态。"""

from __future__ import annotations

import asyncio
import json

import grpc
from loguru import logger

from axile.executor.algorithms.utils.clock import clock_now_ms
from axile.server.account_runtime import account_pb2 as pb
from axile.server.connection_runtime import accounts, matches_session, observe_session
from axile.server.execution.live import consume_progress
from axile.server.orders_live import consume_orders_snapshot


def _orders(binding, update, current):
    if not update.unavailable and clock_now_ms() - update.sampled_at_ms > 5000:
        return
    snapshot = order_snapshot(binding, update.snapshot) if update.HasField("snapshot") else None
    if current and not update.unavailable:
        snapshot = {**json.loads(current), "generation": update.generation, "worker_instance_id": binding.instance_id}
    consume_orders_snapshot(binding, snapshot, update)


def order_snapshot(binding, value):
    """显式查询与订阅使用相同的委托字段及代际。"""
    return {
        "version": value.version,
        "instance_id": value.instance_id,
        "generation": value.generation,
        "worker_instance_id": binding.instance_id,
        "sampled_at": value.sampled_at,
        "complete": value.complete,
        "error": value.error if value.HasField("error") else None,
        "data": [json.loads(row) for row in value.active_json],
        "resolved": [json.loads(row) for row in value.resolved_json],
        "cancel_failures": [json.loads(row) for row in value.cancel_failures_json],
    }


async def _execution(latest, progress, reset):
    from axile.server.execution.receipts import sync_account_live

    latest.process.trace.observe(progress.execution_id, progress.changed_at)
    slots = progress.execution_id, progress.status, progress.changed_at if not progress.execution_id else ""
    if reset or latest.watched_slots != slots:
        from axile.server.account_runtime.catalog import configure_source
        from axile.server.core.scheduler import scheduler
        from axile.server.execution.scheduler import delete_job
        from axile.server.repositories import get_account_snapshot

        key = latest.process.binding.account_id
        await sync_account_live(key)
        account = await get_account_snapshot(key)
        if account and matches_session(latest.process.binding):
            configure_source(latest.process, account.is_started, progress.changed_at)
            if not account.is_started:
                delete_job(scheduler, key)
        latest.watched_slots = slots
    if progress.execution_id and clock_now_ms() - progress.sampled_at_ms <= 5000:
        consume_progress(latest, progress)


async def receive(latest, frame):
    """拒绝迟到帧。首帧必须带完整状态；只有新鲜的分区可为现有 SSE 续期。"""
    binding = latest.process.binding
    if frame.instance_id != binding.instance_id or not matches_session(binding):
        return
    if frame.revision <= latest.revision and not frame.reset:
        return
    latest.revision = frame.revision
    if frame.HasField("connection"):
        observe_session(latest, frame.connection)
    if frame.HasField("orders"):
        _orders(binding, frame.orders, frame.current_orders_json)
    if frame.HasField("execution"):
        await _execution(latest, frame.execution, frame.reset)
    if frame.HasField("equity"):
        latest.equity = frame.equity
    if frame.HasField("quota"):
        data = json.loads(frame.quota.control_json) if frame.quota.HasField("control_json") else None
        latest.quota = data, frame.quota.sampled_at_ms


equity_subscriptions: dict[str, tuple[int, set[int]]] = {}


def sync_equity_accounts(account_ids: set[int]):
    """订阅切换或账户重建时，只更新相关账户的共享 Watch。"""
    for key in account_ids:
        if latest := accounts.get(key):
            latest.subscribe_equity(any(key in ids for _, ids in equity_subscriptions.values()))


async def watch(process):
    """账户生命周期内只有一个主进程读者。"""
    reader = asyncio.current_task()
    assert reader is not None
    latest = process.latest
    sync_equity_accounts({process.binding.account_id})
    while process.alive():
        latest.stream = process.stub.Watch(pb.WatchRequest(equity=latest.request_equity))
        try:
            async for frame in latest.stream:
                await receive(latest, frame)
        except asyncio.CancelledError:
            if reader.cancelling():
                raise
            continue
        except grpc.aio.AioRpcError:
            pass
        except Exception:
            logger.exception("账户状态同步失败，重新订阅全量快照 account_id={}", process.binding.account_id)
        finally:
            latest.stream.cancel()
        await asyncio.sleep(0.5)

"""账户后台监控。"""

from __future__ import annotations

import asyncio
import json

import grpc
from loguru import logger

from axile.server.account_runtime import account_pb2 as pb
from axile.server.connection_runtime import matches_session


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


async def _coordinate(process, progress):
    from axile.server.account_runtime.catalog import configure_source
    from axile.server.core.scheduler import scheduler
    from axile.server.execution.scheduler import delete_job
    from axile.server.repositories import get_account_snapshot

    key = process.binding.account_id
    account = await get_account_snapshot(key)
    if account and matches_session(process.binding):
        configure_source(process, account.is_started, progress.changed_at)
        if not account.is_started:
            delete_job(scheduler, key)


async def watch(process):
    """后台额度预警与执行调度不依赖浏览器在线。"""
    while process.alive():
        stream = process.stub.Watch(pb.WatchRequest())
        previous = None
        try:
            async for frame in stream:
                if frame.instance_id != process.instance_id or not matches_session(process.binding):
                    return
                if frame.HasField("quota"):
                    sample = frame.quota
                    process.quota_sample = (
                        json.loads(sample.control_json) if sample.control_json else None,
                        sample.sampled_at_ms,
                    )
                progress = frame.execution
                process.trace.observe(progress.execution_id, progress.changed_at)
                slot = progress.execution_id, progress.status, progress.changed_at if not progress.execution_id else ""
                if previous != slot:
                    await _coordinate(process, progress)
                    previous = slot
        except grpc.aio.AioRpcError:
            pass
        except Exception:
            logger.exception("账户后台监控中断 account_id={}", process.binding.account_id)
        finally:
            stream.cancel()
        await asyncio.sleep(0.5)

"""额度放行前的同步确认。只在账户进程确认退出后补写内存副本。"""

from __future__ import annotations

import grpc
from loguru import logger

from axile.executor.algorithms.utils.clock import clock_async_sleep, clock_now_iso, clock_now_ms
from axile.server.account_runtime import account_pb2 as pb
from axile.server.core.db import database_path
from axile.server.native_store import native_call


async def watch_quota(handle):
    """Rust 保管成功后才回传 ACK，断线时复用该账户实例的镜像。"""
    from axile.server.quota_stream import monitor

    while handle.alive():
        stream = handle.stub.MirrorQuota()
        try:
            async for message in stream:
                ack = handle.mirror.receive(message.identity, message.payload)
                await stream.write(pb.QuotaPacket(identity=ack))
                monitor.changed.set()
        except (grpc.RpcError, ValueError):
            if handle.alive() and not handle.stopping:
                logger.warning("额度确认流中断 account_id={}", handle.binding.account_id)
        finally:
            stream.cancel()
        await clock_async_sleep(0.2, background=True)


async def recover_quota(handle):
    """只在收流停止且进程已退出后补写。失败时主管保留原句柄。"""
    if handle.process.returncode is None:
        raise RuntimeError("账户尚未退出，禁止补写额度")
    await native_call(handle.mirror.recover, database_path(), clock_now_ms(), clock_now_iso())

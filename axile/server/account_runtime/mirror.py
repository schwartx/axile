"""额度放行前的同步确认。只在账户进程确认退出后补写内存副本。"""

from __future__ import annotations

import asyncio
import threading

import grpc
from loguru import logger

from axile.executor.algorithms.utils.clock import clock_async_sleep, clock_now_iso, clock_now_ms
from axile.server._native import _core
from axile.server.account_runtime import account_pb2 as pb
from axile.server.core.db import database_path
from axile.server.native_store import native_call


class QuotaStream:
    """账户侧单流串行确认。同步 SDK 线程等待时，账户事件循环继续推进 HTTP/2。"""

    def __init__(self, binding):
        self.binding = binding
        self.loop = asyncio.get_running_loop()
        self.thread = threading.get_ident()
        self._serial = asyncio.Lock()
        self._connected = asyncio.Event()
        self._stream = None
        self._retry = None

    async def wait_ready(self):
        """主服务完成身份核验并建立确认流后才启动交易。"""
        await self._connected.wait()

    async def serve(self, context):
        """仅重放未获确认的额度事实，重连后不重放任何 SDK 命令。"""
        if self._stream is not None:
            await context.abort(grpc.StatusCode.ALREADY_EXISTS, "额度确认流已存在")
        ended = asyncio.Event()
        self._stream = context, _core.QuotaChannel(self.binding.account_id, self.binding.instance_id), ended
        try:
            async with self._serial:
                if self._retry is not None:
                    await self._exchange(self._retry)
                    self._retry = None
                self._connected.set()
            await ended.wait()
        finally:
            self._connected.clear()
            self._stream = None

    def end_stream(self) -> None:
        """账户资源释放后让当前 RPC 正常返回。"""
        if self._stream is not None:
            self._connected.clear()
            self._stream[2].set()

    async def _exchange(self, message):
        assert self._stream is not None
        context, channel, ended = self._stream
        identity = channel.identity(message)
        try:
            async with asyncio.timeout(5):
                await context.write(pb.QuotaPacket(identity=identity, payload=message))
                ack = await context.read()
                if ack != pb.QuotaPacket(identity=identity):
                    raise RuntimeError("额度确认身份不匹配")
        except BaseException:
            self._retry = message
            self._connected.clear()
            ended.set()
            raise

    async def _confirm(self, message):
        await self._connected.wait()
        async with self._serial:
            if not self._connected.is_set():
                raise ConnectionError("额度流已中断")
            await self._exchange(message)

    def __call__(self, message: bytes):
        """等待主进程确认本次额度，未获确认时阻止交易接口调用。"""
        if threading.get_ident() == self.thread:
            raise RuntimeError("额度确认不能阻塞账户事件循环")
        future = asyncio.run_coroutine_threadsafe(self._confirm(message), self.loop)
        try:
            future.result(timeout=5)
        except Exception as exc:
            future.cancel()
            raise RuntimeError("主进程未确认额度") from exc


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

"""账户侧额度放行前的同步确认。"""

from __future__ import annotations

import asyncio
import threading

import grpc

from axile.server._native import _core
from axile.server.account_runtime import account_pb2 as pb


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

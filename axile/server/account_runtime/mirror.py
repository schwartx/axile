"""额度放行前的同步确认。只在账户进程确认退出后补写内存副本。"""

from __future__ import annotations

import asyncio
import json
import threading
from uuid import uuid4

import grpc
from loguru import logger

from axile.executor.algorithms.utils.clock import clock_now_iso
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
        self._sequence = 0
        self._retry = None

    async def wait_ready(self):
        """主服务完成身份核验并建立确认流后才启动交易。"""
        await self._connected.wait()

    async def serve(self, context):
        """仅重放未获确认的额度事实，重连后不重放任何 SDK 命令。"""
        if self._stream is not None:
            await context.abort(grpc.StatusCode.ALREADY_EXISTS, "额度确认流已存在")
        ended = asyncio.Event()
        self._stream = context, uuid4().hex, ended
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

    async def _exchange(self, message):
        context, epoch, ended = self._stream
        self._sequence += 1
        identity = message.identity
        identity.epoch, identity.sequence = epoch, self._sequence
        try:
            async with asyncio.timeout(5):
                await context.write(message)
                ack = await context.read()
                if ack != identity:
                    raise RuntimeError("额度确认身份不匹配")
        except BaseException:
            self._connected.clear()
            ended.set()
            raise

    async def _confirm(self, message):
        await self._connected.wait()
        async with self._serial:
            if not self._connected.is_set():
                raise ConnectionError("额度流已中断")
            try:
                await self._exchange(message)
            except BaseException:
                self._retry = message
                raise

    def __call__(self, session_id, deltas=(), warning=None, *, committed=()):
        """没有匹配的 ACK 时，Rust dispatch 不会进入渠道调用。"""
        if threading.get_ident() == self.thread:
            raise RuntimeError("额度确认不能阻塞账户事件循环")
        message = pb.QuotaMessage(
            identity=pb.QuotaAck(
                account_id=self.binding.account_id, instance_id=self.binding.instance_id, session_id=session_id
            ),
            deltas=[pb.QuotaDelta(**row) for row in deltas],
            committed=dict(committed),
            warning_event_json=json.dumps(warning, allow_nan=False).encode() if warning else None,
        )
        future = asyncio.run_coroutine_threadsafe(self._confirm(message), self.loop)
        try:
            future.result(timeout=5)
        except Exception as exc:
            future.cancel()
            raise RuntimeError("主进程未确认额度") from exc


class QuotaMirror:
    """主进程按原有 delta_uid 保管累计水位。内存副本无法覆盖父子同时崩溃。"""

    def __init__(self, binding):
        self.binding = binding
        self.pending = {}
        self.warnings = {}

    def receive(self, message):
        """在同一事件循环完成保管后才允许写 ACK。"""
        identity = message.identity
        session = identity.session_id
        if (identity.account_id, identity.instance_id) != (self.binding.account_id, self.binding.instance_id):
            raise ValueError("额度账户或实例不匹配")
        if (
            not session
            or not identity.epoch
            or not identity.sequence
            or bool(message.deltas) == bool(message.committed)
        ):
            raise ValueError("额度消息身份或水位无效")
        if message.committed:
            buckets = self.pending.get(session, {})
            for uid, count in message.committed.items():
                if uid in buckets and buckets[uid].delta_count <= count:
                    del buckets[uid]
            if not buckets:
                self.pending.pop(session, None)
                self.warnings.pop(session, None)
            return
        buckets = self.pending.setdefault(session, {})
        for row in message.deltas:
            if row.account_id != identity.account_id or not row.delta_uid.startswith(f"{row.execution_id}:{session}:"):
                raise ValueError("额度增量不属于当前会话")
            old = buckets.get(row.delta_uid)
            if old is None or old.delta_count < row.delta_count:
                buckets[row.delta_uid] = row
        if message.HasField("warning_event_json"):
            event = json.loads(message.warning_event_json)
            if event["account_id"] != identity.account_id:
                raise ValueError("额度预警账户不匹配")
            self.warnings.setdefault(session, {})[event["event_uid"]] = event

    async def watch(self, handle):
        """独立于 Watch 的可靠流，断线重建时沿用该进程未提交的副本。"""
        while handle.alive():
            stream = handle.stub.MirrorQuota()
            try:
                async for message in stream:
                    self.receive(message)
                    await stream.write(message.identity)
            except (grpc.RpcError, ValueError):
                if handle.alive() and not handle.stopping:
                    logger.warning("额度确认流中断 account_id={}", self.binding.account_id)
            finally:
                stream.cancel()
            await asyncio.sleep(0.2)

    async def recover(self, process):
        """退出和停止收流后调用。补写失败保留副本，重建账户前必须再次成功补写。"""
        if process.returncode is None:
            raise RuntimeError("账户尚未退出，禁止补写额度")
        if not self.pending and not self.warnings:
            return
        deltas = [
            {key.name: value for key, value in row.ListFields()}
            for buckets in self.pending.values()
            for row in buckets.values()
        ]
        events = [event for rows in self.warnings.values() for event in rows.values()]
        await native_call(_core.control_recover, database_path(), deltas, events, clock_now_iso())
        self.pending.clear()
        self.warnings.clear()

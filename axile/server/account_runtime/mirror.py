"""额度放行前的同步确认。只在账户进程确认退出后补写内存副本。"""

from __future__ import annotations

import asyncio
import json
import threading
from dataclasses import dataclass, field
from uuid import uuid4

import grpc
from loguru import logger

from axile.executor.algorithms.utils.clock import clock_now_iso, clock_now_ms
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

    def end_stream(self) -> None:
        """账户资源释放后让当前 RPC 正常返回。"""
        if self._stream is not None:
            self._connected.clear()
            self._stream[2].set()

    async def _exchange(self, message):
        assert self._stream is not None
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

    def __call__(self, session_id, deltas=(), warning=None, *, opened=None, committed=(), closed=False):
        """没有匹配的 ACK 时，Rust dispatch 不会进入渠道调用。"""
        if threading.get_ident() == self.thread:
            raise RuntimeError("额度确认不能阻塞账户事件循环")
        message = pb.QuotaMessage(
            identity=pb.QuotaAck(
                account_id=self.binding.account_id, instance_id=self.binding.instance_id, session_id=session_id
            ),
            deltas=[pb.QuotaDelta(**row) for row in deltas],
            opened=opened,
            committed=dict(committed),
            closed=closed,
            warning_event_json=json.dumps(warning, allow_nan=False).encode() if warning else None,
        )
        future = asyncio.run_coroutine_threadsafe(self._confirm(message), self.loop)
        try:
            future.result(timeout=5)
        except Exception as exc:
            future.cancel()
            raise RuntimeError("主进程未确认额度") from exc


@dataclass
class SessionDeposit:
    """单个额度会话尚未提交的事实。"""

    metadata: dict
    deltas: dict = field(default_factory=dict)
    warnings: dict = field(default_factory=dict)


class QuotaMirror:
    """主进程按原有 delta_uid 保管累计水位。内存副本无法覆盖父子同时崩溃。"""

    def __init__(self, binding):
        self.binding = binding
        self.sessions: dict[str, SessionDeposit] = {}

    def active_sessions(self):
        """提供实时监控的会话身份。"""
        return [session.metadata for session in self.sessions.values()]

    def receive(self, message):
        """在同一事件循环完成保管后才允许写 ACK。"""
        identity = message.identity
        session = identity.session_id
        if (identity.account_id, identity.instance_id) != (self.binding.account_id, self.binding.instance_id):
            raise ValueError("额度账户或实例不匹配")
        opened = message.HasField("opened")
        if (
            not session
            or not identity.epoch
            or not identity.sequence
            or sum((opened, message.closed, bool(message.deltas))) != 1
        ):
            raise ValueError("额度消息身份或水位无效")
        if opened:
            metadata = message.opened
            row = {
                **{field.name: value for field, value in metadata.ListFields()},
                "instance_id": session,
                "account_id": identity.account_id,
                "status": "active",
                "finished_at_ms": None,
            }
            if not all((metadata.execution_id, metadata.context_kind, metadata.source, metadata.timezone)):
                raise ValueError("额度会话身份无效")
            row["started_at_ms"] = metadata.started_at_ms
            existing = self.sessions.setdefault(session, SessionDeposit(row))
            if existing.metadata != row:
                raise ValueError("额度会话身份已变化")
            return
        if message.closed:
            deposit = self.sessions.get(session)
            if deposit and any(row.delta_count > message.committed.get(uid, 0) for uid, row in deposit.deltas.items()):
                raise ValueError("额度会话尚有未提交水位")
            self.sessions.pop(session, None)
            return
        deposit = self.sessions.get(session)
        if deposit is None:
            raise ValueError("额度会话尚未登记")
        if any(
            row.account_id != identity.account_id
            or row.execution_id != deposit.metadata["execution_id"]
            or not row.delta_uid.startswith(f"{row.execution_id}:{session}:")
            for row in message.deltas
        ):
            raise ValueError("额度增量不属于当前会话")
        buckets = deposit.deltas
        for row in message.deltas:
            old = buckets.get(row.delta_uid)
            if old is None or old.delta_count < row.delta_count:
                buckets[row.delta_uid] = row
        if message.HasField("warning_event_json"):
            event = json.loads(message.warning_event_json)
            if event["account_id"] != identity.account_id:
                raise ValueError("额度预警账户不匹配")
            deposit.warnings[event["event_uid"]] = event

    async def watch(self, handle):
        """独立于 Watch 的可靠流，断线重建时沿用该进程未提交的副本。"""
        from axile.server.quota_stream import monitor

        while handle.alive():
            stream = handle.stub.MirrorQuota()
            try:
                async for message in stream:
                    self.receive(message)
                    await stream.write(message.identity)
                    monitor.changed.set()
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
        if not self.sessions:
            return
        deltas = [
            {key.name: value for key, value in row.ListFields()}
            for deposit in self.sessions.values()
            for row in deposit.deltas.values()
        ]
        events = [event for deposit in self.sessions.values() for event in deposit.warnings.values()]
        now = clock_now_ms()
        sessions = [{**deposit.metadata, "finished_at_ms": now} for deposit in self.sessions.values()]
        await native_call(_core.control_recover, database_path(), deltas, events, clock_now_iso(), sessions)
        self.sessions.clear()

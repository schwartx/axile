"""按账户复用已认证的本机进程。只管理进程身份、通道和资源寿命。"""

from __future__ import annotations

import asyncio
import json
import secrets
import sys
from contextlib import suppress
from dataclasses import dataclass, field
from functools import cache
from pathlib import Path

import grpc
from loguru import logger

from axile.channels.rebalance_signal import SIGNAL_CHANNEL
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.account_pb2_grpc import AccountServiceStub
from axile.server.account_runtime.catalog import configure_source, share_catalog
from axile.server.account_runtime.mirror import QuotaMirror
from axile.server.account_runtime.transport import OPTIONS, PROTOCOL_VERSION, Busy
from axile.server.account_runtime.watch import watch
from axile.server.connection_runtime import Latest, register_session
from axile.server.connection_state import (
    AccountConnectionUnavailable,
    ConnectionBinding,
    connection_config_key,
    end_connection_instance,
)
from axile.server.core.db import database_path
from axile.server.db.models.base import now_str
from axile.server.execution_trace import TraceCollector, trace_environment
from axile.server.repositories import get_account_snapshot


@dataclass
class AccountProcess:
    """一个已完成握手的实例。退出后不再复用原有 channel。"""

    process: asyncio.subprocess.Process
    channel: grpc.aio.Channel
    stub: AccountServiceStub
    binding: ConnectionBinding
    mirror: QuotaMirror
    streams: list[asyncio.Task] = field(default_factory=list)
    stopped: asyncio.Task = field(init=False)
    latest: Latest = field(init=False, repr=False)
    trace: TraceCollector = field(init=False)
    stopping: bool = False
    recovery: asyncio.Task | None = None
    source: tuple[str, str, str] | None = None

    @property
    def instance_id(self):
        """用于拒绝旧实例状态。"""
        return self.binding.instance_id

    def alive(self):
        """只表示进程存活，不推断交易就绪。"""
        return self.process.returncode is None


async def _reap(handle):
    code = await handle.process.wait()
    for stream in handle.streams:
        stream.cancel()
    await asyncio.gather(*handle.streams, return_exceptions=True)
    await handle.trace.close()
    await handle.channel.close()
    handle.process.stdin.close()
    try:
        await handle.mirror.recover(handle.process)
    except Exception:
        logger.exception("额度恢复未完成，阻止账户重建 account_id={}", handle.binding.account_id)
    from axile.server.account_runtime.recovery import recover_interrupted
    from axile.server.execution.receipts import sync_account_live

    await recover_interrupted(handle.binding.account_id)
    await sync_account_live(handle.binding.account_id)
    error = ChildProcessError(f"账户进程异常退出 ({code})") if code not in (0, 75) else None
    await asyncio.to_thread(end_connection_instance, handle.binding, str(error or "账户进程已停止"), error)


async def _bootstrap(account_id, config_key, process, unix_socket):
    token = secrets.token_urlsafe(32)
    hello = {"token": token, "database": str(Path(database_path()).resolve(strict=True))}
    if unix_socket:
        hello["socket"] = "unix:" + str(Path.cwd() / f"account-{process.pid}.sock")
    process.stdin.write(json.dumps(hello).encode() + b"\n")
    await process.stdin.drain()
    line = await process.stdout.readline()
    if not line:
        raise ChildProcessError("账户进程启动失败，请检查数据库、插件或账户占用")
    port, instance = line.decode("ascii").split()
    credentials = grpc.composite_channel_credentials(
        grpc.local_channel_credentials(
            grpc.LocalConnectionType.UDS if unix_socket else grpc.LocalConnectionType.LOCAL_TCP
        ),
        grpc.access_token_call_credentials(token),
    )
    channel = grpc.aio.secure_channel(hello.get("socket") or f"127.0.0.1:{int(port)}", credentials, options=OPTIONS)
    try:
        stub = AccountServiceStub(channel)
        response = await stub.Identify(pb.Empty(), timeout=5, wait_for_ready=True)
        if (response.protocol, response.account_id, response.instance_id, response.config_key) != (
            PROTOCOL_VERSION,
            account_id,
            instance,
            config_key,
        ):
            raise ChildProcessError("账户启动握手身份不匹配")
        binding = ConnectionBinding(account_id, config_key, instance, response.manually_disconnected)
        return AccountProcess(process, channel, stub, binding, QuotaMirror(binding))
    except BaseException:
        await channel.close()
        raise


class AccountSupervisor:
    """同一账户的创建与退出串行。可达性和交易准入分别由 RPC 和账户判定。"""

    unix_socket = False
    process_module = "axile.server.account_runtime.process"

    def __init__(self, *streams):
        self.processes: dict[int, AccountProcess] = {}
        self._locks = {}
        self._streams = streams
        self._closed = False

    def lifecycle(self, account_id: int) -> asyncio.Lock:
        """同一账户的创建、配置对齐和退出共用生命周期锁。"""
        return self._locks.setdefault(account_id, asyncio.Lock())

    async def get(self, account_id: int, *, wait: bool = True) -> AccountProcess:
        """按需创建，配置变更时先确认旧实例退出。"""
        if account_id <= 0:
            raise LookupError("账户不存在")
        if self._closed:
            raise RuntimeError("账户主管已关闭")
        if account_id in self.processes:
            account = await get_account_snapshot(account_id)
            if current := self.current(account):
                return current
        lock = self.lifecycle(account_id)
        if not wait and lock.locked():
            raise Busy("账户进程正在启动或切换")
        async with lock:
            return await self.get_locked(account_id)

    def current(self, account) -> AccountProcess | None:
        """只复用仍存活且与当前配置一致的实例，不等待配置对齐。"""
        if self._closed or not account or account.archived_at or account.trade_channel == SIGNAL_CHANNEL:
            return None
        process = self.processes.get(account.id)
        if not process or process.stopping or not process.alive():
            return None
        key = connection_config_key(account.trade_channel, account.account_config)
        return process if process.binding.config_key == key else None

    async def get_locked(self, account_id: int) -> AccountProcess:
        """复用调用方持有的生命周期锁。"""
        if self._closed:
            raise RuntimeError("账户主管已关闭")
        account = await get_account_snapshot(account_id)
        if current := self.current(account):
            return current
        if account is None or account.archived_at:
            await self.stop_locked(account_id)
            raise LookupError("账户不存在")
        if account.trade_channel == SIGNAL_CHANNEL:
            raise ValueError("调仓信号账户没有交易进程")
        key = connection_config_key(account.trade_channel, account.account_config)
        await self.stop_locked(account_id)
        return await self._start(account_id, key)

    async def _start(self, account_id, key):
        process = await asyncio.create_subprocess_exec(
            sys.executable,
            "-m",
            self.process_module,
            "--account-id",
            str(account_id),
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            env=trace_environment(),
        )
        try:
            async with asyncio.timeout(15):
                handle = await _bootstrap(account_id, key, process, self.unix_socket)
        except BaseException:
            assert process.stdin is not None
            process.stdin.close()
            if process.returncode is None:
                with suppress(ProcessLookupError):
                    process.kill()
            await process.wait()
            raise
        handle.trace = TraceCollector(process.pid)
        handle.latest = Latest(handle)
        register_session(handle.latest)
        self.processes[account_id] = handle
        handle.stopped = asyncio.create_task(_reap(handle))
        handle.recovery = asyncio.create_task(self._recover(handle))
        handle.streams.append(asyncio.create_task(handle.mirror.watch(handle)))
        handle.streams.extend(asyncio.create_task(stream(handle)) for stream in self._streams)
        return handle

    async def _recover(self, old):
        account_id = old.binding.account_id
        try:
            await asyncio.shield(old.stopped)
            if old.process.returncode != 75:
                return
            async with self.lifecycle(account_id):
                if self._closed or self.processes.get(account_id) is not old:
                    return
                account = await get_account_snapshot(account_id)
                if not account or account.archived_at or not account.is_started:
                    return
                key = connection_config_key(account.trade_channel, account.account_config)
                if key != old.binding.config_key:
                    return
                await self.stop_locked(account_id)
                handle = await self._start(account_id, key)
                configure_source(handle, True, now_str())
            if not handle.binding.manually_disconnected:
                await handle.stub.Connect(pb.ConnectRequest(), timeout=None)
        except Exception:
            logger.exception("账户进程恢复失败 account_id={}", account_id)

    async def stop(self, account_id: int):
        """有在途任务时由账户拒绝主动关闭。"""
        async with self.lifecycle(account_id):
            await self.stop_locked(account_id)

    async def stop_locked(self, account_id: int):
        """调用方已持有该账户的生命周期锁。"""
        handle = self.processes.get(account_id)
        if not handle:
            return
        if handle.alive():
            try:
                await handle.stub.Shutdown(pb.Empty(), timeout=3)
            except grpc.aio.AioRpcError:
                if handle.alive() and not self._closed:
                    raise
            handle.stopping = True
            assert handle.process.stdin is not None
            handle.process.stdin.close()
        try:
            await asyncio.wait_for(asyncio.shield(handle.stopped), 20)
        except TimeoutError:
            if handle.alive():
                handle.process.kill()
            await asyncio.shield(handle.stopped)
        await handle.mirror.recover(handle.process)
        del self.processes[account_id]

    async def shutdown(self):
        """停止受理，等待所有正在创建或退出的账户回收。"""
        self._closed = True
        await asyncio.gather(*(self.stop(key) for key in tuple(self._locks)))

    async def __aenter__(self):
        """绑定当前 asyncio 循环。"""
        return self

    async def __aexit__(self, *exc):
        """回收全部账户。"""
        await self.shutdown()


@cache
def get_supervisor() -> AccountSupervisor:
    """HTTP 与调度器共用同一个进程主管。"""
    return AccountSupervisor(watch, share_catalog)


def existing(account) -> AccountProcess:
    """读操作只复用当前配置对应的进程。SDK 就绪性由账户在调用前核验。"""
    process = get_supervisor().current(account)
    if not process:
        raise AccountConnectionUnavailable("账户尚未连接或会话未就绪，请先连接账户")
    return process

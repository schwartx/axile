"""按账户复用已认证的本机进程。只管理进程身份、通道和资源寿命。"""

from __future__ import annotations

import asyncio
import json
import secrets
import sys
from collections import defaultdict
from contextlib import suppress
from dataclasses import dataclass, field
from functools import cache
from pathlib import Path

import grpc
from loguru import logger

from axile.executor.algorithms.utils.clock import clock_async_sleep
from axile.server._native import _core
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.account_pb2_grpc import AccountServiceStub
from axile.server.account_runtime.catalog import share_catalog
from axile.server.account_runtime.mirror import recover_quota, watch_quota
from axile.server.account_runtime.transport import OPTIONS, PROTOCOL_VERSION, Busy
from axile.server.account_runtime.watch import WatchStream
from axile.server.connection_state import (
    AccountConnectionUnavailable,
    ConnectionBinding,
    connection_config_key,
    end_connection_instance,
)
from axile.server.core.db import database_path
from axile.server.execution_trace import collect_process, trace_environment


@dataclass
class AccountProcess:
    """一个已完成握手的实例。退出后不再复用原有 channel。"""

    process: asyncio.subprocess.Process
    channel: grpc.aio.Channel
    stub: AccountServiceStub
    binding: ConnectionBinding
    mirror: _core.QuotaMirror
    watch: WatchStream = field(default_factory=WatchStream, init=False)
    streams: list[asyncio.Task] = field(default_factory=list)
    stopped: asyncio.Task = field(init=False)
    stopping: bool = False
    recovery: asyncio.Task | None = None
    source: str | None = None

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
    await asyncio.to_thread(collect_process, handle.process.pid)
    await handle.channel.close()
    handle.process.stdin.close()
    try:
        await recover_quota(handle)
    except Exception:
        logger.exception("额度恢复未完成，阻止账户重建 account_id={}", handle.binding.account_id)
    from axile.server.account_runtime.recovery import recover_interrupted

    await recover_interrupted(handle.binding.account_id)
    error = ChildProcessError(f"账户进程异常退出 ({code})") if code != 0 else None
    await asyncio.to_thread(end_connection_instance, handle.binding, str(error or "账户进程已停止"), error)


async def _bootstrap(account_id, process, unix_socket, diagnostic):
    token = secrets.token_urlsafe(32)
    hello: dict[str, str | bool] = {"token": token, "database": str(Path(database_path()).resolve(strict=True))}
    if diagnostic:
        hello["diagnostic"] = True
    socket = "unix:" + str(Path.cwd() / f"account-{process.pid}.sock") if unix_socket else None
    if socket:
        hello["socket"] = socket
    process.stdin.write(json.dumps(hello).encode() + b"\n")
    await process.stdin.drain()
    line = await process.stdout.readline()
    if not line:
        raise ChildProcessError("账户进程启动失败，请检查数据库、插件或账户占用")
    if line == b"missing\n":
        raise LookupError("账户不存在或已归档")
    port, instance, config_key = line.decode("ascii").split()
    credentials = grpc.composite_channel_credentials(
        grpc.local_channel_credentials(
            grpc.LocalConnectionType.UDS if unix_socket else grpc.LocalConnectionType.LOCAL_TCP
        ),
        grpc.access_token_call_credentials(token),
    )
    # UDS 默认把转义后的文件路径当作 HTTP/2 主机名，tonic 会拒绝该请求。
    options = OPTIONS + (("grpc.default_authority", "localhost"),) if unix_socket else OPTIONS
    channel = grpc.aio.secure_channel(socket or f"127.0.0.1:{int(port)}", credentials, options=options)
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
        binding = ConnectionBinding(account_id, config_key, instance)
        return AccountProcess(process, channel, stub, binding, _core.QuotaMirror(account_id, instance))
    except BaseException:
        await channel.close()
        raise


class AccountSupervisor:
    """同一账户的创建与退出串行。可达性和交易准入分别由 RPC 和账户判定。"""

    unix_socket = False
    process_module = "axile.server.account_runtime.process"

    def __init__(self, *streams):
        self.processes: dict[int, AccountProcess] = {}
        self.listeners = set()
        self._locks: defaultdict[int, asyncio.Lock] = defaultdict(asyncio.Lock)
        self._streams = streams
        self.analysis = None
        self._closed = False
        self.diagnostic = False
        self._retries: dict[int, asyncio.Task] = {}

    def lifecycle(self, account_id: int) -> asyncio.Lock:
        """同一账户的创建与退出共用生命周期锁。"""
        return self._locks[account_id]

    def _require_open(self):
        if self._closed:
            raise RuntimeError("账户主管已关闭")

    async def get(self, account_id: int, *, wait: bool = True) -> AccountProcess:
        """按需创建，存活实例直接复用。"""
        if account_id <= 0:
            raise LookupError("账户不存在")
        self._require_open()
        if current := self.current(account_id):
            return current
        lock = self.lifecycle(account_id)
        if not wait and lock.locked():
            raise Busy("账户进程正在启动或切换")
        async with lock:
            return await self.get_locked(account_id)

    def current(self, account_id: int) -> AccountProcess | None:
        """仅检查进程寿命；账户进程自行核对配置和实例身份。"""
        process = self.processes.get(account_id)
        return process if not self._closed and process and process.alive() and not process.stopping else None

    async def get_locked(self, account_id: int) -> AccountProcess:
        """复用调用方持有的生命周期锁。"""
        if current := self.current(account_id):
            return current
        if account_id in self.processes:
            await self.stop_locked(account_id)
        self._require_open()
        return await self._start(account_id)

    async def _start(self, account_id):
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
                handle = await _bootstrap(account_id, process, self.unix_socket, self.diagnostic)
        except BaseException:
            assert process.stdin is not None
            process.stdin.close()
            if process.returncode is None:
                with suppress(ProcessLookupError):
                    process.kill()
            await process.wait()
            raise
        self.processes[account_id] = handle
        handle.stopped = asyncio.create_task(_reap(handle))
        handle.stopped.add_done_callback(self._notify)
        self._require_open()  # 握手期间可能已关闭，保留句柄供 shutdown 回收。
        self._notify()
        handle.recovery = asyncio.create_task(self._recover(handle))
        handle.streams.append(asyncio.create_task(watch_quota(handle)))
        handle.streams.append(asyncio.create_task(handle.watch.run(handle, self.analysis)))
        handle.streams.extend(asyncio.create_task(stream(handle)) for stream in self._streams)
        return handle

    def _notify(self, _task=None):
        for notify in self.listeners:
            notify()

    async def _recover(self, old):
        await asyncio.shield(old.stopped)
        if not old.stopping and not self._closed and not self.diagnostic:
            await clock_async_sleep(1)
            await self.ensure_resident(old.binding.account_id)

    async def ensure_resident(self, account_id: int):
        """首次创建失败时在后台重试，已提交的账户无需再次创建。"""
        try:
            async with self.lifecycle(account_id):
                if self._retries.get(account_id) is asyncio.current_task():
                    del self._retries[account_id]
                await self.get_locked(account_id)
        except LookupError:
            return
        except Exception:
            if not self._closed and account_id not in self._retries:
                logger.exception("账户进程启动失败，稍后重试 account_id={}", account_id)
                self._retries[account_id] = asyncio.create_task(self._retry(account_id))

    async def _retry(self, account_id):
        await clock_async_sleep(5)
        await self.ensure_resident(account_id)

    async def stop(self, account_id: int):
        """有在途任务时由账户拒绝主动关闭。"""
        async with self.lifecycle(account_id):
            await self.stop_locked(account_id)

    async def restart(self, account_id: int, instance_id: str):
        """用户明确要求强制重启。只回收确认过的实例，不等待卡住的业务 RPC。"""
        async with self.lifecycle(account_id):
            handle = self.current(account_id)
            if handle is None or handle.instance_id != instance_id:
                raise Busy("账户进程已切换，请刷新连接详情")
            handle.stopping = True
            with suppress(ProcessLookupError):
                handle.process.kill()
            await self.get_locked(account_id)

    async def stop_locked(self, account_id: int, *, retired: bool = False):
        """已提交归档或删除时，即使有查询在途也通过父管道通知子进程收尾。"""
        if retry := self._retries.pop(account_id, None):
            retry.cancel()
        handle = self.processes.get(account_id)
        if not handle:
            return
        if handle.alive() and not handle.stopping:
            try:
                await handle.stub.Shutdown(pb.Empty(), timeout=3)
            except grpc.aio.AioRpcError as exc:
                if handle.alive() and not self._closed and not (retired and exc.code() == grpc.StatusCode.ABORTED):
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
        await recover_quota(handle)
        del self.processes[account_id]
        if handle.recovery and handle.recovery is not asyncio.current_task():
            handle.recovery.cancel()

    async def shutdown(self):
        """停止受理，等待所有正在创建或退出的账户回收。"""
        self._closed = True
        for task in self._retries.values():
            task.cancel()
        await asyncio.gather(*self._retries.values(), return_exceptions=True)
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
    return AccountSupervisor(share_catalog)


def existing(account) -> AccountProcess:
    """读操作只复用当前配置对应的进程。SDK 就绪性由账户在调用前核验。"""
    process = get_supervisor().current(account.id)
    if not process or process.binding.config_key != connection_config_key(account.broker_type, account.account_config):
        raise AccountConnectionUnavailable("账户尚未连接或会话未就绪，请先连接账户")
    return process

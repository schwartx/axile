"""主进程的业务回调。进程、通道、生命周期锁和重建顺序由原生主管持有。"""

from __future__ import annotations

import asyncio
import secrets
import sys
from contextlib import asynccontextmanager
from functools import cache
from pathlib import Path
from types import SimpleNamespace

from loguru import logger

from axile.executor.algorithms.utils.clock import clock_now_iso, clock_now_ms
from axile.server._native import _core
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.catalog import share_catalog
from axile.server.account_runtime.changes import background
from axile.server.account_runtime.transport import PROTOCOL_VERSION
from axile.server.connection_state import (
    AccountConnectionUnavailable,
    ConnectionBinding,
    connection_config_key,
    end_connection_instance,
)
from axile.server.core.db import database_path
from axile.server.execution_trace import collect_process, trace_environment
from axile.server.native_store import native_call


class Channel:
    """普通调用按协议编解码，自定义回放调用直接传字节。"""

    def __init__(self, native):
        self.native = native

    def unary_unary(self, path, response=None):
        """同一个调用始终绑定原账户实例。"""

        async def invoke(request, *, timeout=None):
            payload = request.SerializeToString() if response else request
            data = await self.native.unary(path, payload, timeout)
            return response.FromString(data) if response else data

        return invoke


class AccountProcess:
    """账户实例在 Python 业务层的视图。"""

    def __init__(self, native):
        self.native = native
        self.binding = ConnectionBinding(*native.identity)
        self.instance_id = self.binding.instance_id
        self.mirror = native.mirror
        self.channel = Channel(native)
        service = pb.DESCRIPTOR.services_by_name["AccountService"]
        self.stub = SimpleNamespace(
            **{
                method.name: self.channel.unary_unary(
                    f"/{service.full_name}/{method.name}", getattr(pb, method.output_type.name)
                )
                for method in service.methods
                if not method.client_streaming
            }
        )
        self.source = None
        self.tasks = []

    def alive(self):
        """实例存活与交易就绪分别判断。"""
        return self.native.alive()


class AccountSupervisor(_core.AccountSupervisor):
    """为原生主管提供启动配置、提交事件和退出后的业务收尾。"""

    unix_socket = False
    process_module = "axile.server.account_runtime.process"
    diagnostic = False
    analysis = None

    def __init__(self):
        self.listeners = set()

    def _options(self):
        return {
            "executable": sys.executable,
            "module": self.process_module,
            "env": trace_environment(),
            "database": str(Path(database_path()).resolve(strict=True)),
            "token": secrets.token_urlsafe(32),
            "protocol": PROTOCOL_VERSION,
            "unix_socket": self.unix_socket,
            "diagnostic": self.diagnostic,
        }

    def _notify(self):
        for notify in self.listeners:
            notify()

    def _failed(self, account_id, error):
        logger.opt(exception=error).error("账户进程启动或回收失败 account_id={}", account_id)

    async def _events(self, handle):
        from axile.server.quota_stream import monitor

        while True:
            for source in await handle.native.events():
                if source == "quota":
                    monitor.changed.set()
                elif source == "quota_disconnected":
                    if self.current(handle.binding.account_id) is handle:
                        logger.warning("额度确认流中断 account_id={}", handle.binding.account_id)
                else:
                    background(handle.binding.account_id, source, self.analysis)

    async def _attach(self, native):
        handle = AccountProcess(native)
        handle.tasks = [asyncio.create_task(self._events(handle)), asyncio.create_task(share_catalog(handle))]
        return handle

    async def _reap(self, handle, code):
        from axile.server.account_runtime.recovery import recover_interrupted

        for task in handle.tasks:
            task.cancel()
        await asyncio.gather(*handle.tasks, return_exceptions=True)
        await asyncio.to_thread(collect_process, handle.native.pid)
        await native_call(handle.mirror.recover, database_path(), clock_now_ms(), clock_now_iso())
        await recover_interrupted(handle.binding.account_id)
        error = ChildProcessError(f"账户进程异常退出 ({code})") if code != 0 else None
        await asyncio.to_thread(end_connection_instance, handle.binding, str(error or "账户进程已停止"), error)

    @asynccontextmanager
    async def lifecycle(self, account_id):
        """归档、删除和复制与原生进程切换共用同一把锁。"""
        lease = await self._lock(account_id)
        try:
            yield
        finally:
            lease.release()

    async def stop(self, account_id):
        """主动关闭允许账户因有在途操作而拒绝。"""
        async with self.lifecycle(account_id):
            await self.stop_locked(account_id)

    async def __aenter__(self):
        """在服务生命周期内共享主管。"""
        return self

    async def __aexit__(self, *exc):
        """等待正在创建和回收的账户。"""
        await self.shutdown()


@cache
def get_supervisor() -> AccountSupervisor:
    """HTTP 与调度器共用同一个进程主管。"""
    return AccountSupervisor()


def existing(account) -> AccountProcess:
    """读操作只复用当前配置对应的进程。SDK 就绪性由账户在调用前核验。"""
    process = get_supervisor().current(account.id)
    if not process or process.binding.config_key != connection_config_key(account.broker_type, account.account_config):
        raise AccountConnectionUnavailable("账户尚未连接或会话未就绪，请先连接账户")
    return process

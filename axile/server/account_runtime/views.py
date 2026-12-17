"""主进程共享只读投影。订阅者只读取本地视图，不各自订阅账户。"""

from __future__ import annotations

import asyncio
import json
from dataclasses import asdict

import grpc

from axile.executor.algorithms.utils.clock import clock_now_ms
from axile.executor.connection_state import ConnectionObservation
from axile.executor.instrument_catalog import InstrumentCatalog
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.catalog import share_catalog, source_query
from axile.server.connection_runtime import matches_session, observe_session, register_session
from axile.server.execution.live import live_hub
from axile.server.orders_live import consume_orders_snapshot


def _orders(binding, update):
    if update.unavailable or clock_now_ms() - update.sampled_at_ms > 5000:
        return
    frame = {"binding": asdict(binding), "generation": update.generation}
    if update.HasField("snapshot"):
        frame["snapshot"] = order_snapshot(binding, update.snapshot)
    else:
        frame["heartbeat"] = True
    consume_orders_snapshot(frame)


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


class AccountView:
    """按各自采样时间维护连接、进度、委托、估值和额度。"""

    def __init__(self, process):
        self.process = process
        self.request_equity = False
        self.stream = None
        self.connection = pb.Connection()
        self.execution = pb.Progress()
        self.equity = pb.Equity()
        self.quota = None
        self.revision = 0
        register_session(process.binding, process.alive)

    def _execution(self, progress):
        from axile.server.execution.registry import get_execution_task_state, get_queued_execution_id

        key = get_queued_execution_id(self.process.binding.account_id)
        if key and key != progress.execution_id:
            queued = get_execution_task_state(key)
            if queued:
                progress.pending_execution_id = key
                progress.pending_kind = queued.execution_kind.value
        previous = self.execution
        self.execution = progress
        account_id = self.process.binding.account_id
        if not progress.execution_id:
            if previous.execution_id:
                live_hub.clear_live_account(account_id)
            return
        if not progress.status or clock_now_ms() - progress.sampled_at_ms > 5000:
            return
        if (progress.execution_id, progress.status, progress.pending_execution_id) != (
            previous.execution_id,
            previous.status,
            previous.pending_execution_id,
        ):
            live_hub.publish_slots(
                account_id=account_id,
                execution_id=progress.execution_id,
                kind=progress.kind,
                status=progress.status.lower(),
                phase=progress.phase,
                pending_execution_id=progress.pending_execution_id or None,
                pending_kind=progress.pending_kind or None,
            )
        live_hub.consume_progress(
            self.process.binding,
            {
                "execution_id": progress.execution_id,
                "phase": progress.phase,
                "changed_at": progress.changed_at,
                "version": self.revision,
            },
        )

    def receive(self, frame):
        """拒绝迟到帧。首帧必须带完整状态；只有新鲜的分区可为现有 SSE 续期。"""
        binding = self.process.binding
        if frame.instance_id != binding.instance_id or not matches_session(binding):
            return
        if frame.revision <= self.revision and not frame.reset:
            return
        self.revision = frame.revision
        if frame.HasField("connection") and clock_now_ms() - frame.connection.sampled_at_ms <= 5000:
            self.connection = frame.connection
            raw = json.loads(self.connection.snapshot_json) if self.connection.snapshot_json else {}
            session = raw.get("session")
            observe_session(
                binding,
                self.connection.sequence,
                ConnectionObservation(**session) if session else None,
                progress=raw.get("progress"),
            )
        if frame.HasField("orders"):
            _orders(binding, frame.orders)
        if frame.HasField("execution"):
            self._execution(frame.execution)
        if frame.HasField("equity"):
            self.equity = frame.equity
        if frame.HasField("quota"):
            data = json.loads(frame.quota.control_json) if frame.quota.HasField("control_json") else None
            self.quota = data, frame.quota.sampled_at_ms

    async def watch(self):
        """每次 gRPC 重连自动重新获取各分区的完整首帧。"""
        while self.process.alive():
            self.stream = self.process.stub.Watch(pb.WatchRequest(equity=self.request_equity))
            try:
                async for frame in self.stream:
                    self.receive(frame)
            except asyncio.CancelledError:
                if asyncio.current_task().cancelling():
                    raise
                continue
            except grpc.aio.AioRpcError:
                pass
            finally:
                self.stream.cancel()
            await asyncio.sleep(0.5)

    def subscribe_equity(self, enabled):
        """只有全账户权益需求改变时才刷新一次订阅。"""
        if enabled != self.request_equity:
            self.request_equity = enabled
            self.equity.Clear()
            if self.stream is not None:
                self.stream.cancel()

    def estimate(self):
        """过期或失联时不展示旧估值。"""
        if self.process.alive() and self.equity.estimate_json and clock_now_ms() - self.equity.sampled_at_ms < 3000:
            return json.loads(self.equity.estimate_json)
        return None


class Views:
    """共享目录与投影随主服务创建，不依赖订阅者。"""

    def __init__(self):
        self.accounts: dict[int, AccountView] = {}
        self.catalog = InstrumentCatalog()
        self.equity_ids = set()
        self.priorities = {}

    def configure(self, process, enabled, last_execution):
        """启停或实际执行只调整来源顺序，不打断进行中的补齐。"""
        key = process.binding.account_id
        recent = max(self.priorities.get(key, (False, ""))[1], last_execution.replace(" ", "T"))
        self.priorities[key] = enabled, recent
        if process.source:
            source, channel, epoch = process.source
            self.catalog.register(
                source,
                source_query(process, epoch, asyncio.get_running_loop()),
                channel=channel,
                enabled=enabled,
                last_execution=recent,
            )

    async def watch(self, process):
        """账户生命周期内只有一个主进程读者。"""
        view = AccountView(process)
        self.accounts[process.binding.account_id] = view
        view.subscribe_equity(process.binding.account_id in self.equity_ids)
        await view.watch()

    async def share(self, process):
        """流失联只重建目录来源，不重发交易 RPC。"""
        while process.alive():
            try:
                await share_catalog(self.catalog, process, self.priorities)
            except grpc.aio.AioRpcError:
                pass
            await asyncio.sleep(0.5)


def set_equity_accounts(account_ids: set[int]):
    """多个浏览器共用同一账户估值采样。"""
    from axile.server.account_runtime.host import get_host

    views = get_host().views
    for key in views.equity_ids ^ account_ids:
        if view := views.accounts.get(key):
            view.subscribe_equity(key in account_ids)
    views.equity_ids = account_ids


def equity_samples(account_ids: set[int]):
    """只读本地新鲜估值。"""
    from axile.server.account_runtime.host import get_host

    accounts = get_host().views.accounts
    return {key: accounts[key].estimate() if key in accounts else None for key in account_ids}

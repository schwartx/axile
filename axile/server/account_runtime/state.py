"""同一账户的连接观察、当前阶段与按分区发布的只读状态。"""

from __future__ import annotations

import asyncio
import json
import threading
from dataclasses import asdict, replace

from loguru import logger

from axile.executor.algorithms.utils.clock import clock_now_ms
from axile.executor.connection_state import ConnectionObservation
from axile.server.account_orders_runtime import _cancellation_failures, public_order
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime import providers
from axile.server.connection_state import ConnectionBinding, record_connection_observation
from axile.server.db.models import now_str
from axile.server.execution.live import PHASE_ORDER


def encode(value) -> bytes:
    """保留现有公开 JSON 的整数、可选字段及原始时间精度。"""
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode()


def orders_message(snapshot, instance_id, generation):
    """序列化已公开的委托行；版本与完整性来自 Ledger。"""
    return pb.Orders(
        instance_id=f"{instance_id}:{generation}",
        generation=generation,
        version=snapshot["version"],
        complete=snapshot["complete"],
        error=snapshot.get("error"),
        sampled_at=snapshot.get("sampled_at") or "",
        active_json=[encode(row) for row in snapshot["data"]],
        resolved_json=[encode(row) for row in snapshot["resolved"]],
        cancel_failures_json=[encode(row) for row in snapshot.get("cancel_failures", [])],
    )


class AccountState:
    """连接和阶段变化唤醒同一组读者。慢流只记最后交付的版本。"""

    def __init__(self, binding: ConnectionBinding):
        self.binding = binding
        self._lock = threading.RLock()
        self._sequence = 0
        self._latest: ConnectionObservation | None = None
        self._progress: dict[str, object] | None = None
        self._session: ConnectionObservation | None = None
        self._last_success_at: str | None = None
        self._last_failure: dict[str, object] | None = None
        self.loop = asyncio.get_running_loop()
        self.changed = asyncio.Event()
        self.progress = pb.Progress()
        self.revision = 0
        self.orders = pb.OrderUpdate(unavailable=True)
        self.order_key = None
        self.quota = pb.Quota()
        self.equity = pb.Equity()
        self.equity_readers = 0
        self._published = asyncio.Event()

    def observe(self, observation: ConnectionObservation) -> None:
        """序列化观察来源；同一观察回放不刷新确认时间。"""
        with self._lock:
            if observation.kind == "progress":
                self._sequence += 1
                self._progress = observation.progress
                self.loop.call_soon_threadsafe(self.changed.set)
                return
            if observation == self._latest:
                return
            self._sequence += 1
            self._latest = observation
            if observation.kind == "session":
                self._session = observation
            elif (
                observation.status in {"error", "recovering"}
                and self._session is not None
                and self._session.status in {"ok", "recovering"}
            ):
                self._session = observation
            if observation.kind == "access" and observation.status == "ok":
                self._last_success_at = observation.observed_at
            if observation.status in {"error", "cooldown"}:
                self._last_failure = {
                    key: value for key, value in asdict(observation).items() if key not in {"status", "kind"}
                }
            sequence = self._sequence
            history = {"last_success_at": self._last_success_at, "last_failure": self._last_failure}
        if observation.kind == "session":
            record_connection_observation(self.binding, sequence, observation, history=history)
        self.loop.call_soon_threadsafe(self.changed.set)

    def observe_session(self, observation: ConnectionObservation) -> None:
        """宿主在准备与核对完成后上报会话状态，独立于 SDK 的单次访问结果。"""
        self.observe(replace(observation, kind="session"))

    @property
    def needs_reconciliation(self) -> bool:
        """原生连接故障恢复后仍需一次真实核对，成功回调不能直接恢复会话就绪。"""
        with self._lock:
            return self._session is not None and self._session.status in {"error", "recovering"}

    def begin(self, execution_id, kind):
        """新的执行拥有独立的阶段身份。"""
        self.progress = pb.Progress(
            execution_id=execution_id,
            phase="triggered",
            changed_at=now_str(),
            status="QUEUED",
            kind=kind.value,
        )
        self.changed.set()

    def report(self, execution_id, phase):
        """从渠道线程投递阶段，所有写操作在账户事件循环内排序。"""
        self.loop.call_soon_threadsafe(self._advance, execution_id, phase)

    def _advance(self, execution_id, phase):
        if execution_id != self.progress.execution_id or phase not in PHASE_ORDER:
            return
        if PHASE_ORDER.index(phase) > PHASE_ORDER.index(self.progress.phase):
            self.progress.phase = phase
            self.progress.changed_at = now_str()
            self.changed.set()

    def finish(self, execution_id):
        """清空已结束的进度，拒绝其迟到回调。"""
        if self.progress.execution_id == execution_id:
            self.progress.Clear()
            self.progress.changed_at = now_str()
            self.changed.set()

    def connection(self, runtime):
        """单次访问成功不改变会话的核对结论。"""
        with self._lock:
            session = self._session
            sequence = self._sequence
            progress = self._progress
        status = "disconnected" if runtime.disconnected else session.status if session else "unknown"
        return pb.Connection(
            status=status,
            ready=runtime.ready,
            manually_disconnected=runtime.disconnected,
            needs_reconciliation=self.needs_reconciliation or bool(runtime.unresolved_orders),
            trading_day=str(getattr(runtime.executor, "_trading_day", "") or ""),
            sequence=sequence,
            session=pb.ConnectionSession(
                status=session.status,
                observed_at=session.observed_at,
                message=session.message,
                label=session.label,
                kind=session.kind,
                error_json=encode(session.error) if session.error is not None else None,
                presentation_json=encode(session.presentation) if session.presentation is not None else None,
            )
            if session
            else None,
            progress_json=encode(progress) if progress is not None else None,
            sampled_at_ms=clock_now_ms(),
        )

    def _orders(self, runtime):
        executor = runtime.executor
        if executor is None or runtime.disconnected:
            self.order_key = None
            return pb.OrderUpdate(sampled_at_ms=clock_now_ms(), unavailable=True, generation=runtime.generation)
        tracked = list(getattr(executor, "_manual_cancel_observations", {}))
        failures = _cancellation_failures(executor, tracked, persist=False)
        book = executor.account_orders
        key = runtime.generation, book.ledger.order_snapshot_version, failures
        if key != self.order_key:
            data = book.snapshot()
            data["data"] = [public_order(o) for o in data["data"]]
            data["resolved"] = [public_order(o) for o in data["resolved"]]
            data["cancel_failures"] = failures
            snapshot = orders_message(data, self.binding.instance_id, runtime.generation)
            self.orders = pb.OrderUpdate(generation=runtime.generation, version=data["version"], snapshot=snapshot)
            self.order_key = runtime.generation, data["version"], failures
        self.orders.sampled_at_ms = clock_now_ms()
        return self.orders

    def _observations(self, runtime):
        try:
            quota = providers.snapshot(runtime.account_id)
            self.quota = pb.Quota(sampled_at_ms=clock_now_ms(), control_json=encode(quota) if quota else None)
        except Exception:
            logger.exception("账户额度采样失败")
        try:
            estimate = getattr(runtime.executor, "estimate_equity", None)
            equity = estimate(subscribed=bool(self.equity_readers)) if estimate and runtime.ready else None
            self.equity = pb.Equity(sampled_at_ms=clock_now_ms(), estimate_json=encode(equity) if equity else None)
        except Exception:
            logger.exception("账户权益采样失败")

    async def publish(self, runtime):
        """全账户一份采样。委托仅在版本或撤单反馈变化时复制。"""
        next_observation = 0
        while True:
            self.changed.clear()
            if self.loop.time() >= next_observation:
                await asyncio.to_thread(self._observations, runtime)
                next_observation = self.loop.time() + 1
            try:
                self.orders = self._orders(runtime)
            except Exception:
                self.order_key = None
                self.orders = pb.OrderUpdate(unavailable=True, generation=runtime.generation)
                logger.exception("委托快照读取失败")
            self.revision += 1
            self._published.set()
            self._published = asyncio.Event()
            try:
                await asyncio.wait_for(self.changed.wait(), max(0.001, next_observation - self.loop.time()))
            except TimeoutError:
                pass

    def _execution_frame(self, runtime):
        from axile.server.account_runtime.execution import request_kind

        frame = pb.Progress()
        frame.CopyFrom(self.progress)
        if runtime.pending:
            frame.pending_execution_id = runtime.pending.execution_id
            frame.pending_kind = request_kind(runtime.pending).value
        frame.sampled_at_ms = clock_now_ms()
        return frame

    async def watch(self, runtime, equity):
        """首帧及跳过更新后的帧均携带最新状态，心跳只确认实际重采样的分区。"""
        if equity:
            self.equity_readers += 1
        revision = 0
        orders = quota = estimate = None
        try:
            while True:
                if revision == self.revision:
                    await self._published.wait()
                frame = pb.AccountUpdate(
                    instance_id=self.binding.instance_id, revision=self.revision, reset=not revision
                )
                revision = self.revision
                frame.connection.CopyFrom(self.connection(runtime))
                frame.execution.CopyFrom(self._execution_frame(runtime))
                if orders is not self.orders:
                    orders = self.orders
                    frame.orders.CopyFrom(orders)
                else:
                    frame.orders.sampled_at_ms = self.orders.sampled_at_ms
                    frame.orders.generation = self.orders.generation
                    frame.orders.version = self.orders.version
                    frame.orders.unavailable = self.orders.unavailable
                if quota is not self.quota:
                    quota = self.quota
                    frame.quota.CopyFrom(quota)
                if equity and estimate is not self.equity:
                    estimate = self.equity
                    frame.equity.CopyFrom(estimate)
                yield frame
        finally:
            if equity:
                self.equity_readers -= 1

"""账户风控：品种限制与账户共享的渠道额度。"""

from __future__ import annotations

import threading
from collections import OrderedDict
from contextlib import contextmanager
from uuid import uuid4

from loguru import logger

from axile.executor.algorithms.utils.clock import clock_monotonic, clock_now_iso, clock_now_ms
from axile.executor.quota import Quota, account_control_scope, quota_wait_budget
from axile.server._native import _core, _trading
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime import providers
from axile.server.account_runtime.mirror import QuotaStream
from axile.server.core.db import database_path
from axile.server.native_store import native_call


class Risk:
    """执行、目录、人工操作和后台维护共享账户额度。"""

    def __init__(self, binding, resource_lock, retire, wake):
        self.stream = QuotaStream(binding)
        self._resource_lock = resource_lock
        self._retire = retire
        self._wake = wake
        self.native = _trading.Risk()
        self._lock = threading.RLock()
        self._submissions = OrderedDict()
        self._rejections = {}
        self.primary = None
        self._idle = None
        self._users = 0
        self._due = 0

    def track(self, order_id, guard):
        """报单按柜台委托号关联，撤单由柜台原路带回各自的请求上下文。"""
        attempts = guard.audit_attempts(order_id)
        with self._lock:
            self._submissions[order_id] = attempts
            if len(self._submissions) > 512:
                self._submissions.popitem(last=False)

    def outcome(self, order_id, result, metadata=None, *, attempts=None):
        """只更新原请求的诊断。会话已结束或滚动记录过期时仍可保存拒绝。"""
        if attempts is None:
            with self._lock:
                attempts = self._submissions.pop(order_id, None)
        if not attempts or result is None:
            return
        session, records = attempts
        guard = session()
        for index, original in records.items():
            event = guard.update_event_outcome(index, outcome=result, metadata=metadata) if guard else None
            if result != "broker_rejected":
                continue
            if event is None:
                event = original
                event["outcome"] = result
                event["metadata"].update(metadata or {})
            with self._lock:
                self._rejections[event["event_uid"]] = event
        if result == "broker_rejected":
            self._wake()

    def _save_rejections(self):
        # 柜台线程只提交回报，已有维护循环负责写入，退出时排空。
        with self._lock:
            events = list(self._rejections.values())
        if events:
            _core.control_update_event_outcomes(database_path(), events)
            with self._lock:
                for event in events:
                    uid = event["event_uid"]
                    if self._rejections.get(uid) is event:
                        del self._rejections[uid]
            providers.rejected(events[-1])

    def interrupt(self):
        """断开连接时撤销未使用的额度许可，唤醒所有在途请求。"""
        self.native.interrupt()
        for event in tuple(self.native.signals.values()):
            event.set()

    @staticmethod
    def symbols(config, clear):
        """清仓只解除调仓品种限制，仍然受额度与下单检查约束。"""
        return ([], []) if clear else (list(config.forbidden_symbols or ()), list(config.risk_symbols or ()))

    def open(self, account, execution_id, *, operation=None, primary=True, checkpoint=None):
        """仅在首次装入或额度窗口切换时从存储恢复历史。"""
        guard = Quota(
            account_id=account.id,
            execution_id=execution_id,
            channel=account.trade_channel,
            policy=_core.resolve_control_policy(account.account_control_preset, account.account_control_override),
            context_kind="execution" if operation is None else "account_operation",
            source=operation or "algorithm",
            termination_checkpoint=checkpoint,
            counter_mirror=self.stream,
        )
        with self._lock:
            active = self.primary
            if primary and active is not None:
                raise RuntimeError("上一额度会话尚未提交")
            _core.control_open(
                database_path(),
                guard,
                clock_now_ms(),
                self.native,
                active.instance_id if active else None,
            )
            guard.bind(self.native)
            try:
                guard.counter_mirror(
                    guard.instance_id,
                    opened=pb.QuotaSession(
                        execution_id=guard.execution_id,
                        context_kind=guard.context_kind,
                        source=guard.source,
                        timezone=guard.policy.timezone,
                        started_at_ms=guard.started_at_ms,
                    ),
                )
            except RuntimeError:
                # 未确认的会话可能已由主进程保管，先回收实例才能继续交易。
                self._retire()
                raise
            if primary:
                self.primary = guard
                providers.register(guard)
        return guard

    @contextmanager
    def operation(self, account, source):
        """连接和查询仅借用额度，不参与交易生命周期。"""
        with self._resource_lock:
            guard = self.open(account, uuid4().hex, operation=source)
        try:
            yield guard
        finally:
            with self._resource_lock:
                self.finish()

    def finish(self):
        """调用方持有资源锁。提交失败时保留交易结果，禁止继续复用本实例。"""
        try:
            close_session(self.primary)
        except Exception:
            self._retire()
            logger.exception("账户会话提交失败，暂停新请求并保留原交易结果")
        finally:
            self.primary = None
            self._wake()

    @contextmanager
    def orders(self, account, *, cancel: bool):
        """调用者持有账户资源锁，与交易收尾互斥。借用会话只刷诊断，不结束交易。"""
        source = "manual_cancel" if cancel else "order_query"
        active = self.primary
        guard = active or self.open(account, f"orders-{uuid4().hex}", operation=source, primary=False)
        try:
            with (
                account_control_scope(guard, source=source),
                quota_wait_budget(clock_monotonic() + 20),
            ):
                yield
        finally:
            if active is None:
                close_session(guard)
            else:
                flush(guard, close=False)

    @contextmanager
    def catalog(self, account, checkpoint):
        """目录查询独立审计和提交，不切换交易线程的额度会话。"""
        guard = self.open(
            account,
            f"catalog-{uuid4().hex}",
            operation="instrument_catalog",
            primary=False,
        )
        guard.termination_checkpoint = lambda _symbol: checkpoint()
        try:
            with account_control_scope(guard):
                yield
        finally:
            close_session(guard)

    @contextmanager
    def background(self, account):
        """没有上层请求的渠道维护操作按批提交。"""
        with self._lock:
            if self._idle is None:
                self._idle = self.open(
                    account,
                    uuid4().hex,
                    operation="resident",
                    primary=False,
                )
                self._due = clock_monotonic() + 30
            self._users += 1
        try:
            yield self._idle
        finally:
            with self._lock:
                self._users -= 1
                if not self._users:
                    self._wake()

    def close(self):
        """释放当前会话的额度记录，保留账户累计用量。"""
        self.interrupt()
        with self._lock:
            self._submissions.clear()
        try:
            close_session(self.primary)
        finally:
            self.primary = None
            self.flush_idle(force=True)
            self._save_rejections()

    async def maintain(self):
        """收到拒绝立即写入；空闲额度到期才提交。"""
        try:
            if self._rejections:
                await native_call(self._save_rejections)
            with self._lock:
                if not self._idle or self._users:
                    return None
                if self._due > clock_monotonic():
                    return self._due
            await native_call(self.flush_idle)
        except Exception:
            logger.exception("后台额度提交失败，停止受理新请求")
            self._retire()
        return None

    def flush_idle(self, force=False):
        """批次使用完毕才提交，避免截断并行回调。"""
        with self._lock:
            if not self._idle or self._users or (not force and clock_monotonic() < self._due):
                return
            guard, self._idle = self._idle, None
        close_session(guard)


def flush(guard: Quota, *, close: bool):
    """借用执行会话只保存诊断。提交回执来自同一批实际写入的累计桶。"""
    watermarks, error = _core.control_flush(database_path(), guard, clock_now_ms(), clock_now_iso(), close)
    if error:
        logger.error("额度已保存，预警等待重试: {}", error)
        return None
    return watermarks


def close_session(guard: Quota | None):
    """存储提交成功后才清除对应水位，失联时由主进程按原键补写。"""
    if guard is None:
        return
    guard.termination_checkpoint = None
    try:
        committed = flush(guard, close=True)
    except BaseException:
        providers.finish(guard, committed=False)
        raise
    providers.finish(guard, committed=True)
    if committed is not None:
        try:
            guard.counter_mirror(guard.instance_id, committed=committed, closed=True)
        except RuntimeError:
            logger.exception("提交回执未获确认，账户退出后核对原始增量")

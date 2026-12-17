"""复用当前 Executor 的 Rust Quota，业务会话只拥有本次审计增量。"""

from __future__ import annotations

import threading
from contextlib import contextmanager
from uuid import uuid4

from loguru import logger

from axile.executor.algorithms.utils.clock import clock_monotonic, clock_now_iso, clock_now_ms
from axile.executor.quota import Quota, account_control_scope, quota_wait_budget
from axile.server._native import _core
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime import providers
from axile.server.core.db import database_path


class ResidentQuota:
    """执行、目录、人工操作和后台维护共享一个原生账本。"""

    def __init__(self, runtime, executor):
        self.runtime = runtime
        self.executor = executor
        self._lock = threading.RLock()
        self._idle = None
        self._users = 0
        self._due = 0

    def open(self, account, execution_id, *, context_kind="execution", source="algorithm", register_monitor=True):
        """仅在首次装入或额度窗口切换时从存储恢复历史。"""
        guard = Quota(
            account_id=account.id,
            execution_id=execution_id,
            channel=account.trade_channel,
            policy=_core.resolve_control_policy(account.account_control_preset, account.account_control_override),
            context_kind=context_kind,
            source=source,
            counter_mirror=self.runtime.quota,
        )
        with self._lock:
            active = providers.active_control(account.id)
            _core.control_open(
                database_path(), guard, clock_now_ms(), self.executor.ledger, active.instance_id if active else None
            )
            guard.bind(self.executor.account_orders)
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
                self.runtime.retired = True
                raise
            if register_monitor:
                providers.register(guard)
            else:
                providers.observe_outcomes(guard)
        return guard

    @contextmanager
    def operation(self, account, source):
        """连接和查询仅借用额度，不参与交易生命周期。"""
        with self.runtime.resource_lock:
            if self.executor.get_control_session() is not None:
                raise RuntimeError("上一额度会话尚未提交")
            guard = self.open(account, uuid4().hex, context_kind="account_operation", source=source)
            self.executor.set_control_session(guard)
        try:
            yield
        finally:
            with self.runtime.resource_lock:
                self.finish()

    def finish(self):
        """调用方持有资源锁。提交失败时保留交易结果，禁止继续复用本实例。"""
        try:
            close_session(self.executor.get_control_session())
        except Exception:
            self.runtime.retired = True
            logger.exception("账户会话提交失败，暂停新请求并保留原交易结果")
        finally:
            self.executor.set_control_session(None)
            state = self.runtime.state
            state.loop.call_soon_threadsafe(state.changed.set)

    @contextmanager
    def orders(self, account, *, cancel: bool):
        """调用者持有账户资源锁，与交易收尾互斥。借用会话只刷诊断，不结束交易。"""
        source = "manual_cancel" if cancel else "order_query"
        active = self.executor.get_control_session()
        guard = active or self.open(
            account, f"orders-{uuid4().hex}", register_monitor=False, context_kind="account_operation", source=source
        )
        try:
            with account_control_scope(self.executor, guard, source=source), quota_wait_budget(clock_monotonic() + 20):
                yield
        finally:
            if active is None:
                close_session(guard)
            else:
                flush(guard, close=False)

    @contextmanager
    def catalog(self, checkpoint):
        """目录查询独立审计和提交，不切换交易线程的额度会话。"""
        guard = self.open(
            self.runtime.account,
            f"catalog-{uuid4().hex}",
            register_monitor=False,
            context_kind="account_operation",
            source="instrument_catalog",
        )
        guard.set_termination_checkpoint(lambda _symbol: checkpoint())
        try:
            yield guard
        finally:
            close_session(guard)

    @contextmanager
    def background(self):
        """没有上层请求的渠道维护操作按批提交。"""
        with self._lock:
            if self._idle is None:
                self._idle = self.open(
                    self.runtime.account,
                    uuid4().hex,
                    context_kind="account_operation",
                    source="resident",
                    register_monitor=False,
                )
                self._due = clock_monotonic() + 30
            self._users += 1
        try:
            yield self._idle
        finally:
            with self._lock:
                self._users -= 1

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

"""复用当前 Executor 的 Rust Quota，业务会话只拥有本次审计增量。"""

from __future__ import annotations

import threading
from contextlib import contextmanager
from uuid import uuid4

from loguru import logger

from axile.executor.abstract_executor.base import AbstractExecutor
from axile.executor.algorithms.utils.clock import clock_monotonic, clock_now_iso, clock_now_ms
from axile.executor.quota import Quota
from axile.executor.termination import ExecutionTerminationController
from axile.server._native import _core
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime import providers
from axile.server.core.db import database_path
from axile.server.db.models.account import AccountSnapshot


class ResidentQuota:
    """执行、目录、人工操作和后台维护共享一个原生账本。"""

    def __init__(self, runtime, executor):
        self.runtime = runtime
        self.port = executor.account_orders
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
                database_path(), guard, clock_now_ms(), self.port.ledger, active.instance_id if active else None
            )
            guard.bind(self.port)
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
    with providers.operation_lock(guard):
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


def _close_executor(executor: object | None) -> None:
    """清理请求级状态并释放缓存执行器。"""
    if executor is None:
        return
    monitor = getattr(executor, "_connection_monitor", None)
    if monitor is not None:
        monitor.close()
    finalize_error = None
    try:
        _finalize_executor(executor)
        executor.resident_quota.flush_idle(force=True)
    except Exception as exc:
        finalize_error = exc
    try:
        stop = getattr(executor, "stop", None)
        close = getattr(executor, "close", None)
        if callable(stop):
            stop()
        elif callable(close):
            close()
    except Exception:
        if finalize_error is not None:
            logger.opt(exception=finalize_error).warning("运行时收尾失败，连接释放也失败")
        raise
    if finalize_error is not None:
        raise finalize_error


def _prepare_executor(
    *,
    executor: object,
    account: AccountSnapshot,
    execution_id: str | None,
    algorithm: str | None = None,
    trigger_source: str | None = None,
    termination_controller: ExecutionTerminationController | None = None,
    context_kind: str = "execution",
    source: str = "algorithm",
) -> None:
    """
    为当前请求准备执行器的执行上下文与账户控制运行时。

    Parameters
    ----------
    executor : object
        当前请求要执行的执行器实例。
    account : Account
        关联账户对象。
    execution_id : str | None
        当前执行标识。
    """
    if execution_id and context_kind == "execution" and isinstance(executor, AbstractExecutor):
        executor.ledger.prepare_execution(execution_id)
    set_context = getattr(executor, "set_execution_context", None)
    if callable(set_context):
        set_context(
            execution_id=execution_id if context_kind == "execution" else None,
            account_id=account.id,
            algorithm=algorithm,
            trigger_source=trigger_source,
        )

    guard = executor.get_control_session()
    if guard is None:
        guard = executor.resident_quota.open(account, execution_id, context_kind=context_kind, source=source)
    elif guard.execution_id != execution_id:
        raise RuntimeError("上一额度会话尚未提交")
    set_control_session = getattr(executor, "set_control_session", None)
    if callable(set_control_session):
        set_control_session(guard)

    set_termination_controller = getattr(executor, "set_termination_controller", None)
    if callable(set_termination_controller):
        set_termination_controller(termination_controller)

    prepare_execution_runtime = getattr(executor, "prepare_execution_runtime", None)
    if callable(prepare_execution_runtime):
        prepare_execution_runtime()


def _finalize_executor(executor: object | None, *, keep_control=False) -> None:
    """
    清理执行器上的运行时与账户控制残留状态。

    Parameters
    ----------
    executor : object | None
        当前需要清理的执行器实例；为空时忽略。

    Notes
    -----
    账户控制记录必须先落库，再清理执行器 runtime，否则这次请求
    期间累积的 guard 状态会在清理后丢失。
    """
    if executor is None:
        return

    # 先刷盘，再逐项解除绑定；刷盘或单个 setter 失败也必须清理其他请求状态。
    error: Exception | None = None
    try:
        getter = getattr(executor, "get_control_session", None)
        if getter is not None and not keep_control:
            close_session(getter())
    except Exception as exc:
        error = exc
    for setter_name in ("set_control_session", "set_termination_controller", "set_progress_observer"):
        if setter_name == "set_control_session" and keep_control:
            continue
        try:
            setter = getattr(executor, setter_name, None)
            if callable(setter):
                setter(None)
        except Exception as exc:
            error = error or exc
    try:
        set_context = getattr(executor, "set_execution_context", None)
        if callable(set_context):
            set_context(execution_id=None, account_id=None, algorithm=None, trigger_source=None)
    except Exception as exc:
        error = error or exc
    try:
        clear_execution_runtime = getattr(executor, "clear_execution_runtime", None)
        if callable(clear_execution_runtime):
            clear_execution_runtime()
    except Exception as exc:
        error = error or exc
    if error is not None:
        raise error

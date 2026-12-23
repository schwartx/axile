"""持续任务只管理单合约算法的生命周期，交易操作共用 ExecutionSession。"""

from __future__ import annotations

from collections.abc import Iterator
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import replace
from threading import Event, RLock, Thread
from typing import TYPE_CHECKING, cast

from axile.executor.abstract_executor.execution_runtime_host import _task_runtime
from axile.executor.algorithms.core.base import resolve_algorithm
from axile.executor.execution_runtime import ExecutionRuntime
from axile.executor.execution_session import ExecutionSession
from axile.executor.models.execution_result import AlgorithmResult
from axile.executor.order_cancellation import cancel_orders
from axile.executor.session_closed import COMMON_SESSION_CLOSED
from axile.executor.termination import ExecutionTerminated, ExecutionTerminationController
from axile.executor.termination_cleanup import termination_cleanup_scope

if TYPE_CHECKING:
    from axile.executor.abstract_executor.base import AbstractExecutor
    from axile.executor.account_control.guard import AccountControlGuard
    from axile.executor.execution_engine import _DispatchPlanningResult, _PreparedSymbolAlgorithm
    from axile.executor.models.unified_input import UnifiedStandardInput


CONTINUOUS_ACCEPTED = "COMMON.CONTINUOUS.ACCEPTED"


class ContinuousTask:
    """任务与回调共享同一执行上下文，独立于本轮调仓的截止时间。"""

    def __init__(self, task: _PreparedSymbolAlgorithm, runtime: ExecutionRuntime) -> None:
        self.runtime = runtime
        self.stop = Event()
        runtime.bindings.termination_controller = ExecutionTerminationController(cancel_event=self.stop)
        self.session = ExecutionSession(runtime.owner, task.symbol, runtime, task.audit_context)
        self.session.continuous = self
        self.name = task.algorithm_name
        self.initial = task.algorithm_input
        self.session.target_volume = self.initial.target_volume
        self.session.trade_rule = dict(self.initial.trade_rule)
        self.function = resolve_algorithm(self.name, self.session)
        self.thread = Thread(target=self._run, name=f"continuous-{task.symbol}", daemon=True)
        self.lock = RLock()
        self.changing = False
        self.revision = 0
        self.observed = ContextVar("observed_target", default=0)
        self.failure: str | None = None

    @contextmanager
    def scope(self) -> Iterator[None]:
        """让渠道调用读取任务自己的风控、终止和审计上下文。"""
        token = _task_runtime.set(self.runtime)
        try:
            yield
        finally:
            _task_runtime.reset(token)

    def _run(self) -> None:
        with self.scope():
            try:
                self.session.handle_termination_checkpoint()
                result = self.function(self.session, self.initial)
                if not result.success:
                    self.failure = result.error or str(result.status)
                    self.session.logger.error(f"持续算法返回失败: {self.failure}")
            except ExecutionTerminated:
                if not self.stop.is_set():
                    self.failure = "持续算法意外终止"
            except Exception as exc:
                self.failure = str(exc) or type(exc).__name__
                self.session.logger.exception("持续算法执行失败")
            finally:
                self.stop.set()
                try:
                    self.pause()
                except Exception:
                    self.session.logger.exception("持续算法撤单未核清")
                finally:
                    self.session.clear_callbacks()

    @contextmanager
    def submitting(self) -> Iterator[None]:
        """从目标版本检查到委托入账期间禁止切换目标。"""
        with self.lock, self.scope():
            self.session.handle_termination_checkpoint()
            if self.changing or self.observed.get() != self.revision:
                raise ValueError("目标已经更新，请重新读取目标后决策")
            yield

    def require_settled(self) -> None:
        """退出或换目标时，待确认的旧单阻止接管。"""
        pending = self.runtime.owner.account_orders.continuous_orders(self.session.symbol)
        if pending:
            raise RuntimeError(f"{self.session.symbol} 持续算法委托终态未确认: {[o.order_id for o in pending]}")

    def pause(self) -> None:
        """先停发再取在途委托。重算或退出时不重复撤单，核对期间允许回报进入。"""
        with self.lock:
            if self.changing:
                return
            self.changing = True
            pending = self.runtime.owner.account_orders.continuous_orders(self.session.symbol)
        with (
            self.scope(),
            termination_cleanup_scope(self.runtime, self.runtime.account_control_guard, self.session.symbol),
        ):
            cancel_orders(
                pending, cancel=self.runtime.owner.cancel_order, reconcile=self.session.reconcile_terminal_order
            )
        self.require_settled()

    def update(self, target: int | float) -> str:
        """核清旧单后原地更新，保留订阅与算法状态。"""
        with self.lock:
            self.session.handle_termination_checkpoint()
            if not self.changing:
                return "unchanged"
            self.session.target_volume = target
            self.revision += 1
            self.changing = False
        return "updated"


class ContinuousAlgorithms:
    """同一账户每个合约至多一个任务。"""

    def __init__(self, owner: AbstractExecutor) -> None:
        self.owner = owner
        self.tasks: dict[str, ContinuousTask] = {}
        self.guard: AccountControlGuard | None = None

    def reconcile(self, request: UnifiedStandardInput, planning: _DispatchPlanningResult | None = None) -> bool:
        """只保留配置相符的任务。休市可以保留窗口，清仓和风控优先。"""
        if not self.tasks:
            return False
        if planning is None:
            symbols = set(request.curr_target) | set(
                cast("list[str]", request.extra.get("portfolio_closed_symbols", []))
            )
            remove = {
                symbol
                for symbol, task in self.tasks.items()
                if task.stop.is_set()
                or symbol not in symbols
                or request.extra.get("close_all_positions")
                or request.matches_symbol_control(symbol, request.risk_symbols)
                or request.matches_symbol_control(symbol, request.forbidden_symbols)
            }
        else:
            keep = {row.symbol for row in planning.planning_failures if row.reason_code == COMMON_SESSION_CLOSED}
            for plan in planning.plans:
                task = self.tasks.get(plan.symbol)
                if (
                    plan.continuous
                    and task is not None
                    and not task.stop.is_set()
                    and task.name == plan.algorithm_name
                    and task.initial.params == plan.params
                    and task.session.trade_rule == plan.trade_rule
                ):
                    if task.session.target_volume != plan.final_target_volume:
                        task.pause()
                    keep.add(plan.symbol)
            remove = self.tasks.keys() - keep
        self.stop(remove)
        return bool(remove)

    def stop(self, symbols: set[str] | None = None) -> None:
        """先同时停发，再等待退出。未核清的任务保留至迟到的终态到达。"""
        tasks = [self.tasks[s] for s in self.tasks if symbols is None or s in symbols]
        for task in tasks:
            task.stop.set()
        for task in tasks:
            task.thread.join(timeout=5)
            if task.thread.is_alive():
                raise TimeoutError(f"{task.session.symbol} 持续算法未退出，禁止接管")
            task.require_settled()
            del self.tasks[task.session.symbol]

    def submit(self, task: _PreparedSymbolAlgorithm, runtime: ExecutionRuntime) -> AlgorithmResult:
        """交付完整目标，批次不等待算法结束。"""
        target = task.algorithm_input.target_volume
        running = self.tasks.get(task.symbol)
        if running is None:
            if self.guard is None:
                self.guard = runtime.account_control_guard
            bindings = replace(runtime.bindings, account_control_guard=self.guard, progress_observer=None)
            running = ContinuousTask(task, ExecutionRuntime(owner=self.owner, bindings=bindings))
            self.tasks[task.symbol] = running
            running.thread.start()
            action = "started"
        else:
            action = running.update(target)
        if running.failure:
            raise RuntimeError(running.failure)
        return AlgorithmResult(
            symbol=task.symbol,
            algorithm=task.algorithm_name,
            target_volume=target,
            sizing=task.sizing,
            reason_code=CONTINUOUS_ACCEPTED,
            outcome_reason="持续算法已接收目标",
            memory={"continuous": action},
        )

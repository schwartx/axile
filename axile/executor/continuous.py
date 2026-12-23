"""账户执行器按合约托管持续算法。"""

from __future__ import annotations

from collections.abc import Iterator
from contextlib import contextmanager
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
    from axile.executor.account_control.guard import AccountControlGuard
    from axile.executor.execution_engine import _PreparedSymbolAlgorithm
    from axile.executor.models.unified_input import UnifiedStandardInput


CONTINUOUS_ACCEPTED = "COMMON.CONTINUOUS.ACCEPTED"


class ContinuousTask(Thread):
    """一次启动只执行一份确定的合约目标。"""

    def __init__(self, task: _PreparedSymbolAlgorithm, runtime: ExecutionRuntime) -> None:
        super().__init__(name=f"continuous-{task.symbol}", daemon=True)
        self.stop = Event()
        self.lock = RLock()
        self.runtime = runtime
        runtime.bindings.termination_controller = ExecutionTerminationController(cancel_event=self.stop)
        self.session = ExecutionSession(runtime.owner, task.symbol, runtime, task.audit_context)
        self.session.continuous = self
        self.session.trade_rule = dict(task.algorithm_input.trade_rule)
        self.algorithm_name = task.algorithm_name
        self.input = task.algorithm_input
        self.function = resolve_algorithm(task.algorithm_name, self.session)
        self.failure: str | None = None

    @contextmanager
    def scope(self) -> Iterator[None]:
        """渠道与回调使用本任务的风控、终止和审计上下文。"""
        token = _task_runtime.set(self.runtime)
        try:
            yield
        finally:
            _task_runtime.reset(token)

    def run(self) -> None:
        """算法返回或被终止时，撤销本实例的余单并注销回调。"""
        with self.scope():
            try:
                self.session.handle_termination_checkpoint()
                result = self.function(self.session, self.input)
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
                    # 等待已通过检查的报单入账，再取撤单清单。撤单时允许回报进入。
                    with self.lock:
                        orders = self.runtime.owner.account_orders.continuous_orders(self.input.symbol)
                    with termination_cleanup_scope(self.runtime, self.runtime.account_control_guard, self.input.symbol):
                        cancel_orders(
                            orders,
                            cancel=self.runtime.owner.cancel_order,
                            reconcile=self.session.reconcile_terminal_order,
                        )
                except Exception:
                    self.session.logger.exception("持续算法撤单未核清")
                finally:
                    self.session.clear_callbacks()


class ContinuousAlgorithms:
    """每个合约至多一个任务，旧委托终态不明时禁止接管。"""

    def __init__(self) -> None:
        self.tasks: dict[str, ContinuousTask] = {}
        self.guard: AccountControlGuard | None = None

    def reconcile(self, request: UnifiedStandardInput) -> None:
        """即使休市也先处理移除、清仓和账户限制。"""
        if not self.tasks:
            return
        symbols = set(request.curr_target) | set(cast("list[str]", request.extra.get("portfolio_closed_symbols", [])))
        self.stop(
            {
                symbol
                for symbol, task in self.tasks.items()
                if task.stop.is_set()
                or symbol not in symbols
                or request.extra.get("close_all_positions")
                or request.matches_symbol_control(symbol, request.risk_symbols)
                or request.matches_symbol_control(symbol, request.forbidden_symbols)
            }
        )

    def retire_changed(self, tasks: list[_PreparedSymbolAlgorithm], failures: list[AlgorithmResult]) -> bool:
        """只比较算法和实际输入，批次号、当前持仓及估值变化不影响复用。"""
        if not self.tasks:
            return False
        closed = {row.symbol for row in failures if row.reason_code == COMMON_SESSION_CLOSED}
        targets = {task.symbol: (task.algorithm_name, task.algorithm_input) for task in tasks}
        removed = {
            symbol
            for symbol, task in self.tasks.items()
            if symbol not in closed and (task.stop.is_set() or targets.get(symbol) != (task.algorithm_name, task.input))
        }
        self.stop(removed)
        return bool(removed)

    def stop(self, symbols: set[str] | None = None) -> None:
        """先同时停发，再等待退出。未核清的任务保留至迟到的终态到达。"""
        tasks = list(self.tasks.values()) if symbols is None else [self.tasks[s] for s in symbols]
        for task in tasks:
            task.stop.set()
        for task in tasks:
            task.join(timeout=5)
            symbol = task.input.symbol
            if task.is_alive():
                raise TimeoutError(f"{symbol} 持续算法未退出，禁止接管")
            pending = task.runtime.owner.account_orders.continuous_orders(symbol)
            if pending:
                raise RuntimeError(f"{symbol} 持续算法委托终态未确认: {[o.order_id for o in pending]}")
            del self.tasks[symbol]

    def submit(self, task: _PreparedSymbolAlgorithm, runtime: ExecutionRuntime) -> AlgorithmResult:
        """输入相同直接复用，批次不等待算法结束。"""
        running = self.tasks.get(task.symbol)
        if running is None:
            if self.guard is None:
                self.guard = runtime.account_control_guard
            bindings = replace(runtime.bindings, account_control_guard=self.guard, progress_observer=None)
            running = ContinuousTask(task, ExecutionRuntime(owner=runtime.owner, bindings=bindings))
            running.start()
            self.tasks[task.symbol] = running
        if running.failure:
            raise RuntimeError(running.failure)
        return AlgorithmResult(
            symbol=task.symbol,
            algorithm=task.algorithm_name,
            target_volume=task.algorithm_input.target_volume,
            reason_code=CONTINUOUS_ACCEPTED,
            outcome_reason="持续算法已接收目标",
        )

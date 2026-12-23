"""账户执行器持有持续算法，调仓批次只交付目标。"""

from __future__ import annotations

from collections.abc import Callable, Iterator
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import replace
from threading import Event, RLock, Thread
from typing import TYPE_CHECKING, Any, cast, override

from axile.executor.abstract_executor.execution_runtime_host import _task_runtime
from axile.executor.algorithms.core.base import resolve_algorithm
from axile.executor.execution_runtime import ExecutionRuntime
from axile.executor.execution_session import ExecutionSession
from axile.executor.futures_order_intent import validate_futures_order
from axile.executor.models.execution_result import AlgorithmResult
from axile.executor.models.unified_order import TradeRecord, UnifiedOrder
from axile.executor.order_cancellation import cancel_orders
from axile.executor.session_closed import COMMON_SESSION_CLOSED
from axile.executor.termination import ExecutionTerminated, ExecutionTerminationController
from axile.executor.termination_cleanup import termination_cleanup_scope

if TYPE_CHECKING:
    from axile.executor.abstract_executor.base import AbstractExecutor
    from axile.executor.account_control.guard import AccountControlGuard
    from axile.executor.account_control.quota_state import AccountControlQuotaState
    from axile.executor.execution_engine import _DispatchPlanningResult, _PreparedSymbolAlgorithm
    from axile.executor.models.unified_input import UnifiedStandardInput


CONTINUOUS_ACCEPTED = "COMMON.CONTINUOUS.ACCEPTED"


class ContinuousSession(ExecutionSession):
    """同一实例串行交接目标和发送委托，回调与算法线程使用同一独立运行时。"""

    def __init__(self, owner: AbstractExecutor, task: _PreparedSymbolAlgorithm, runtime: ExecutionRuntime) -> None:
        super().__init__(owner, task.symbol, runtime, task.audit_context)
        self.runtime = runtime
        self.name = task.algorithm_name
        self.function = resolve_algorithm(self.name, self)
        self.initial = task.algorithm_input
        self.target_volume = self.initial.target_volume
        self.trade_rule = dict(self.initial.trade_rule)
        self.stop = Event()
        runtime.bindings.termination_controller = ExecutionTerminationController(cancel_event=self.stop)
        self.thread = Thread(target=self._run, name=f"continuous-{self.symbol}", daemon=True)
        self._lock = RLock()
        self._orders: dict[str, UnifiedOrder] = {}
        self._changing = False
        self._revision = 0
        self._observed = ContextVar("observed_target", default=0)
        self._callbacks: dict[tuple[str, Any], Callable] = {}
        self.failure: str | None = None

    @contextmanager
    def _scope(self) -> Iterator[None]:
        token = _task_runtime.set(self.runtime)
        try:
            yield
        finally:
            _task_runtime.reset(token)

    def _run(self) -> None:
        with self._scope():
            try:
                self.handle_termination_checkpoint()
                result = self.function(self, self.initial)
                if not result.success:
                    self.failure = result.error or str(result.status)
                    self.logger.error(f"持续算法返回失败: {self.failure}")
            except ExecutionTerminated:
                if not self.stop.is_set():
                    self.failure = "持续算法意外终止"
            except Exception as exc:
                self.failure = str(exc) or type(exc).__name__
                self.logger.exception("持续算法执行失败")
            finally:
                self.stop.set()
                try:
                    if not self._changing:
                        self.cancel_owned()
                except Exception:
                    self.logger.exception("持续算法撤单未核清")
                for kind, callback in list(self._callbacks):
                    self._unsubscribe(kind, callback)

    @override
    def get_target_volume(self) -> int | float:
        """记录当前决策所见的目标版本。"""
        with self._lock:
            self._observed.set(self._revision)
            return super().get_target_volume()

    def pause_for_change(self, target: int | float) -> None:
        """先禁止旧目标发单，撤单等待期间允许回报线程读取状态。"""
        with self._lock:
            if self._changing or self.target_volume == target:
                return
            self._changing = True
        try:
            self.cancel_owned()
        except Exception:
            self.stop.set()
            raise

    def update(self, target: int | float) -> str:
        """核清旧目标挂单后原地更新目标。"""
        self.pause_for_change(target)
        with self._lock:
            self.handle_termination_checkpoint()
            if not self._changing:
                return "unchanged"
            self.target_volume = target
            self._revision += 1
            self._changing = False
            self.runtime.get_execution_query_runtime().invalidate_all()
            return "updated"

    @override
    def get_pending_orders(self, *, timeout: float | None = None) -> list[UnifiedOrder]:
        # 柜台回报可能投递给其他批次，跨批次查询不能复用旧快照。
        self.runtime.get_execution_query_runtime().invalidate_orders(self.symbol)
        return super().get_pending_orders(timeout=timeout)

    @override
    def query_trades(self, order_id: str) -> list[TradeRecord]:
        self.runtime.get_execution_query_runtime().invalidate_trades(self.symbol, order_id)
        return super().query_trades(order_id)

    @override
    def place_order(self, direction, order_type, volume, price: float = 0, **kwargs) -> UnifiedOrder:
        """按最新目标版本发送，并保留订单归属。"""
        with self._lock, self._scope():
            self.handle_termination_checkpoint()
            if self._changing or self._observed.get() != self._revision:
                raise ValueError("目标已经更新，请重新读取目标后决策")
            if self.trade_rule.get("avoid_close_today"):
                offset = str(kwargs.get("offset_flag", kwargs.get("offset", "")))
                if not offset:
                    raise ValueError("锁今模式需要明确开平意图")
                validate_futures_order(
                    self.symbol,
                    direction,
                    volume,
                    self.get_account_assets(),
                    offset="open" if offset in {"open", "0"} else "close",
                    protect_today=True,
                )
            order = super().place_order(direction, order_type, volume, price, **kwargs)
            self._forget_terminal()
            if not order.is_completed():
                self._orders[order.order_id] = order
            return order

    def owns(self, order_id: str) -> bool:
        """判断委托是否属于当前实例。"""
        with self._lock:
            return order_id in self._orders

    def _forget_terminal(self) -> None:
        book = self._owner.account_orders
        self._orders = {
            key: order for key, order in self._orders.items() if book.terminal_order(self.symbol, key) is None
        }

    def require_terminal_orders(self) -> None:
        """退出只发一次撤单，迟到终态仍可解除接管阻断。"""
        self._forget_terminal()
        if self._orders:
            raise RuntimeError(f"{self.symbol} 持续算法委托终态未确认: {list(self._orders)}")

    def cancel_owned(self) -> None:
        """只撤本实例仍缺终态的委托。清理失败时保留归属，禁止交接。"""
        with self._lock:
            self._forget_terminal()
            pending = list(self._orders.values())
        if not pending:
            return
        with (
            self._scope(),
            termination_cleanup_scope(self.runtime, self.runtime.account_control_guard, self.symbol),
        ):
            cancel_orders(
                pending,
                cancel=self._owner.cancel_order,
                reconcile=self.reconcile_terminal_order,
            )
            with self._lock:
                self.require_terminal_orders()

    def _subscribe(self, kind: str, callback: Callable, **kwargs: Any) -> None:
        key = kind, callback
        if key in self._callbacks:
            return

        def invoke(value):
            if not self.stop.is_set() and value.symbol == self.symbol:
                with self._scope():
                    callback(value)

        self._callbacks[key] = invoke
        getattr(super(), f"register_{kind}_callback")(invoke, **kwargs)

    def _unsubscribe(self, kind: str, callback: Callable) -> None:
        wrapped = self._callbacks.pop((kind, callback), None)
        if wrapped is not None:
            getattr(super(), f"unregister_{kind}_callback")(wrapped)

    @override
    def register_order_callback(self, callback) -> None:
        self._subscribe("order", callback)

    @override
    def register_trade_callback(self, callback) -> None:
        self._subscribe("trade", callback)

    @override
    def register_price_callback(self, callback, *, bind_order_context=True) -> None:
        self._subscribe("price", callback, bind_order_context=bind_order_context)

    @override
    def unregister_order_callback(self, callback) -> None:
        self._unsubscribe("order", callback)

    @override
    def unregister_trade_callback(self, callback) -> None:
        self._unsubscribe("trade", callback)

    @override
    def unregister_price_callback(self, callback) -> None:
        self._unsubscribe("price", callback)


class ContinuousAlgorithms:
    """账户内每个合约只有一个持续算法，使用启动批次的审计和独立停止信号。"""

    def __init__(self, owner: AbstractExecutor) -> None:
        self.owner = owner
        self.tasks: dict[str, ContinuousSession] = {}
        self.guard: AccountControlGuard | None = None
        self.quota: AccountControlQuotaState | None = None

    def stop_excluded(self, request: UnifiedStandardInput) -> None:
        """即使正在休市，清仓、风险限制和移除合约也应立即停止。"""
        if not self.tasks:
            return
        closed = cast("list[str]", request.extra.get("portfolio_closed_symbols", []))
        self.stop(
            {
                symbol
                for symbol in self.tasks
                if request.extra.get("close_all_positions")
                or request.matches_symbol_control(symbol, request.risk_symbols)
                or request.matches_symbol_control(symbol, request.forbidden_symbols)
                or (symbol not in request.curr_target and symbol not in closed)
            }
        )

    def retire(self, planning: _DispatchPlanningResult) -> bool:
        """撤掉移除、配置变化和失败的实例；临时休市保留算法状态。"""
        if not self.tasks:
            return False
        keep = {row.symbol for row in planning.planning_failures if row.reason_code == COMMON_SESSION_CLOSED}
        for plan in planning.plans:
            session = self.tasks.get(plan.symbol)
            if (
                session is not None
                and plan.continuous
                and session.thread.is_alive()
                and not session.stop.is_set()
                and session.name == plan.algorithm_name
                and session.initial.params == plan.params
                and session.trade_rule == plan.trade_rule
            ):
                session.pause_for_change(plan.final_target_volume)
                keep.add(plan.symbol)
        removed = self.tasks.keys() - keep
        self.stop(removed)
        return bool(removed)

    def owns(self, order: UnifiedOrder) -> bool:
        """判断委托是否属于当前实例。"""
        session = self.tasks.get(order.symbol)
        return session is not None and session.owns(order.order_id)

    def stop(self, symbols: set[str] | None = None) -> None:
        """先同时阻止新增委托，再等待退出和撤单核对。"""
        sessions = [s for s in self.tasks.values() if symbols is None or s.symbol in symbols]
        for session in sessions:
            session.stop.set()
        for session in sessions:
            session.thread.join(timeout=5)
            if session.thread.is_alive():
                raise TimeoutError(f"{session.symbol} 持续算法未退出，禁止接管")
            session.require_terminal_orders()
            del self.tasks[session.symbol]

    def apply(self, task: _PreparedSymbolAlgorithm, runtime: ExecutionRuntime) -> AlgorithmResult:
        """交接目标，不等待策略结束。"""
        symbol = task.symbol
        target = task.algorithm_input.target_volume
        session = self.tasks.get(symbol)
        if session is None:
            if self.guard is None:
                self.guard = runtime.account_control_guard
            bindings = replace(runtime.bindings, account_control_guard=self.guard, progress_observer=None)
            session = ContinuousSession(self.owner, task, ExecutionRuntime(owner=self.owner, bindings=bindings))
            self.tasks[symbol] = session
            session.thread.start()
            action = "started"
        else:
            action = session.update(target)
        if session.failure:
            raise RuntimeError(session.failure)
        return AlgorithmResult(
            symbol=symbol,
            algorithm=task.algorithm_name,
            target_volume=target,
            sizing=task.sizing,
            reason_code=CONTINUOUS_ACCEPTED,
            outcome_reason="持续算法已接收目标",
            memory={"continuous": action},
        )

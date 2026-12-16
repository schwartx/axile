"""CTP/TQ 共用的平仓规则运行时，持仓与开平腿由常驻账本规划。"""

from __future__ import annotations

from dataclasses import replace
from typing import TYPE_CHECKING, Callable, cast

from axile.common.serialization import copy_data
from axile.domain.execution import ExecutionEventStatus, ExecutionEventType, ExecutionReasonFamily
from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.executor.algorithms.exceptions import execution_error_message
from axile.executor.termination import ExecutionTerminated
from axile.executor.algorithms.utils.outcome import TARGET_NOT_REACHED, summarize_outcome
from axile.executor.futures_close_policy import FuturesClosePolicy
from axile.executor.models.execution_result import AlgorithmResult, ExecutionStatus
from axile.executor.models.unified_account_assets import UnifiedAccountAssets
from axile.executor.models.unified_order import OrderDirection
from axile.server._native import _simulation

if TYPE_CHECKING:
    from axile.executor.algorithms.core.base import AlgorithmInput, ExecutorProtocol
    from axile.executor.execution_session import ExecutionSession
    from axile.server._native._simulation import AccountLedger


class FuturesCloseRuntimeMixin:
    """按本轮固定的品种规则执行账本生成的开平腿。"""

    ledger: AccountLedger

    def run_futures_position_algorithm(
        self,
        session: ExecutionSession,
        algorithm_input: AlgorithmInput,
        algorithm: Callable[[ExecutorProtocol, AlgorithmInput], AlgorithmResult],
    ) -> AlgorithmResult | None:
        """共享层顺序执行实际开平腿，算法只控制每腿的报价、切片和成交等待。"""
        symbol, target = session.symbol, algorithm_input.target_volume
        clear = algorithm_input.trade_rule.get("close_all_positions") is True
        protect = algorithm_input.trade_rule.get("avoid_close_today") is True
        if not (clear or protect):
            return None
        executor = cast("ExecutorProtocol", session)
        start = self.ledger.start_futures(symbol, target, clear)
        results: list[AlgorithmResult] = []
        final_net, reached, leg = self.ledger.futures_step(symbol, False)
        query_error = None
        while leg is not None:
            session.handle_termination_checkpoint()
            buy, offset, leg_target = leg
            direction = OrderDirection.BUY if buy else OrderDirection.SELL
            session.futures_order = (direction, offset, protect)
            try:
                result = algorithm(executor, replace(algorithm_input, target_volume=leg_target))
            finally:
                session.futures_order = None
            results.append(result)
            if not result.success:
                break
            try:
                if session.get_pending_orders():
                    raise ValueError("挂单尚未收敛，停止后续下单")
                final_net, reached, leg = self.ledger.futures_step(symbol, True)
            except (ExecutionTerminated, MemoryError):
                raise
            except Exception as exc:
                if getattr(exc, "requires_session_recovery", False):
                    raise
                query_error = execution_error_message(exc, "开平持仓查询")
                break
        if not results:
            results.append(algorithm(executor, algorithm_input))
        last = results[-1]
        try:
            assets = executor.get_account_assets()
            final_net, reached, _ = self.ledger.futures_step(symbol, False)
        except (ExecutionTerminated, MemoryError):
            raise
        except Exception as exc:
            if getattr(exc, "requires_session_recovery", False):
                raise
            assets = UnifiedAccountAssets.unavailable()
            final_net, reached = float("nan"), False
            query_error = query_error or execution_error_message(exc, "最终持仓查询")
        orders = [order for result in results for order in result.orders]
        trades = [trade for result in results for trade in result.trades]
        blocked = last.status == ExecutionStatus.BLOCKED and not query_error
        error = last.error or query_error or (None if reached else "多空持仓尚未达到执行目标")
        reason_code = last.reason_code
        if not reached and reason_code == TARGET_NOT_REACHED:
            reason_code = "FUTURES.POSITION.NOT_REACHED"
        summary = summarize_outcome(
            start,
            final_net,
            target,
            orders,
            trades,
            explicit_error=None if blocked else error,
            explicit_blocked_error=last.error if blocked else None,
            target_reached=reached,
            error_reason_code=reason_code,
            error_reason_family=last.reason_family,
            blocked_reason_code=last.reason_code,
            blocked_reason_family=last.reason_family,
        )
        return copy_data(
            last,
            update={
                **summary,
                "orders": orders,
                "trades": trades,
                "account_assets": assets,
                "target_volume": target,
                "memory": {key: value for result in results for key, value in result.memory.items()},
            },
        )

    def _plan_futures_close(
        self, symbol: str, direction: OrderDirection, volume: float, exchange: str
    ) -> list[tuple[float, dict[str, object]]]:
        policy = getattr(self, "_futures_close_policy", None) or FuturesClosePolicy()
        product, priority, source, legs = self.ledger.plan_close(
            symbol, direction == OrderDirection.SELL, volume, exchange, policy.overrides, policy.fallback
        )
        decision: dict[str, object] = {
            "mode": policy.mode,
            "product": product,
            "priority": priority,
            "source": source,
            "preset_version": _simulation.PRESET_VERSION,
        }
        if source == "exchange":
            decision["reason"] = "交易所决定平仓顺序" if product else "非普通期货合约"
        plan: list[tuple[float, dict[str, object]]] = [(qty, {"offset_flag": offset}) for qty, offset in legs]
        decision.update(
            symbol=symbol,
            exchange=exchange,
            observed_at=clock_now_iso(),
            legs=[{"volume": quantity, **extra} for quantity, extra in plan],
        )
        runtime_getter = getattr(self, "get_active_execution_runtime", None)
        runtime = runtime_getter() if callable(runtime_getter) else None
        if runtime is not None:
            getattr(runtime, "emit_audit_event")(
                event_type=ExecutionEventType.FUTURES_CLOSE_PLANNED,
                status=ExecutionEventStatus.INFO,
                reason_family=ExecutionReasonFamily.EXECUTION_STRATEGY,
                reason_code="FUTURES.CLOSE_POLICY",
                symbol=symbol,
                details={"futures_close_decision": decision},
            )
        getattr(self, "logger").info("{}: 平仓规则 {}", symbol, decision)
        return plan

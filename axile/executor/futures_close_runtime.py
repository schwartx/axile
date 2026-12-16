"""CTP/TQ 共用的平仓规则运行时，持仓与开平腿由常驻账本规划。"""

from __future__ import annotations

from dataclasses import replace
from typing import TYPE_CHECKING, Callable, cast

from axile.common.serialization import copy_data
from axile.domain.execution import ExecutionEventStatus, ExecutionEventType, ExecutionReasonFamily
from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.executor.algorithms.utils.final_position import read_final_position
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


type Quantities = tuple[float, float]
type TargetPlan = tuple[float, Quantities, list[tuple[bool, str, Quantities]]]


class FuturesCloseRuntimeMixin:
    """按本轮固定的品种规则执行账本生成的开平腿。"""

    ledger: AccountLedger

    def futures_position_plan(self, symbol: str, target: float, rule: dict[str, object]) -> TargetPlan | None:
        """锁今与清仓共用多空规划，关闭时不接管普通调仓。"""
        clear = rule.get("close_all_positions") is True
        if not (clear or rule.get("avoid_close_today") is True):
            return None
        return self.ledger.plan_target(symbol, target, clear)

    def run_futures_position_algorithm(
        self,
        session: ExecutionSession,
        algorithm_input: AlgorithmInput,
        algorithm: Callable[[ExecutorProtocol, AlgorithmInput], AlgorithmResult],
    ) -> AlgorithmResult | None:
        """共享层顺序执行实际开平腿，算法只控制每腿的报价、切片和成交等待。"""
        symbol, target = session.symbol, algorithm_input.target_volume
        plan = self.futures_position_plan(symbol, target, algorithm_input.trade_rule)
        if plan is None:
            return None
        executor = cast("ExecutorProtocol", session)
        start, targets, legs = plan
        results: list[AlgorithmResult] = []
        confirmed: Quantities | None = None

        def confirmed_net(_: UnifiedAccountAssets) -> float:
            nonlocal confirmed
            confirmed = self.ledger.futures_position(symbol)
            return confirmed[0] - confirmed[1]

        def settled_net(snapshot: UnifiedAccountAssets) -> float:
            if session.get_pending_orders():
                raise ValueError("挂单尚未收敛，停止后续下单")
            return confirmed_net(snapshot)

        final = None
        for buy, offset, expected in legs:
            confirmed = None
            final = None
            session.handle_termination_checkpoint()
            direction = OrderDirection.BUY if buy else OrderDirection.SELL
            leg_target = expected[0] - expected[1]
            session.futures_order = (direction, offset, algorithm_input.trade_rule.get("avoid_close_today") is True)
            try:
                result = algorithm(executor, replace(algorithm_input, target_volume=leg_target))
            finally:
                session.futures_order = None
            results.append(result)
            if not result.success:
                break
            snapshot = read_final_position(executor, settled_net)
            if snapshot[2]:
                result.error = snapshot[2]
                break
            final = snapshot
            if confirmed != expected:
                result.error = "开平持仓尚未确认，停止后续下单"
                break

        if not results:
            # 直接调用算法的路径也保持原有 NOOP 证据与行情校验。
            results.append(algorithm(executor, algorithm_input))
        last = results[-1]
        assets, final_net, query_error = final or read_final_position(executor, confirmed_net)
        orders = [order for result in results for order in result.orders]
        trades = [trade for result in results for trade in result.trades]
        reached = confirmed == targets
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

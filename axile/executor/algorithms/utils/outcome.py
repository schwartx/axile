"""分别判定本次交易完成情况与渠道持仓核对结果。"""

from math import isfinite
from typing import TypedDict

from axile.domain.execution import ExecutionReasonFamily
from axile.executor.models.execution_result import ExecutionOutcome, ExecutionStatus, outcome_from_status
from axile.executor.models.unified_order import TradeRecord, UnifiedOrder
from axile.server._native._simulation import AccountLedger, OrderScope

TARGET_NOT_REACHED = "COMMON.TARGET.NOT_REACHED"


class OutcomeSummary(TypedDict):
    """算法结果的明确状态、错误与可序列化持仓字段；outcome 恒等于 f(status)。"""

    status: ExecutionStatus
    error: str | None
    final_volume: float | None
    start_volume: float | None
    expected_volume: float | None
    position_confirmed: bool | None
    outcome: ExecutionOutcome
    outcome_reason: str | None
    reason_code: str | None
    reason_family: ExecutionReasonFamily | None


def order_evidence(o: UnifiedOrder) -> tuple:
    return o.symbol, o.order_id, o.direction, o.volume, o.filled_volume, o.status


def summarize_outcome(
    start: float,
    final: float,
    target: float,
    orders: list[UnifiedOrder],
    trades: list[TradeRecord],
    explicit_error: str | None = None,
    explicit_blocked_error: str | None = None,
    *,
    order_scope: OrderScope | None = None,
    execution: tuple[AccountLedger, str] | None = None,
    settlement: tuple | None = None,
    target_reached: bool = True,
    error_reason_code: str | None = None,
    error_reason_family: ExecutionReasonFamily | None = None,
    blocked_reason_code: str | None = None,
    blocked_reason_family: ExecutionReasonFamily | None = None,
    position_error: str | None = None,
) -> OutcomeSummary:
    """以订单、成交、持仓和明确错误聚合结果，绝不扫描调试数据。"""
    expected, position_confirmed, terminal, progress, rejected, reached = (
        settlement
        if settlement is not None
        else execution[0].execution_outcome(execution[1], start, final, target)
        if execution is not None
        else order_scope.outcome(start, final, target)
        if order_scope is not None
        else AccountLedger.outcome(
            start, final, target, [order_evidence(o) for o in orders], [(t.order_id, t.trade_volume) for t in trades]
        )
    )
    execution_final = expected if expected is not None else final
    completed = target_reached and reached
    error = explicit_error or (position_error if expected is None else None)
    reason_code = error_reason_code if error else None
    reason_family = error_reason_family if error else None
    if rejected and error is None:
        error = "报单被拒绝"
    if not terminal and error is None:
        error = "订单最终状态尚未确认（含撤单结果未知）"
    if expected is None and (not isfinite(final) or position_error) and error is None:
        error = position_error or "最终持仓尚未确认"
    if completed and error is None:
        status = ExecutionStatus.NOOP if start == target and not orders and not trades else ExecutionStatus.SUCCEEDED
    elif error is None and not progress and not orders and explicit_blocked_error:
        # BLOCKED 只描述「从未报单」的受阻；死单（拒单/零成交撤单）走失败分支。
        status, error = ExecutionStatus.BLOCKED, explicit_blocked_error
        reason_code, reason_family = blocked_reason_code, blocked_reason_family
    else:
        status = ExecutionStatus.PARTIAL if progress else ExecutionStatus.FAILED
        if error is None:
            error = explicit_blocked_error or f"目标未完成: 当前持仓={float(execution_final)}，目标持仓={target}"
            if explicit_blocked_error:
                reason_code, reason_family = blocked_reason_code, blocked_reason_family
            else:
                reason_code, reason_family = TARGET_NOT_REACHED, ExecutionReasonFamily.EXECUTION_STRATEGY
    return {
        "status": status,
        "error": error,
        "final_volume": final if isfinite(final) and position_confirmed is not False else None,
        "start_volume": start if isfinite(start) else None,
        "expected_volume": expected,
        "position_confirmed": position_confirmed,
        "outcome": outcome_from_status(status),
        "outcome_reason": error,
        "reason_code": reason_code,
        "reason_family": reason_family,
    }

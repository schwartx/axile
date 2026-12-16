"""挂本方限价，余单留到下次执行。"""

from axile.domain.execution import ExecutionReasonFamily
from axile.executor.algorithms.core.base import (
    ALL_ORDER_PARAM_MODELS,
    AlgorithmInput,
    ExecutorProtocol,
    register_algorithm,
)
from axile.executor.algorithms.utils import (
    create_unconfirmed_start_result,
    open_order_scope,
    setup_order_tracker,
    submit_and_track_split_orders,
    teardown_order_tracker,
)
from axile.executor.algorithms.utils.final_position import read_final_position
from axile.executor.algorithms.utils.outcome import summarize_outcome
from axile.executor.market_data_validation import MarketDataUnavailableError
from axile.executor.models.execution_result import AlgorithmResult, ExecutionStatus
from axile.executor.models.unified_order import OrderDirection, OrderType


@register_algorithm(
    "PERSISTENT-MAKER",
    label="持续挂单",
    order_param_models=ALL_ORDER_PARAM_MODELS,
    slots=["trade"],
    description="挂本方限价，余单留到下次执行时撤回。",
)
def persistent_maker(executor: ExecutorProtocol, algorithm_input: AlgorithmInput) -> AlgorithmResult:
    """按当前持仓和目标提交本轮委托。"""
    initial, scope = open_order_scope(executor)
    target = algorithm_input.target_volume
    if initial is None:
        return create_unconfirmed_start_result(
            executor.get_account_assets(), "PERSISTENT-MAKER", symbol=executor.symbol, target_volume=target
        )
    current = initial.net
    if current == target:
        return AlgorithmResult(
            status=ExecutionStatus.NOOP, start_volume=current, final_volume=current, target_volume=target
        )
    clearing = (
        algorithm_input.trade_rule.get("close_all_positions")
        or executor.audit_context.get("execution_kind") == "clear_positions"
    )
    if not clearing and not (getattr(executor, "has_audit_sink", False) and executor.audit_context.get("execution_id")):
        return AlgorithmResult(
            status=ExecutionStatus.BLOCKED, error="跨轮挂单需要可持久化的执行审计", target_volume=target
        )

    direction = OrderDirection.BUY if target > current else OrderDirection.SELL
    # 普通调仓挂本方，一键清仓用对手价并在当轮收尾。
    use_bid = (direction == OrderDirection.BUY) != bool(clearing)
    first_tick = None

    def price_leg(_closing: bool) -> tuple[OrderType, float, dict[str, object]]:
        nonlocal first_tick
        quote = executor.get_market_data()
        error = executor.market_data_error(quote, purpose="order")
        if quote is None or error:
            raise MarketDataUnavailableError(executor.symbol, error or "缺少盘口")
        if first_tick is None:
            first_tick = quote
        price = (quote.bids if use_bid else quote.asks)[0][0]
        return OrderType.LIMIT, price, {"market_data": quote}

    tracker = setup_order_tracker(executor, scope, None, None)
    try:
        submit_and_track_split_orders(
            executor,
            tracker,
            direction,
            OrderType.LIMIT,
            abs(target - current),
            0.0,
            target,
            current,
            pricing=price_leg,
            trade_rule=algorithm_input.trade_rule,
            return_after_submit=not clearing,
        )
        executor.handle_termination_checkpoint()
        orders = tracker.get_all_orders()
        trades = tracker.get_all_trades()
    finally:
        teardown_order_tracker(executor, tracker, None)

    if not clearing and any(order.is_active() for order in orders):
        return AlgorithmResult(
            status=ExecutionStatus.PARTIAL,
            reason_code="COMMON.ORDER.RESTING",
            reason_family=ExecutionReasonFamily.EXECUTION_STRATEGY,
            outcome_reason="限价单继续排队，目标尚未成交",
            orders=orders,
            trades=trades,
            first_tick=first_tick,
            target_volume=target,
            start_volume=current,
        )
    # 新单立即成交时按正常收尾流程保存最新预期仓位，覆盖上一轮的核对结果。
    _, final, error, settlement = read_final_position(executor, target=target, tracker=tracker)
    return AlgorithmResult(
        **summarize_outcome(
            current,
            final,
            target,
            orders,
            trades,
            position_error=error,
            settlement=settlement,
            **tracker.outcome_inputs(),
        ),
        orders=orders,
        trades=trades,
        first_tick=first_tick,
        target_volume=target,
    )

"""持续挂单。普通调仓的单笔开平仓均使用本方限价。"""

from dataclasses import dataclass, replace
from typing import Annotated, Any

from msgspec import Meta

from axile.common.order_param_model import OrderParamModel
from axile.domain.execution import ExecutionReasonFamily
from axile.executor.algorithms.common.params import BaseAlgorithmParams
from axile.executor.algorithms.core.base import (
    ALL_ORDER_PARAM_MODELS,
    AlgorithmInput,
    ExecutorProtocol,
    register_algorithm,
)
from axile.executor.algorithms.defaults.single_maker import SingleMakerParams, single_maker_callback
from axile.executor.algorithms.utils import (
    create_unconfirmed_start_result,
    determine_close_intent,
    setup_order_tracker,
    submit_and_track_order,
    teardown_order_tracker,
)
from axile.executor.algorithms.utils.final_position import read_final_position
from axile.executor.algorithms.utils.order_helper import _leg_chunks
from axile.executor.algorithms.utils.outcome import summarize_outcome
from axile.executor.market_data_validation import MarketDataUnavailableError
from axile.executor.models.execution_result import AlgorithmResult, ExecutionStatus
from axile.executor.models.unified_account_assets import is_degraded_snapshot_source
from axile.executor.models.unified_order import OrderDirection, OrderType


@dataclass(kw_only=True)
class PersistentMakerParams(BaseAlgorithmParams):
    """持续挂单参数。"""

    max_wait_seconds: Annotated[
        int, Meta(ge=1, le=3600, title="清仓和拆单最大等待", description="仅一键清仓或拆单时生效，单位为秒。")
    ] = 60


def _submit(
    executor: ExecutorProtocol,
    request: AlgorithmInput,
    current: float,
    direction: OrderDirection,
    volume: float,
    closing: bool,
    order_params: dict[str, Any],
) -> AlgorithmResult:
    """只登记本轮新单，旧单的成交、委托和终态仍归原执行。"""
    quote = executor.get_market_data()
    error = executor.market_data_error(quote, purpose="order")
    if quote is None or error:
        raise MarketDataUnavailableError(executor.symbol, error or "缺少盘口")
    price = (quote.bids if direction == OrderDirection.BUY else quote.asks)[0][0]
    tracker = setup_order_tracker(executor, quote, None)
    tracker.start_volume = current
    try:
        # 跟踪器登记订单时同步保存起始持仓和订单号，写入失败会撤回余单。
        submit_and_track_order(
            executor,
            tracker,
            direction,
            OrderType.LIMIT,
            volume,
            price,
            request.target_volume,
            current,
            market_data=quote,
            closing=closing,
            **order_params,
        )
        executor.handle_termination_checkpoint()
        orders = tracker.get_all_orders(for_position=True)
        trades = tracker.get_all_trades()
    finally:
        teardown_order_tracker(executor, tracker, None)

    if orders and orders[0].is_active():
        return AlgorithmResult(
            status=ExecutionStatus.PARTIAL,
            reason_code="COMMON.ORDER.RESTING",
            reason_family=ExecutionReasonFamily.EXECUTION_STRATEGY,
            outcome_reason="限价单继续排队，目标尚未成交",
            orders=orders,
            trades=trades,
            first_tick=quote,
            target_volume=request.target_volume,
            start_volume=current,
            memory={"resting_order_ids": [orders[0].order_id], "resting_volume": orders[0].remaining_volume},
        )
    # 新单立即成交时按正常收尾流程保存最新预期仓位，覆盖上一轮的核对结果。
    _, final, error = read_final_position(executor, executor.get_current_volume, start=current, orders=orders)
    return AlgorithmResult(
        **summarize_outcome(
            current, final, request.target_volume, orders, trades, position_error=error, **tracker.outcome_inputs()
        ),
        orders=orders,
        trades=trades,
        first_tick=quote,
        target_volume=request.target_volume,
    )


@register_algorithm(
    "PERSISTENT-MAKER",
    label="持续挂单",
    order_param_models=ALL_ORDER_PARAM_MODELS,
    slots=["trade"],
    params_class=PersistentMakerParams,
    description="单笔开仓、加仓、减仓和平仓挂本方限价至下次执行时撤单。",
)
def persistent_maker(executor: ExecutorProtocol, algorithm_input: AlgorithmInput) -> AlgorithmResult:
    """按当前持仓和目标提交本轮委托。"""
    params = algorithm_input.params
    if not isinstance(params, PersistentMakerParams):
        raise TypeError("持续挂单参数无效")
    assets = executor.get_account_assets()
    target = algorithm_input.target_volume
    if is_degraded_snapshot_source(assets.source):
        return create_unconfirmed_start_result(assets, "PERSISTENT-MAKER", symbol=executor.symbol, target_volume=target)
    current = executor.get_current_volume(assets)
    direction = OrderDirection.BUY if target > current else OrderDirection.SELL
    volume = abs(target - current)
    close = SingleMakerParams(max_wait_seconds=params.max_wait_seconds)
    if (
        current == target
        or algorithm_input.trade_rule.get("close_all_positions")
        or executor.audit_context.get("execution_kind") == "clear_positions"
    ):
        return single_maker_callback(executor, replace(algorithm_input, params=close))

    model = executor.order_param_model
    intent = determine_close_intent(executor, direction, assets)
    closing = intent.opposite_volume > 0
    order_params: dict[str, Any] = {} if model == OrderParamModel.DIRECTIONAL else dict(intent.kwargs)
    if closing and volume > intent.opposite_volume:
        return single_maker_callback(executor, replace(algorithm_input, params=close))
    if closing and model == OrderParamModel.OFFSET:
        # 平今、平昨可能分成多笔。只让单笔就能完成的平仓跨轮排队。
        plan = executor.plan_close_orders(direction, volume, assets)
        if len(plan) != 1 or plan[0][0] != volume:
            return single_maker_callback(executor, replace(algorithm_input, params=close))
        order_params.update(plan[0][1])
    elif model == OrderParamModel.OFFSET:
        order_params["offset_flag"] = "open"

    chunks = _leg_chunks(executor, OrderType.LIMIT, volume, algorithm_input.trade_rule)
    if len(chunks) != 1:
        # 拆单完全交给原有流程，本轮结束前收回余单。
        split = SingleMakerParams(
            price_strategy="ACTIVE" if closing else "PASSIVE", max_wait_seconds=params.max_wait_seconds
        )
        return single_maker_callback(executor, replace(algorithm_input, params=split))
    if not (getattr(executor, "has_audit_sink", False) and executor.audit_context.get("execution_id")):
        return AlgorithmResult(
            status=ExecutionStatus.BLOCKED, error="跨轮挂单需要可持久化的执行审计", target_volume=target
        )
    return _submit(executor, algorithm_input, current, direction, chunks[0], closing, order_params)

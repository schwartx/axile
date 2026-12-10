"""小额调仓共用的两阶段限价执行。"""

from collections.abc import Callable
from dataclasses import dataclass
from math import ceil, floor, isfinite
from typing import Annotated, Any

from msgspec import Meta

from axile.executor.algorithms.common.params import BaseAlgorithmParams
from axile.executor.algorithms.core.base import AlgorithmInput, AlgorithmResult, ExecutorProtocol
from axile.executor.algorithms.exceptions import RECOVERABLE_ALGORITHM_EXCEPTIONS
from axile.executor.algorithms.utils import get_default_clock, setup_order_tracker, teardown_order_tracker
from axile.executor.algorithms.utils.final_position import read_final_position
from axile.executor.algorithms.utils.order_helper import execute_priced_slice
from axile.executor.algorithms.utils.outcome import summarize_outcome
from axile.executor.algorithms.utils.trading import create_empty_result, create_unconfirmed_start_result
from axile.executor.models.unified_account_assets import is_degraded_snapshot_source
from axile.executor.models.unified_order import OrderDirection, OrderType
from axile.executor.models.unified_price import UnifiedPriceData, clone_price_data
from axile.executor.termination import ExecutionTerminated


@dataclass(kw_only=True)
class ArrivalLimits(BaseAlgorithmParams):
    """到达中价的价格保护与首阶段等待额度。"""

    passive_seconds: Annotated[int, Meta(ge=1, le=3600, title="首次报价最长等待（秒）")] = 30
    max_cost_ticks: Annotated[float, Meta(gt=0, le=100, title="相对到达中价最大让价（跳）")] = 2.0


FirstPrice = Callable[[UnifiedPriceData, bool, float, float], float]


def protected_price(price: float, mid: float, tick: float, cap: float, buy: bool) -> float:
    """将到达价保护向保守一侧对齐到可报价格。"""
    if buy:
        return min(price, floor(round(mid / tick + cap, 9)) * tick)
    return max(price, ceil(round(mid / tick - cap, 9)) * tick)


def _stage_order(
    quote: UnifiedPriceData,
    buy: bool,
    tick: float,
    mid: float,
    quantity: float,
    wait: float,
    params: ArrivalLimits,
    first_price: FirstPrice | None,
) -> tuple[float, float, float]:
    opposite, depth = quote.asks[0] if buy else quote.bids[0]
    if first_price is None:
        price = opposite
    else:
        wait = min(wait, params.passive_seconds)
        price = first_price(quote, buy, tick, wait)
    price = protected_price(price, mid, tick, params.max_cost_ticks, buy)
    if price <= 0:
        raise ValueError("保护范围内无有效报价")
    if first_price is not None and (price >= opposite if buy else price <= opposite):
        quantity = min(quantity, depth)
    return price, quantity, wait


def run_limits(
    name: str, executor: ExecutorProtocol, inputs: AlgorithmInput, params: ArrivalLimits, first_price: FirstPrice
) -> AlgorithmResult:
    """按到达价保护提交首笔与剩余量，复用跟踪器的撤单确认和持仓核对。"""
    target = inputs.target_volume
    assets = executor.get_account_assets()
    if is_degraded_snapshot_source(assets.source):
        return create_unconfirmed_start_result(assets, name, symbol=inputs.symbol, target_volume=target)
    start = executor.get_current_volume(assets)
    if start == target:
        return create_empty_result(assets, name)
    clock = get_default_clock()
    deadline = clock.monotonic() + params.max_wait_seconds
    first = clone_price_data(executor.get_market_data())
    tick = executor.get_tick_size()
    if first is None or not first.book_valid or tick is None or not isfinite(tick) or tick <= 0:
        raise ValueError("限价执行需要有效双边盘口和最小价位")
    mid = (first.bids[0][0] + first.asks[0][0]) / 2
    buy = target > start
    direction = OrderDirection.BUY if buy else OrderDirection.SELL
    tracker = setup_order_tracker(executor, first, None)
    tracker.start_volume = start
    details: list[dict[str, Any]] = []
    try:
        for phase in (0, 1):
            executor.handle_termination_checkpoint()
            position = start
            quote = first
            if phase:
                if tracker.get_pending_count() or tracker.waiting_on_restriction():
                    break
                assets = executor.get_account_assets()
                if is_degraded_snapshot_source(assets.source):
                    raise ValueError("重新报价前持仓尚未确认")
                position = executor.get_current_volume(assets)
                if (target - position) * (1 if buy else -1) <= 0:
                    break
                quote = clone_price_data(executor.get_market_data())
            if quote is None or not quote.book_valid:
                raise ValueError("重新报价需要有效双边盘口")
            wait = deadline - clock.monotonic()
            if wait <= 0:
                break
            price, quantity, wait = _stage_order(
                quote, buy, tick, mid, abs(target - position), wait, params, None if phase else first_price
            )
            detail = execute_priced_slice(
                executor,
                tracker,
                direction,
                quantity,
                OrderType.LIMIT,
                price,
                quote,
                position,
                target,
                wait,
            )
            details.append(detail)
            if detail.get("error") or detail.get("cancel_error") or detail.get("skipped"):
                break
    except ExecutionTerminated:
        raise
    except RECOVERABLE_ALGORITHM_EXCEPTIONS as exc:
        if getattr(exc, "requires_session_recovery", False):
            raise
        tracker.record_exception(exc)
    finally:
        teardown_order_tracker(executor, tracker, None)

    assets, final, error = read_final_position(
        executor, executor.get_current_volume, start=start, orders=tracker.get_all_orders(for_position=True)
    )
    orders, trades = tracker.get_all_orders(), tracker.get_all_trades()
    return AlgorithmResult(
        **summarize_outcome(start, final, target, orders, trades, position_error=error, **tracker.outcome_inputs()),
        orders=orders,
        trades=trades,
        account_assets=assets,
        target_volume=target,
        first_tick=first,
        memory={"algorithm": name, "arrival_mid": mid, "remaining_volume": target - final, "stages": details},
    )

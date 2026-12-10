"""在开盘或收盘集合竞价按昨收涨跌幅挂限价单。"""

from dataclasses import dataclass
from math import isfinite
from typing import Annotated, cast

from msgspec import Meta

from axile.channels.gm_sessions import AUCTION_PHASES, SHANGHAI, check_gm_operation, gm_phase
from axile.common.order_param_model import OrderParamModel
from axile.executor.algorithms.core.base import AlgorithmInput, ExecutorProtocol, register_algorithm
from axile.executor.algorithms.defaults.prev_close_auction.reference import ReferenceUnavailable, load_percent_limit
from axile.executor.algorithms.utils.clock import clock_now
from axile.executor.algorithms.utils.order_helper import (
    setup_order_tracker,
    submit_and_track_order,
    teardown_order_tracker,
)
from axile.executor.algorithms.utils.outcome import summarize_outcome
from axile.executor.market_data_validation import MarketDataUnavailableError
from axile.executor.models.execution_result import AlgorithmResult, ExecutionStatus
from axile.executor.models.unified_account_assets import UnifiedAccountAssets, is_degraded_snapshot_source
from axile.executor.models.unified_order import OrderDirection, OrderType
from axile.executor.order_volume_limits import user_max_single_order_size

_OFFSET_DESCRIPTION = "填 2 表示买入比昨收高 2%，卖出比昨收低 2%。"


@dataclass(kw_only=True)
class PrevCloseAuctionParams:
    """相对昨收的最大报价偏离，单位为百分比。"""

    offset_pct: Annotated[float, Meta(ge=0, le=100, title="昨收偏离", description=_OFFSET_DESCRIPTION)] = 2.0

    __forbid_unknown__ = True


def _order_quantity(
    algorithm_input: AlgorithmInput,
    assets: UnifiedAccountAssets,
    start: float,
    target: float,
) -> int:
    volume = int(abs(target - start))
    max_volume = user_max_single_order_size(algorithm_input.trade_rule)
    if volume > min(100_000, max_volume or 100_000):
        raise ReferenceUnavailable("竞价整笔数量超过单笔上限")
    star = algorithm_input.symbol.endswith(".SH") and algorithm_input.symbol.startswith(("688", "689"))
    valid_lot = volume >= 200 if star else volume % 100 == 0
    if target > start:
        if not valid_lot:
            raise ReferenceUnavailable("竞价买入数量不符合交易单位")
        return volume
    position = assets.get_position(algorithm_input.symbol)
    available = 0.0 if position is None else position.available_volume
    if not isfinite(available) or available < volume:
        raise ReferenceUnavailable("竞价可卖数量不足")
    if not valid_lot and not (target == 0 and volume == available):
        raise ReferenceUnavailable("竞价卖出数量不符合交易单位，零股仅支持一次性清仓")
    return volume


@register_algorithm(
    "PREV-CLOSE-AUCTION",
    channels=["gm"],
    order_param_models=[OrderParamModel.DIRECTIONAL],
    params_class=PrevCloseAuctionParams,
    slots=["trade"],
    label="昨收涨跌幅竞价",
    description="开盘或收盘集合竞价，按昨收和配置的涨跌幅挂一笔限价单。",
)
def prev_close_auction(executor: ExecutorProtocol, algorithm_input: AlgorithmInput) -> AlgorithmResult:
    """在已启用的集合竞价阶段按持仓差额提交一笔限价委托。"""
    now = clock_now(tz=SHANGHAI)
    session = executor.audit_context.get("gm_session")
    if gm_phase(now) not in AUCTION_PHASES or not session:
        return AlgorithmResult(
            status=ExecutionStatus.BLOCKED,
            target_volume=algorithm_input.target_volume,
            error="昨收涨跌幅竞价需要已启用的 GM 集合竞价阶段",
        )

    check_gm_operation(now, context=session)
    params = cast(PrevCloseAuctionParams, algorithm_input.params)
    assets = executor.get_account_assets()
    start = float(executor.get_current_volume(assets))
    target = float(algorithm_input.target_volume)
    if is_degraded_snapshot_source(assets.source) or not isfinite(start) or start < 0:
        raise ValueError("GM 多头持仓尚未确认")
    if not target.is_integer() or target < 0 or not start.is_integer():
        raise ValueError("竞价限价执行需要非负整数的目标和持仓")
    if target == start:
        return AlgorithmResult(
            status=ExecutionStatus.NOOP, account_assets=assets, target_volume=target, final_volume=start
        )

    audit: dict[str, object] = {"start_volume": start}
    skip = None
    tracker = setup_order_tracker(executor, None, None)
    try:
        volume = _order_quantity(algorithm_input, assets, start, target)
        buy = target > start
        price, reference = load_percent_limit(algorithm_input.symbol, now.date(), params.offset_pct, buy=buy)
        audit.update(reference, limit_price=str(price), quantity=volume)
        order = submit_and_track_order(
            executor,
            tracker,
            OrderDirection.BUY if buy else OrderDirection.SELL,
            OrderType.LIMIT,
            volume,
            float(price),
            target_volume=target,
            current_volume=start,
            market_data=executor.get_market_data(),
        )
        if order is None:
            skip = "通用下单检查跳过竞价委托"
        else:
            audit["order_id"] = order.order_id
    except (ReferenceUnavailable, MarketDataUnavailableError) as exc:
        skip = str(exc)
    finally:
        teardown_order_tracker(executor, tracker, None)

    if skip is not None:
        audit["skip"] = skip
        executor.logger.info(f"{executor.symbol} 跳过集合竞价：{skip}")
    orders = tracker.get_all_orders()
    trades = tracker.get_all_trades()
    return AlgorithmResult(
        **summarize_outcome(
            start, start if skip is not None else float("nan"), target, orders, trades, explicit_blocked_error=skip
        ),
        orders=orders,
        trades=trades,
        account_assets=assets,
        target_volume=target,
        memory={"auction": audit},
    )

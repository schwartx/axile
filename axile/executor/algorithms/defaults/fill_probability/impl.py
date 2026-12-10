"""指数成交强度下，比较本方、改善一跳和对手价的预计成本。"""

from dataclasses import dataclass
from math import exp, expm1
from typing import Annotated

from msgspec import Meta

from axile.executor.algorithms.common.arrival_execution import ArrivalLimits, run_limits
from axile.executor.algorithms.core.base import (
    ALL_ORDER_PARAM_MODELS,
    AlgorithmInput,
    AlgorithmResult,
    ExecutorProtocol,
    register_algorithm,
)
from axile.executor.models.unified_price import UnifiedPriceData


@dataclass(kw_only=True)
class FillProbabilityParams(ArrivalLimits):
    """距对手价的指数成交强度及落空成本。"""

    touch_rate: Annotated[float, Meta(gt=0, le=100, title="距对手一跳时的成交强度（每秒）")] = 0.00135
    thin_factor: Annotated[float, Meta(gt=0, le=100, title="本方挂量较少时的强度倍数")] = 6.185
    decay: Annotated[float, Meta(ge=0, le=20, title="每多一跳的强度衰减系数")] = 3.743
    miss_cost_ticks: Annotated[float, Meta(gt=0, le=100, title="等待落空的预计额外成本（跳）")] = 0.25


def choose_price(
    quote: UnifiedPriceData, buy: bool, tick: float, seconds: float, params: FillProbabilityParams
) -> float:
    """以立即吃单为基准，对候选限价比较预计节省的跳数。"""
    own, opposite = (quote.bids[0], quote.asks[0]) if buy else (quote.asks[0], quote.bids[0])
    sign = 1 if buy else -1
    spread = round(sign * (opposite[0] - own[0]) / tick)
    best_price, best_saving = opposite[0], 0.0
    for distance in sorted({spread, spread - 1}):
        if distance <= 0:
            continue
        rate = params.touch_rate * exp(-params.decay * (distance - 1))
        if own[1] <= opposite[1]:
            rate *= params.thin_factor
        probability = -expm1(-rate * seconds)
        saving = probability * distance - (1 - probability) * params.miss_cost_ticks
        if saving > best_saving:
            best_price, best_saving = opposite[0] - sign * distance * tick, saving
    return best_price


@register_algorithm(
    "FILL-PROBABILITY",
    params_class=FillProbabilityParams,
    order_param_models=ALL_ORDER_PARAM_MODELS,
    label="成交概率限价",
    description="按距离与可等待时间估计成交概率，比较等候收益和未成交代价。",
)
def fill_probability(executor: ExecutorProtocol, inputs: AlgorithmInput) -> AlgorithmResult:
    """以成交概率选择首笔限价，截止前按价格保护补量。"""
    params = inputs.params
    if not isinstance(params, FillProbabilityParams):
        raise TypeError("FILL-PROBABILITY 参数类型不匹配")

    def price(quote: UnifiedPriceData, buy: bool, tick: float, wait: float) -> float:
        return choose_price(quote, buy, tick, wait, params)

    return run_limits("FILL-PROBABILITY", executor, inputs, params, price)

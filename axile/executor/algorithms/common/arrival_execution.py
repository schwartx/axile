"""小额调仓共用的两阶段限价执行。"""

from collections.abc import Callable
from dataclasses import dataclass
from math import ceil, floor, isfinite
from typing import Annotated

from msgspec import Meta

from axile.executor.algorithms.common.limits import execute_slice
from axile.executor.algorithms.common.params import BaseAlgorithmParams
from axile.executor.algorithms.core.context import AlgorithmContext, Quote


@dataclass(kw_only=True)
class ArrivalLimits(BaseAlgorithmParams):
    """到达中价的价格保护与首阶段等待额度。"""

    passive_seconds: Annotated[int, Meta(ge=1, le=3600, title="首次报价最长等待（秒）")] = 30
    max_cost_ticks: Annotated[float, Meta(gt=0, le=100, title="相对到达中价最大让价（跳）")] = 2.0


FirstPrice = Callable[[Quote, bool, float, float], float]


def protected_price(price: float, mid: float, tick: float, cap: float, buy: bool) -> float:
    """将到达价保护向保守一侧对齐到可报价格。"""
    if buy:
        return min(price, floor(round(mid / tick + cap, 9)) * tick)
    return max(price, ceil(round(mid / tick - cap, 9)) * tick)


def _stage_order(
    quote: Quote,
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


async def run_limits(ctx: AlgorithmContext, first_price: FirstPrice) -> None:
    """先按模型报价，再用到达中价的保护区间限制补量价格。"""
    params: ArrivalLimits = ctx.params
    deadline = ctx.start + params.max_wait_seconds
    first = ctx.quote
    tick = ctx.tick_size
    if not first.book_valid or tick is None or not isfinite(tick) or tick <= 0:
        raise ValueError("限价执行需要有效双边盘口和最小价位")
    mid = (first.bid + first.ask) / 2
    details = ctx.memory.setdefault("slice_details", [])
    for phase in range(2):
        wait = deadline - ctx.now
        if wait <= 0:
            return
        progress = ctx.progress()
        if progress.finished:
            return
        quote = ctx.quote if phase else first
        if phase and not quote.book_valid:
            raise ValueError("限价执行需要有效双边盘口")
        price, quantity, wait = _stage_order(
            quote, ctx.buy, tick, mid, progress.available, wait, params, None if phase else first_price
        )
        detail = await execute_slice(ctx, quantity, price, min(deadline, ctx.now + wait))
        details.append(detail)
        if detail.get("skipped"):
            return

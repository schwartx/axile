"""策略共用的盘口选择和限价单调度。"""

from collections.abc import Callable
from decimal import Decimal
from math import isfinite

from axile.executor.algorithms.common.params import ChaseParamsMixin
from axile.executor.algorithms.core.context import AlgorithmContext, ExecutionError, OrderHandle, Quote


def best(quote: Quote, buy: bool, passive: bool) -> float:
    """按方向取本方或对手一档。"""
    if not quote.book_valid:
        raise ExecutionError("COMMON.MARKET_DATA.UNAVAILABLE", "缺少有效双边盘口", True)
    return quote.bid if buy == passive else quote.ask


async def execute_slice(ctx: AlgorithmContext, quantity: float, price: float, deadline: float) -> dict:
    """按该片的绝对截止时间撤余单，下一片由调用方决定。"""
    if quantity <= 0 or ctx.now >= deadline:
        return {"skipped": True}
    try:
        order = await ctx.submit(quantity=quantity, price=price, deadline=deadline)
    except ExecutionError as exc:
        if exc.code not in {"COMMON.SIZING.BELOW_MIN_QUANTITY", "COMMON.SIZING.BELOW_MIN_NOTIONAL"}:
            raise
        return {"skipped": True, "reason": str(exc)}
    if await order.wait(timeout=deadline - ctx.now) == "timeout":
        await order.cancel()
    state = order.snapshot()
    return {"price": price, "volume": state.quantity, "order_ids": state.ids, "order_id": state.ids[0]}


def _improves(ctx: AlgorithmContext, price: float, current: float, ticks: int) -> bool:
    tick = ctx.tick_size
    if not tick or not isfinite(tick) or tick <= 0:
        raise ExecutionError("COMMON.MARKET_DATA.UNAVAILABLE", "追单需要合约最小价位", True)
    change = Decimal(str(price)) - Decimal(str(current))
    return (change if ctx.buy else -change) >= ticks * Decimal(str(tick))


async def reprice(
    ctx: AlgorithmContext,
    order: OrderHandle,
    deadline: float,
    price: Callable[[Quote], float | None],
    *,
    market: bool = False,
) -> bool:
    """先核清原单，再按新盘口决定是否补报。只有额度递延时保留原单重试。"""
    end = min(deadline, ctx.now + 3)
    try:
        status = await order.cancel(for_replace=True, timeout=end - ctx.now)
    except ExecutionError as exc:
        if exc.code != "COMMON.ACCOUNT_CONTROL.REPLACE_DEFERRED" or exc.retry_after is None:
            raise
        await order.wait(timeout=min(exc.retry_after, deadline - ctx.now))
        return False
    if status == "cancelled" and ctx.now < end:
        value = price(ctx.quote)
        if value is not None:
            await order.replace(price=value, market=market, timeout=end - ctx.now)
    return True


async def follow(ctx: AlgorithmContext, order: OrderHandle, params: ChaseParamsMixin, passive: bool, deadline: float) -> None:
    """到达最小追价间隔后，仅在新盘口或委托终态时恢复。"""
    count = 0
    while params.chase_enabled and count < params.max_chase_count and ctx.now < deadline:
        if await order.wait(min(params.chase_interval, deadline - ctx.now)) != "timeout":
            return
        while ctx.now < deadline and (state := order.snapshot()).pending:
            quote = ctx.quote
            if quote.book_valid:
                price = best(quote, ctx.buy, passive)
                if _improves(ctx, price, state.price, params.chase_ticks):
                    if await reprice(ctx, order, deadline, lambda q: best(q, ctx.buy, passive)):
                        count += 1
                        break
                    continue
            if await order.wait(deadline - ctx.now, or_quote=True) != "quote":
                return
    if params.chase_enabled and params.market_fallback_enabled and count == params.max_chase_count:
        await _market_finish(ctx, order, deadline)
    if ctx.now < deadline:
        await order.wait(deadline - ctx.now)


async def _market_finish(ctx: AlgorithmContext, order: OrderHandle, deadline: float) -> None:
    if ctx.now < deadline - 30 and await order.wait(deadline - 30 - ctx.now) != "timeout":
        return
    state = order.snapshot()
    original = state.initial_price

    def safe_price(quote: Quote) -> float | None:
        if not quote.book_valid or original <= 0:
            return None
        price = best(quote, ctx.buy, False)
        adverse = price - original if ctx.buy else original - price
        return price if adverse / original <= 0.005 else None

    while ctx.now < deadline and state.pending:
        if safe_price(ctx.quote) is None or await reprice(ctx, order, deadline, safe_price, market=True):
            return
        state = order.snapshot()

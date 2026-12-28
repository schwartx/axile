"""策略共用的盘口选择和限价单调度。"""

from collections.abc import Callable
from decimal import Decimal
from math import isfinite

from axile.algorithms.common.params import ChaseParamsMixin
from axile.algorithms.core.context import AlgorithmContext, ExecutionError, OrderHandle, Quote
from axile.trace import bind as bind_trace

trace = bind_trace(__file__)


def best(quote: Quote, buy: bool, passive: bool) -> float:
    """按方向取本方或对手一档。"""
    if not quote.book_valid:
        raise ExecutionError("COMMON.MARKET_DATA.UNAVAILABLE", "缺少有效双边盘口", True)
    return quote.bid if buy == passive else quote.ask


async def execute_slice(ctx: AlgorithmContext, quantity: float, price: float, deadline: float) -> dict:
    """按该片的绝对截止时间撤余单，下一片由调用方决定。"""
    if quantity <= 0 or ctx.now >= deadline:
        trace(quantity, price, deadline)
        return {"skipped": True}
    try:
        order = await ctx.limit(price, quantity=quantity, deadline=deadline)
    except ExecutionError as exc:
        if exc.code not in {"COMMON.SIZING.BELOW_MIN_QUANTITY", "COMMON.SIZING.BELOW_MIN_NOTIONAL"}:
            raise
        trace(quantity, price, exc.code)
        return {"skipped": True, "reason": str(exc)}
    if await order.wait_until(deadline) == "timeout":
        trace(quantity, price, deadline)
        await order.cancel()
    state = order.snapshot()
    return {"price": price, "volume": state.quantity, "order_ids": state.ids, "order_id": state.ids[0]}


def _improves(ctx: AlgorithmContext, price: float, current: float, ticks: int) -> bool:
    tick = ctx.tick_size
    if not tick or not isfinite(tick) or tick <= 0:
        raise ExecutionError("COMMON.MARKET_DATA.UNAVAILABLE", "追单需要合约最小价位", True)
    change = Decimal(str(price)) - Decimal(str(current))
    return (change if ctx.buy else -change) >= ticks * Decimal(str(tick))


async def _replace(
    ctx: AlgorithmContext,
    order: OrderHandle,
    deadline: float,
    price: Callable[[Quote], float | None],
    *,
    market: bool = False,
) -> bool:
    """仅在额度递延且原单仍在时允许重新判断。"""
    try:
        await order.replace(price=price, market=market, timeout=min(3, deadline - ctx.now))
    except ExecutionError as exc:
        if exc.code != "COMMON.ACCOUNT_CONTROL.REPLACE_DEFERRED" or exc.retry_after is None:
            raise
        trace(deadline, exc.retry_after, market)
        await order.wait_until(min(deadline, ctx.now + exc.retry_after))
        return False
    return True


async def reprice_when(
    ctx: AlgorithmContext,
    order: OrderHandle,
    deadline: float,
    *,
    when: Callable[[Quote], bool],
    price: Callable[[Quote], float | None],
) -> bool:
    """先观察盘口决定要不要撤，额度递延后从当前盘口重新判断。"""
    while ctx.now < deadline:
        skipped = 0
        last = None
        async for quote in order.quotes(until=deadline):
            if when(quote):
                trace(skipped, deadline, quote.book_valid, quote.bid, quote.ask)
                break
            skipped += 1
            last = quote
        else:
            trace(skipped, deadline, last.bid if last else None, last.ask if last else None)
            return False
        if await _replace(ctx, order, deadline, price):
            return True
    return False


async def follow(
    ctx: AlgorithmContext, order: OrderHandle, params: ChaseParamsMixin, passive: bool, deadline: float
) -> None:
    """按最小间隔追价，次数用尽后按配置决定是否转市价。"""

    def price(quote: Quote) -> float:
        return quote.passive if passive else quote.active

    def should_chase(quote: Quote) -> bool:
        return quote.book_valid and _improves(ctx, price(quote), current, params.chase_ticks)

    trace(passive, params.chase_enabled, deadline)
    if params.chase_enabled:
        trace(ctx.tick_size, params.max_chase_count, params.chase_ticks, params.chase_interval)
        for _ in range(params.max_chase_count):
            if await order.wait_until(min(deadline, ctx.now + params.chase_interval)) != "timeout":
                return
            current = order.price
            trace(current, deadline)
            if not await reprice_when(ctx, order, deadline, when=should_chase, price=price):
                return
        trace(params.market_fallback_enabled)
        if params.market_fallback_enabled:
            await _market_finish(ctx, order, deadline)
    if ctx.now < deadline:
        await order.wait_until(deadline)


async def _market_finish(ctx: AlgorithmContext, order: OrderHandle, deadline: float) -> None:
    if ctx.now < deadline - 30 and await order.wait_until(deadline - 30) != "timeout":
        return
    state = order.snapshot()
    original = state.initial_price

    def safe_price(quote: Quote) -> float | None:
        if not quote.book_valid or not isfinite(original) or original <= 0:
            return None
        price = quote.active
        if not isfinite(price) or price <= 0:
            return None
        base = Decimal(str(original))
        change = Decimal(str(price)) - base
        adverse = change if ctx.buy else -change
        adverse_change = float(adverse)
        trace(original, price, adverse_change)
        return price if adverse <= base * Decimal("0.005") else None

    while ctx.now < deadline and state.pending:
        if safe_price(ctx.quote) is None or await _replace(ctx, order, deadline, safe_price, market=True):
            return
        state = order.snapshot()

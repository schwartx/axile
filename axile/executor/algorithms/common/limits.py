"""策略共用的盘口选择和限价单调度。"""

from decimal import Decimal
from math import isfinite

from axile.executor.algorithms.common.params import ChaseParamsMixin
from axile.executor.algorithms.core.context import AlgorithmContext, ExecutionError, OrderHandle, Quote


def best_if_valid(quote: Quote, buy: bool, passive: bool) -> float | None:
    """盘口有效时按方向取本方或对手一档。"""
    if not quote.book_valid:
        return None
    return quote.bid if buy == passive else quote.ask


def best(quote: Quote, buy: bool, passive: bool) -> float:
    """按方向取本方或对手一档。"""
    price = best_if_valid(quote, buy, passive)
    if price is None:
        raise ExecutionError("COMMON.MARKET_DATA.UNAVAILABLE", "缺少有效双边盘口", True)
    return price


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
        state = await order._cancel_snapshot()
    else:
        state = order.snapshot()
    ids = state.ids
    return {"price": price, "volume": state.quantity, "order_ids": ids, "order_id": ids[0]}


def _improves(ctx: AlgorithmContext, price: float, current: float, ticks: int) -> bool:
    tick = ctx.tick_size
    if tick is None or not isfinite(tick) or tick <= 0:
        raise ExecutionError("COMMON.MARKET_DATA.UNAVAILABLE", "追单需要合约最小价位", True)
    change = Decimal(str(price)) - Decimal(str(current))
    return (change if ctx.buy else -change) >= ticks * Decimal(str(tick))


async def reprice(ctx: AlgorithmContext, order: OrderHandle, deadline: float, price: float | None) -> bool:
    """限额跨过本次改价期限时等待原单成交或额度恢复，醒来重新取价。"""
    try:
        await order.replace(price=price, market=price is None, timeout=min(3.0, deadline - ctx.now))
    except ExecutionError as exc:
        if exc.code != "COMMON.ACCOUNT_CONTROL.REPLACE_DEFERRED" or exc.retry_after is None:
            raise
        await order.wait(timeout=min(exc.retry_after, deadline - ctx.now))
        return False
    return True


async def follow(
    ctx: AlgorithmContext, order: OrderHandle, params: ChaseParamsMixin, passive: bool, deadline: float
) -> None:
    """到达最小追价间隔后，仅在新盘口或委托终态时恢复。"""
    count = 0
    while params.chase_enabled and count < params.max_chase_count and ctx.now < deadline:
        if await order.wait(min(params.chase_interval, deadline - ctx.now)) != "timeout":
            return
        while ctx.now < deadline and (state := order.snapshot()).pending:
            price = best_if_valid(ctx.quote, ctx.buy, passive)
            if price is not None and _improves(ctx, price, state.price, params.chase_ticks):
                if await reprice(ctx, order, deadline, price):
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
    while ctx.now < deadline and (state := order.snapshot()).pending:
        price = best_if_valid(ctx.quote, ctx.buy, False)
        if price is None:
            return
        original = state.initial_price
        adverse = price - original if ctx.buy else original - price
        if not (original > 0 and adverse / original <= 0.005):
            return
        if await reprice(ctx, order, deadline, None):
            return
